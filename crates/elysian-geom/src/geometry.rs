//! 2D computational geometry helpers (Slic3r `Geometry`, `Line`, `Polygon`, `Circle`).

use std::f64::consts::PI;

use crate::point::{Point, Polygon, Polyline};

/// Angle/geometric epsilon matching Slic3r `EPSILON` (1e-4).
pub const GEOM_EPSILON: f64 = 1e-4;
/// Scaled epsilon matching Slic3r `SCALED_EPSILON` (`1e-4 / 1e-6 = 100.0`).
pub const SCALED_EPSILON: f64 = 100.0;

/// 2D integer line segment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Line {
    pub a: Point,
    pub b: Point,
}

impl Line {
    pub const fn new(a: Point, b: Point) -> Self {
        Self { a, b }
    }

    pub fn vector(self) -> Point {
        self.b - self.a
    }

    pub fn length(self) -> f64 {
        let v = self.vector();
        (v.x as f64).hypot(v.y as f64)
    }

    pub fn translate(&mut self, delta: Point) {
        self.a = self.a + delta;
        self.b = self.b + delta;
    }

    pub fn rotate(&mut self, angle_rad: f64, center: Point) {
        self.a = rotate_point(self.a, angle_rad, center);
        self.b = rotate_point(self.b, angle_rad, center);
    }

    /// True if `self` and `other` are parallel within `epsilon` radians (default `GEOM_EPSILON`).
    pub fn parallel_to(self, other: Self) -> bool {
        self.parallel_to_with_eps(other, GEOM_EPSILON)
    }

    pub fn parallel_to_with_eps(self, other: Self, epsilon: f64) -> bool {
        let v1 = self.vector();
        let v2 = other.vector();
        if (v1.x == 0 && v1.y == 0) || (v2.x == 0 && v2.y == 0) {
            return false;
        }
        let a1 = (v1.y as f64).atan2(v1.x as f64);
        let a2 = (v2.y as f64).atan2(v2.x as f64);
        directions_parallel(a1, a2, epsilon)
    }

    /// True if `self` and `other` are perpendicular within `GEOM_EPSILON` radians.
    pub fn perpendicular_to(self, other: Self) -> bool {
        let v1 = self.vector();
        let v2 = other.vector();
        if (v1.x == 0 && v1.y == 0) || (v2.x == 0 && v2.y == 0) {
            return false;
        }
        let a1 = (v1.y as f64).atan2(v1.x as f64);
        let a2 = (v2.y as f64).atan2(v2.x as f64);
        directions_parallel(a1 + PI * 0.5, a2, GEOM_EPSILON)
    }

    /// Segment-segment intersection, returning the intersection point if the two
    /// closed segments intersect.
    pub fn intersection(self, other: Self) -> Option<Point> {
        let r = self.vector();
        let s = other.vector();
        let rxs = cross_i128(r, s);
        let qp = other.a - self.a;
        if rxs == 0 {
            return None;
        }
        let t_num = cross_i128(qp, s);
        let u_num = cross_i128(qp, r);
        let (t_ok, u_ok) = if rxs > 0 {
            (t_num >= 0 && t_num <= rxs, u_num >= 0 && u_num <= rxs)
        } else {
            (t_num <= 0 && t_num >= rxs, u_num <= 0 && u_num >= rxs)
        };
        if !t_ok || !u_ok {
            return None;
        }
        let t = t_num as f64 / rxs as f64;
        Some(Point::new(
            (self.a.x as f64 + t * r.x as f64).round() as i64,
            (self.a.y as f64 + t * r.y as f64).round() as i64,
        ))
    }

    /// Euclidean distance from `point` to this line segment (in scaled units).
    pub fn distance_to(self, point: Point) -> f64 {
        let vx = (self.b.x - self.a.x) as f64;
        let vy = (self.b.y - self.a.y) as f64;
        let wx = (point.x - self.a.x) as f64;
        let wy = (point.y - self.a.y) as f64;
        let len2 = vx * vx + vy * vy;
        if len2 <= 0.0 {
            return wx.hypot(wy);
        }
        let t = ((wx * vx + wy * vy) / len2).clamp(0.0, 1.0);
        let dx = wx - t * vx;
        let dy = wy - t * vy;
        dx.hypot(dy)
    }
}

/// Rotate an integer point around `center` by `angle_rad` (rounding to integer units,
/// matching Slic3r `Point::rotate`).
pub fn rotate_point(p: Point, angle_rad: f64, center: Point) -> Point {
    let (s, c) = angle_rad.sin_cos();
    let dx = (p.x - center.x) as f64;
    let dy = (p.y - center.y) as f64;
    Point::new(
        center.x + (dx * c - dy * s).round() as i64,
        center.y + (dx * s + dy * c).round() as i64,
    )
}

/// True if two direction angles (radians) are parallel (or antiparallel) within `max_diff`.
pub fn directions_parallel(angle1: f64, angle2: f64, max_diff: f64) -> bool {
    let mut diff = (angle1 - angle2).abs() % PI;
    if diff > PI * 0.5 {
        diff = PI - diff;
    }
    diff <= max_diff + 1e-12
}

fn cross_i128(a: Point, b: Point) -> i128 {
    i128::from(a.x) * i128::from(b.y) - i128::from(a.y) * i128::from(b.x)
}

fn cross_3_i128(o: Point, a: Point, b: Point) -> i128 {
    cross_i128(a - o, b - o)
}

/// Signed shoelace area in scaled² units (positive for CCW, negative for CW).
pub fn polygon_area(poly: &[Point]) -> f64 {
    if poly.len() < 3 {
        return 0.0;
    }
    let origin = poly[0];
    let mut sum = 0.0f64;
    for i in 1..poly.len() - 1 {
        let a = poly[i] - origin;
        let b = poly[i + 1] - origin;
        sum += (a.x as f64) * (b.y as f64) - (a.y as f64) * (b.x as f64);
    }
    0.5 * sum
}

pub fn polygon_is_valid(poly: &[Point]) -> bool {
    poly.len() >= 3
}

pub fn polygon_is_ccw(poly: &[Point]) -> bool {
    polygon_area(poly) > 0.0
}

pub fn polygon_is_cw(poly: &[Point]) -> bool {
    polygon_area(poly) < 0.0
}

pub fn polygon_make_ccw(poly: &mut Polygon) {
    if polygon_is_cw(poly) {
        poly.reverse();
    }
}

pub fn polygon_make_cw(poly: &mut Polygon) {
    if polygon_is_ccw(poly) {
        poly.reverse();
    }
}

/// Area-weighted centroid of a simple polygon (origin-shifted to avoid overflow).
pub fn polygon_centroid(poly: &[Point]) -> Point {
    if poly.is_empty() {
        return Point::default();
    }
    if poly.len() < 3 {
        let sx: f64 = poly.iter().map(|p| p.x as f64).sum();
        let sy: f64 = poly.iter().map(|p| p.y as f64).sum();
        let n = poly.len() as f64;
        return Point::new((sx / n).round() as i64, (sy / n).round() as i64);
    }
    let origin = poly[0];
    let mut area2 = 0.0f64;
    let mut cx = 0.0f64;
    let mut cy = 0.0f64;
    let n = poly.len();
    for i in 0..n {
        let p0 = poly[i] - origin;
        let p1 = poly[(i + 1) % n] - origin;
        let x0 = p0.x as f64;
        let y0 = p0.y as f64;
        let x1 = p1.x as f64;
        let y1 = p1.y as f64;
        let c = x0 * y1 - x1 * y0;
        area2 += c;
        cx += (x0 + x1) * c;
        cy += (y0 + y1) * c;
    }
    if area2.abs() < 1e-12 {
        return origin;
    }
    let factor = 1.0 / (3.0 * area2);
    Point::new(
        origin.x + (cx * factor).round() as i64,
        origin.y + (cy * factor).round() as i64,
    )
}

/// Exact point-in-polygon test (works for both CCW and CW polygons and large coordinates).
pub fn polygon_contains(poly: &[Point], pt: Point) -> bool {
    let n = poly.len();
    if n < 3 {
        return false;
    }
    let mut inside = false;
    let mut j = n - 1;
    for i in 0..n {
        let pi = poly[i];
        let pj = poly[j];
        // Check if on boundary segment.
        if cross_3_i128(pi, pj, pt) == 0
            && pt.x >= pi.x.min(pj.x)
            && pt.x <= pi.x.max(pj.x)
            && pt.y >= pi.y.min(pj.y)
            && pt.y <= pi.y.max(pj.y)
        {
            return true;
        }
        let cond = (pi.y > pt.y) != (pj.y > pt.y);
        if cond {
            // Exact comparison without overflow:
            // pt.x < pi.x + (pt.y - pi.y) * (pj.x - pi.x) / (pj.y - pi.y)
            let dy = i128::from(pj.y - pi.y);
            let lhs = i128::from(pt.x - pi.x) * dy;
            let rhs = i128::from(pt.y - pi.y) * i128::from(pj.x - pi.x);
            let crosses = if dy > 0 { lhs < rhs } else { lhs > rhs };
            if crosses {
                inside = !inside;
            }
        }
        j = i;
    }
    inside
}

pub fn polygon_lines(poly: &[Point]) -> Vec<Line> {
    let n = poly.len();
    if n < 2 {
        return Vec::new();
    }
    (0..n)
        .map(|i| Line::new(poly[i], poly[(i + 1) % n]))
        .collect()
}

pub fn polyline_lines(pl: &[Point]) -> Vec<Line> {
    pl.windows(2).map(|w| Line::new(w[0], w[1])).collect()
}

pub fn polyline_length(pl: &[Point]) -> f64 {
    pl.windows(2)
        .map(|w| {
            let d = w[1] - w[0];
            (d.x as f64).hypot(d.y as f64)
        })
        .sum()
}

pub fn polygon_split_at_first_point(poly: &[Point]) -> Polyline {
    polygon_split_at_index(poly, 0)
}

pub fn polygon_split_at_index(poly: &[Point], idx: usize) -> Polyline {
    if poly.is_empty() {
        return Vec::new();
    }
    let idx = idx % poly.len();
    let mut out = Vec::with_capacity(poly.len() + 1);
    out.extend_from_slice(&poly[idx..]);
    out.extend_from_slice(&poly[..=idx]);
    out
}

pub fn polygon_split_at_vertex(poly: &[Point], vertex: Point) -> Polyline {
    let idx = poly.iter().position(|&p| p == vertex).unwrap_or(0);
    polygon_split_at_index(poly, idx)
}

/// Fan triangulation of a convex polygon, returning CCW triangles.
pub fn polygon_triangulate_convex(poly: &[Point]) -> Vec<Polygon> {
    if poly.len() < 3 {
        return Vec::new();
    }
    let mut pts = poly.to_vec();
    polygon_make_ccw(&mut pts);
    let mut out = Vec::with_capacity(pts.len() - 2);
    for i in 1..pts.len() - 1 {
        let mut tri = vec![pts[0], pts[i], pts[i + 1]];
        polygon_make_ccw(&mut tri);
        out.push(tri);
    }
    out
}

/// First intersection of `line` with any edge of `poly`.
pub fn polygon_line_intersection(poly: &[Point], line: Line) -> Option<Point> {
    for edge in polygon_lines(poly) {
        if let Some(p) = edge.intersection(line) {
            return Some(p);
        }
    }
    None
}

/// Remove consecutive duplicate and collinear vertices from a cyclic polygon
/// (matching Slic3r `remove_collinear`).
pub fn remove_collinear_points(poly: &mut Polygon) {
    if poly.len() < 3 {
        return;
    }
    // Remove adjacent duplicates first.
    poly.dedup();
    while poly.len() > 1 && poly.first() == poly.last() {
        poly.pop();
    }
    if poly.len() < 3 {
        return;
    }
    loop {
        let n = poly.len();
        if n < 3 {
            break;
        }
        let mut keep = Vec::with_capacity(n);
        for i in 0..n {
            let prev = poly[(i + n - 1) % n];
            let curr = poly[i];
            let next = poly[(i + 1) % n];
            let v1 = curr - prev;
            let v2 = next - curr;
            let c = cross_i128(v1, v2);
            let dot = i128::from(v1.x) * i128::from(v2.x) + i128::from(v1.y) * i128::from(v2.y);
            if c == 0 && dot >= 0 {
                continue;
            }
            keep.push(curr);
        }
        if keep.len() == n {
            break;
        }
        *poly = keep;
    }
}

/// True iff `poly` is strictly counter-clockwise and convex (matching Slic3r `polygon_is_convex`).
pub fn polygon_is_convex(poly: &[Point]) -> bool {
    let n = poly.len();
    if n < 3 || !polygon_is_ccw(poly) {
        return false;
    }
    for i in 0..n {
        let a = poly[i];
        let b = poly[(i + 1) % n];
        let c = poly[(i + 2) % n];
        if cross_3_i128(a, b, c) < 0 {
            return false;
        }
    }
    true
}

fn vertex_interior_angle(prev: Point, curr: Point, next: Point) -> f64 {
    let v1 = prev - curr;
    let v2 = next - curr;
    let a1 = (v1.y as f64).atan2(v1.x as f64);
    let a2 = (v2.y as f64).atan2(v2.x as f64);
    (a1 - a2).rem_euclid(2.0 * PI)
}

/// Vertices whose interior angle (on the left of traversal) is `<= max_angle + GEOM_EPSILON`.
pub fn polygon_convex_points(poly: &[Point], max_angle: f64) -> Vec<Point> {
    let n = poly.len();
    if n < 3 {
        return Vec::new();
    }
    let mut out = Vec::new();
    for i in 0..n {
        let angle = vertex_interior_angle(poly[(i + n - 1) % n], poly[i], poly[(i + 1) % n]);
        if angle <= max_angle + GEOM_EPSILON {
            out.push(poly[i]);
        }
    }
    out
}

/// Vertices whose interior angle (on the left of traversal) is `>= min_angle - GEOM_EPSILON`.
pub fn polygon_concave_points(poly: &[Point], min_angle: f64) -> Vec<Point> {
    let n = poly.len();
    if n < 3 {
        return Vec::new();
    }
    let mut out = Vec::new();
    for i in 0..n {
        let angle = vertex_interior_angle(poly[(i + n - 1) % n], poly[i], poly[(i + 1) % n]);
        if angle >= min_angle - GEOM_EPSILON {
            out.push(poly[i]);
        }
    }
    out
}

/// Douglas-Peucker simplification of a closed polygon, preserving triangles (>= 3 points).
pub fn polygon_simplify(poly: &[Point], tolerance_scaled: f64) -> Vec<Polygon> {
    if poly.len() <= 3 {
        return if poly.len() == 3 {
            vec![poly.to_vec()]
        } else {
            Vec::new()
        };
    }
    let tol_mm = tolerance_scaled / crate::point::SCALING_FACTOR_F64;
    let mut closed = poly.to_vec();
    closed.push(poly[0]);
    let mut simp = crate::arc_fitter::douglas_peucker(&closed, tol_mm);
    if simp.len() > 1 && simp.first() == simp.last() {
        simp.pop();
    }
    if simp.len() < 3 {
        vec![poly.to_vec()]
    } else {
        vec![simp]
    }
}

/// 2D CCW convex hull (Andrew's monotone chain, exact `i128` cross product).
pub fn convex_hull(points: &[Point]) -> Polygon {
    if points.len() <= 2 {
        return points.to_vec();
    }
    let mut pts = points.to_vec();
    pts.sort_by_key(|p| (p.x, p.y));
    pts.dedup();
    if pts.len() <= 2 {
        return pts;
    }
    let mut lower: Vec<Point> = Vec::with_capacity(pts.len());
    for &p in &pts {
        while lower.len() >= 2
            && cross_3_i128(lower[lower.len() - 2], lower[lower.len() - 1], p) <= 0
        {
            lower.pop();
        }
        lower.push(p);
    }
    let mut upper: Vec<Point> = Vec::with_capacity(pts.len());
    for &p in pts.iter().rev() {
        while upper.len() >= 2
            && cross_3_i128(upper[upper.len() - 2], upper[upper.len() - 1], p) <= 0
        {
            upper.pop();
        }
        upper.push(p);
    }
    lower.pop();
    upper.pop();
    lower.extend(upper);
    lower
}

/// Minimum-area oriented bounding box (rotating calipers over the 2D convex hull).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MinAreaBox {
    pub angle_rad: f64,
    pub width: f64,
    pub height: f64,
    pub area: f64,
}

/// Compute the minimum-area oriented bounding box of `points` in scaled units
/// (matching `libnest2d::minAreaBoundingBox`).
pub fn min_area_bounding_box(points: &[Point]) -> MinAreaBox {
    let hull = convex_hull(points);
    let n = hull.len();
    if n < 2 {
        return MinAreaBox {
            angle_rad: 0.0,
            width: 0.0,
            height: 0.0,
            area: 0.0,
        };
    }
    let origin = hull[0];
    let rel: Vec<(f64, f64)> = hull
        .iter()
        .map(|&p| ((p.x - origin.x) as f64, (p.y - origin.y) as f64))
        .collect();

    let mut best = MinAreaBox {
        angle_rad: 0.0,
        width: f64::INFINITY,
        height: f64::INFINITY,
        area: f64::INFINITY,
    };

    // By Freeman & Shapira (1975), a minimum-area enclosing rectangle shares at least one edge
    // with the convex hull. Testing every hull edge direction gives exact O(H^2) or O(H) result.
    for i in 0..n {
        let p0 = rel[i];
        let p1 = rel[(i + 1) % n];
        let ex = p1.0 - p0.0;
        let ey = p1.1 - p0.1;
        let elen = ex.hypot(ey);
        if elen < 1e-12 {
            continue;
        }
        let ux = ex / elen;
        let uy = ey / elen;
        let vx = -uy;
        let vy = ux;

        let mut min_u = f64::INFINITY;
        let mut max_u = f64::NEG_INFINITY;
        let mut min_v = f64::INFINITY;
        let mut max_v = f64::NEG_INFINITY;
        for &(px, py) in &rel {
            let pu = px * ux + py * uy;
            let pv = px * vx + py * vy;
            min_u = min_u.min(pu);
            max_u = max_u.max(pu);
            min_v = min_v.min(pv);
            max_v = max_v.max(pv);
        }
        let w = (max_u - min_u).max(0.0);
        let h = (max_v - min_v).max(0.0);
        let area = w * h;
        if area < best.area {
            best = MinAreaBox {
                angle_rad: ey.atan2(ex),
                width: w,
                height: h,
                area,
            };
        }
    }
    if !best.area.is_finite() {
        MinAreaBox {
            angle_rad: 0.0,
            width: 0.0,
            height: 0.0,
            area: 0.0,
        }
    } else {
        best
    }
}

/// Strict interior intersection test for two CCW convex polygons (Separating Axis Theorem).
/// Touching along a single edge or single vertex returns `false` (matching Slic3r's
/// `Geometry::convex_polygons_intersect`).
pub fn convex_polygons_intersect(a: &[Point], b: &[Point]) -> bool {
    if a.len() < 3 || b.len() < 3 {
        return false;
    }
    let has_separating_axis = |poly1: &[Point], poly2: &[Point]| -> bool {
        let n = poly1.len();
        for i in 0..n {
            let p0 = poly1[i];
            let p1 = poly1[(i + 1) % n];
            let edge = p1 - p0;
            // Outward normal for CCW polygon: (edge.y, -edge.x)
            let nx = i128::from(edge.y);
            let ny = -i128::from(edge.x);
            let mut max1 = i128::MIN;
            for &p in poly1 {
                let proj = i128::from(p.x) * nx + i128::from(p.y) * ny;
                if proj > max1 {
                    max1 = proj;
                }
            }
            let mut min2 = i128::MAX;
            for &p in poly2 {
                let proj = i128::from(p.x) * nx + i128::from(p.y) * ny;
                if proj < min2 {
                    min2 = proj;
                }
            }
            // Touching (min2 == max1) counts as separated (zero-area intersection).
            if min2 >= max1 {
                return true;
            }
        }
        false
    };
    !has_separating_axis(a, b) && !has_separating_axis(b, a)
}

/// Taubin algebraic circle fit with Newton's method (Chernov / Slic3r `circle_center_taubin_newton`).
pub fn circle_center_taubin_newton(points: &[(f64, f64)]) -> (f64, f64) {
    let n = points.len();
    if n == 0 {
        return (0.0, 0.0);
    }
    let n_f = n as f64;
    let mx = points.iter().map(|p| p.0).sum::<f64>() / n_f;
    let my = points.iter().map(|p| p.1).sum::<f64>() / n_f;

    let mut mxx = 0.0;
    let mut myy = 0.0;
    let mut mxy = 0.0;
    let mut mxz = 0.0;
    let mut myz = 0.0;
    let mut mzz = 0.0;

    for &(px, py) in points {
        let xi = px - mx;
        let yi = py - my;
        let zi = xi * xi + yi * yi;
        mxy += xi * yi;
        mxx += xi * xi;
        myy += yi * yi;
        mxz += xi * zi;
        myz += yi * zi;
        mzz += zi * zi;
    }
    mxx /= n_f;
    myy /= n_f;
    mxy /= n_f;
    mxz /= n_f;
    myz /= n_f;
    mzz /= n_f;

    let mz = mxx + myy;
    let cov_xy = mxx * myy - mxy * mxy;
    let var_z = mzz - mz * mz;

    let a3 = 4.0 * mz;
    let a2 = -3.0 * mz * mz - mzz;
    let a1 = var_z * mz + 4.0 * cov_xy * mz - mxz * mxz - myz * myz;
    let a0 = mxz * (mxz * myy - myz * mxy) + myz * (myz * mxx - mxz * mxy) - var_z * cov_xy;
    let a22 = a2 + a2;
    let a33 = a3 + a3 + a3;

    let mut x = 0.0;
    let mut y = a0;
    for _ in 0..20 {
        let dy = a1 + x * (a22 + a33 * x);
        if dy.abs() < 1e-18 {
            break;
        }
        let xnew = x - y / dy;
        if (xnew - x).abs() <= 1e-14 || !xnew.is_finite() {
            break;
        }
        let ynew = a0 + xnew * (a1 + xnew * (a2 + xnew * a3));
        if ynew.abs() >= y.abs() {
            break;
        }
        x = xnew;
        y = ynew;
    }

    let det = x * x - x * mz + cov_xy;
    if det.abs() < 1e-18 {
        return (mx, my);
    }
    let x_center = (mxz * (myy - x) - myz * mxy) / (2.0 * det);
    let y_center = (myz * (mxx - x) - mxz * mxy) / (2.0 * det);
    (x_center + mx, y_center + my)
}

/// Taubin circle fit on scaled integer [`Point`]s.
pub fn circle_center_taubin_newton_points(points: &[Point]) -> Point {
    let fpts: Vec<(f64, f64)> = points.iter().map(|p| (p.x as f64, p.y as f64)).collect();
    let (cx, cy) = circle_center_taubin_newton(&fpts);
    Point::new(cx.round() as i64, cy.round() as i64)
}

/// 2D circle in floating-point (or scaled-float) coordinates.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Circle2D {
    pub center: (f64, f64),
    pub radius: f64,
}

impl Circle2D {
    pub fn contains(self, pt: (f64, f64), eps: f64) -> bool {
        let dx = pt.0 - self.center.0;
        let dy = pt.1 - self.center.1;
        dx.hypot(dy) <= self.radius + eps
    }
}

fn circle_from_2(a: (f64, f64), b: (f64, f64)) -> Circle2D {
    let cx = 0.5 * (a.0 + b.0);
    let cy = 0.5 * (a.1 + b.1);
    Circle2D {
        center: (cx, cy),
        radius: 0.5 * (b.0 - a.0).hypot(b.1 - a.1),
    }
}

fn circle_from_3(a: (f64, f64), b: (f64, f64), c: (f64, f64)) -> Circle2D {
    let ax = a.0;
    let ay = a.1;
    let bx = b.0 - ax;
    let by = b.1 - ay;
    let cx = c.0 - ax;
    let cy = c.1 - ay;
    let d = 2.0 * (bx * cy - by * cx);
    if d.abs() < 1e-12 {
        // Collinear: pick largest pair circle.
        let c1 = circle_from_2(a, b);
        let c2 = circle_from_2(b, c);
        let c3 = circle_from_2(a, c);
        return if c1.radius >= c2.radius && c1.radius >= c3.radius {
            c1
        } else if c2.radius >= c3.radius {
            c2
        } else {
            c3
        };
    }
    let b2 = bx * bx + by * by;
    let c2 = cx * cx + cy * cy;
    let ux = (cy * b2 - by * c2) / d;
    let uy = (bx * c2 - cx * b2) / d;
    Circle2D {
        center: (ax + ux, ay + uy),
        radius: ux.hypot(uy),
    }
}

/// Welzl's smallest enclosing circle over scaled integer [`Point`]s.
/// Inflates the returned radius by [`SCALED_EPSILON`] (matching Slic3r's
/// `Geometry::smallest_enclosing_circle_welzl`).
pub fn smallest_enclosing_circle_welzl(points: &[Point]) -> Circle2D {
    let pts: Vec<(f64, f64)> = points.iter().map(|p| (p.x as f64, p.y as f64)).collect();
    if pts.is_empty() {
        return Circle2D {
            center: (0.0, 0.0),
            radius: 0.0,
        };
    }
    if pts.len() == 1 {
        return Circle2D {
            center: pts[0],
            radius: SCALED_EPSILON,
        };
    }

    // Iterative randomized-style Welzl (deterministic order is fine for small-to-medium point sets).
    let mut c = Circle2D {
        center: pts[0],
        radius: 0.0,
    };
    let eps = 1e-7;
    for i in 1..pts.len() {
        if !c.contains(pts[i], eps) {
            c = Circle2D {
                center: pts[i],
                radius: 0.0,
            };
            for j in 0..i {
                if !c.contains(pts[j], eps) {
                    c = circle_from_2(pts[i], pts[j]);
                    for &pk in &pts[..j] {
                        if !c.contains(pk, eps) {
                            c = circle_from_3(pts[i], pts[j], pk);
                        }
                    }
                }
            }
        }
    }
    c.radius += SCALED_EPSILON;
    c
}

/// Order points into a short nearest-neighbor chain starting from index 0 (or shortest path).
pub fn chain_points(points: &[Point]) -> Vec<usize> {
    let n = points.len();
    if n <= 1 {
        return (0..n).collect();
    }
    let dist = |i: usize, j: usize| -> f64 {
        let d = points[i] - points[j];
        (d.x as f64).hypot(d.y as f64)
    };
    // Try every starting vertex (or capped for large sets) and pick shortest open path.
    let try_starts = n.min(64);
    let mut best_order = Vec::new();
    let mut best_len = f64::INFINITY;
    for start in 0..try_starts {
        let mut visited = vec![false; n];
        let mut order = Vec::with_capacity(n);
        let mut cur = start;
        visited[cur] = true;
        order.push(cur);
        let mut total = 0.0;
        for _ in 1..n {
            let mut next_idx = None;
            let mut next_d = f64::INFINITY;
            for (cand, &seen) in visited.iter().enumerate() {
                if !seen {
                    let d = dist(cur, cand);
                    if d < next_d {
                        next_d = d;
                        next_idx = Some(cand);
                    }
                }
            }
            if let Some(nxt) = next_idx {
                visited[nxt] = true;
                total += next_d;
                order.push(nxt);
                cur = nxt;
            }
        }
        // 2-opt refinement for open paths (eliminates diagonals/crossings).
        let mut improved = true;
        while improved {
            improved = false;
            for i in 0..n.saturating_sub(2) {
                for j in (i + 2)..n {
                    let cur_d = dist(order[i], order[i + 1])
                        + if j + 1 < n {
                            dist(order[j], order[j + 1])
                        } else {
                            0.0
                        };
                    let new_d = dist(order[i], order[j])
                        + if j + 1 < n {
                            dist(order[i + 1], order[j + 1])
                        } else {
                            0.0
                        };
                    if new_d + 1e-9 < cur_d {
                        order[i + 1..=j].reverse();
                        total += new_d - cur_d;
                        improved = true;
                    }
                }
            }
            // Also try reversing prefix [0..=j] (moving start endpoint).
            for j in 1..n.saturating_sub(1) {
                let cur_d = dist(order[j], order[j + 1]);
                let new_d = dist(order[0], order[j + 1]);
                if new_d + 1e-9 < cur_d {
                    order[0..=j].reverse();
                    total += new_d - cur_d;
                    improved = true;
                }
            }
        }
        if total < best_len {
            best_len = total;
            best_order = order;
        }
    }
    best_order
}

/// Chain polylines greedily by nearest endpoint (flipping direction when closer),
/// optionally starting near `start_near`.
pub fn chain_polylines(polylines: &[Polyline], start_near: Option<Point>) -> Vec<Polyline> {
    let valid: Vec<Polyline> = polylines
        .iter()
        .filter(|p| !p.is_empty())
        .cloned()
        .collect();
    let n = valid.len();
    if n <= 1 {
        return valid;
    }

    let dist = |a: Point, b: Point| -> f64 {
        let d = a - b;
        (d.x as f64).hypot(d.y as f64)
    };

    let build_from = |first_idx: usize, first_rev: bool| -> (Vec<Polyline>, f64) {
        let mut used = vec![false; n];
        let mut out = Vec::with_capacity(n);
        used[first_idx] = true;
        let mut first = valid[first_idx].clone();
        if first_rev {
            first.reverse();
        }
        let mut cur_end = *first.last().unwrap();
        out.push(first);
        let mut conn_len = 0.0;

        for _ in 1..n {
            let mut best_i = 0;
            let mut best_rev = false;
            let mut best_d = f64::INFINITY;
            for (i, pl) in valid.iter().enumerate() {
                if used[i] {
                    continue;
                }
                let df = dist(cur_end, pl[0]);
                if df < best_d {
                    best_d = df;
                    best_i = i;
                    best_rev = false;
                }
                let db = dist(cur_end, *pl.last().unwrap());
                if db < best_d {
                    best_d = db;
                    best_i = i;
                    best_rev = true;
                }
            }
            used[best_i] = true;
            conn_len += best_d;
            let mut chosen = valid[best_i].clone();
            if best_rev {
                chosen.reverse();
            }
            cur_end = *chosen.last().unwrap();
            out.push(chosen);
        }
        (out, conn_len)
    };

    if let Some(anchor) = start_near {
        let mut best_i = 0;
        let mut best_rev = false;
        let mut best_d = f64::INFINITY;
        for (i, pl) in valid.iter().enumerate() {
            let df = dist(anchor, pl[0]);
            if df < best_d {
                best_d = df;
                best_i = i;
                best_rev = false;
            }
            let db = dist(anchor, *pl.last().unwrap());
            if db < best_d {
                best_d = db;
                best_i = i;
                best_rev = true;
            }
        }
        build_from(best_i, best_rev).0
    } else {
        let try_starts = n.min(64);
        let mut best_chain = Vec::new();
        let mut best_len = f64::INFINITY;
        for start in 0..try_starts {
            for rev in [false, true] {
                let (chain, len) = build_from(start, rev);
                if len < best_len {
                    best_len = len;
                    best_chain = chain;
                }
            }
        }
        best_chain
    }
}
