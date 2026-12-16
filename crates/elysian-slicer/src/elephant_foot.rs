//! Width-preserving medial Elephant-Foot Compensation.
//!
//! Matches upstream Bambu Studio / PrusaSlicer `ElephantFootCompensation.cpp`:
//! - Tiny contours (narrower than `min_contour_width + 2*comp` or smaller than
//!   `5 * (min_contour_width + 2*comp)^2`) are preserved untouched.
//! - Each contour (outer CCW and CW holes) is resampled, local wall thickness
//!   is measured along inward bisectors via `contour_distance2` (rejecting
//!   same-contour nearby points by geodesic arc length `0.6 * PI * dist`),
//!   and per-vertex inward compensation is clamped so thin features / thin rings
//!   (GH #2085, #2998) are never pinched or annihilated.
//! - Banded Laplacian smoothing only reduces compensation magnitude (never
//!   over-shrinks), followed by mitered variable inward offset cleaned via
//!   Clipper2 booleans.

use elysian_geom::{
    difference_polygons, scale, union_polygons, unscale, Point, Polygon, SCALING_FACTOR_F64,
};

const EPS_MM: f64 = 1e-4;
const RESAMPLE_INTERVAL_MM: f64 = 0.5;
const MITER_LIMIT: f64 = 2.0;

/// Single outer contour (CCW) with zero or more holes (CW).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExPolygon {
    pub contour: Polygon,
    pub holes: Vec<Polygon>,
}

impl ExPolygon {
    pub fn new(contour: Polygon, holes: Vec<Polygon>) -> Self {
        Self { contour, holes }
    }

    /// Net signed area in mm² (outer positive minus hole areas).
    pub fn area_mm2(&self) -> f64 {
        let mut area = signed_area_mm2(&self.contour);
        for h in &self.holes {
            area += signed_area_mm2(h);
        }
        area
    }

    /// True iff outer contour is CCW (`area > 0`) and every hole is CW (`area < 0`).
    pub fn has_valid_orientation(&self) -> bool {
        if self.contour.len() < 3 || signed_area_mm2(&self.contour) <= 0.0 {
            return false;
        }
        self.holes
            .iter()
            .all(|h| h.len() >= 3 && signed_area_mm2(h) < 0.0)
    }
}

pub fn signed_area_mm2(poly: &[Point]) -> f64 {
    if poly.len() < 3 {
        return 0.0;
    }
    let mut sum = 0.0_f64;
    let n = poly.len();
    for i in 0..n {
        let (x0, y0) = poly[i].to_mm();
        let (x1, y1) = poly[(i + 1) % n].to_mm();
        sum += x0 * y1 - x1 * y0;
    }
    0.5 * sum
}

fn ensure_ccw(mut poly: Polygon) -> Polygon {
    if signed_area_mm2(&poly) < 0.0 {
        poly.reverse();
    }
    poly
}

fn ensure_cw(mut poly: Polygon) -> Polygon {
    if signed_area_mm2(&poly) > 0.0 {
        poly.reverse();
    }
    poly
}

/// Group a flat list of Clipper NonZero polygons (CCW outers + CW holes) into
/// `ExPolygon`s.
pub fn polygons_to_expolygons(polygons: &[Polygon]) -> Vec<ExPolygon> {
    let mut outers: Vec<ExPolygon> = Vec::new();
    let mut holes: Vec<Polygon> = Vec::new();
    for poly in polygons {
        if poly.len() < 3 {
            continue;
        }
        let area = signed_area_mm2(poly);
        if area > 1e-9 {
            outers.push(ExPolygon::new(poly.clone(), Vec::new()));
        } else if area < -1e-9 {
            holes.push(poly.clone());
        }
    }
    for hole in holes {
        // Assign hole to the smallest enclosing outer contour.
        let sample = hole[0];
        let mut best: Option<(usize, f64)> = None;
        for (idx, outer) in outers.iter().enumerate() {
            if crate::clip::point_in_polygon(&outer.contour, sample) {
                let area = signed_area_mm2(&outer.contour);
                if best.is_none_or(|(_, a)| area < a) {
                    best = Some((idx, area));
                }
            }
        }
        if let Some((idx, _)) = best {
            outers[idx].holes.push(hole);
        }
    }
    outers
}

/// Flatten `ExPolygon`s back into Clipper NonZero polygon list (CCW outers + CW holes).
pub fn expolygons_to_polygons(expolys: &[ExPolygon]) -> Vec<Polygon> {
    let mut out = Vec::new();
    for ep in expolys {
        if ep.contour.len() >= 3 {
            out.push(ep.contour.clone());
            for h in &ep.holes {
                if h.len() >= 3 {
                    out.push(h.clone());
                }
            }
        }
    }
    out
}

/// Apply thin-wall-preserving medial elephant-foot compensation to a flat polygon list.
pub fn compensate_polygons(
    polygons: &[Polygon],
    min_contour_width_mm: f64,
    compensation_mm: f64,
) -> Vec<Polygon> {
    if compensation_mm <= 1e-9 || polygons.is_empty() {
        return polygons.to_vec();
    }
    let expolys = polygons_to_expolygons(polygons);
    if expolys.is_empty() {
        return polygons.to_vec();
    }
    let compensated: Vec<ExPolygon> = expolys
        .iter()
        .map(|ep| elephant_foot_compensation(ep, min_contour_width_mm, compensation_mm))
        .collect();
    expolygons_to_polygons(&compensated)
}

/// Apply width-preserving medial elephant-foot compensation to a single `ExPolygon`.
///
/// Mirrors `Slic3r::elephant_foot_compensation(const ExPolygon&, double min_contour_width, double compensation)`.
pub fn elephant_foot_compensation(
    input: &ExPolygon,
    min_contour_width_mm: f64,
    compensation_mm: f64,
) -> ExPolygon {
    if compensation_mm <= 1e-9 || input.contour.len() < 3 {
        return input.clone();
    }
    let orig = ExPolygon {
        contour: ensure_ccw(input.contour.clone()),
        holes: input.holes.iter().cloned().map(ensure_cw).collect(),
    };

    let min_w = min_contour_width_mm.max(0.05);
    let min_w_comp = min_w + 2.0 * compensation_mm;
    let search_radius = min_w_comp + min_w * 0.5;

    let Some((bx, by)) = bbox_size_mm(&orig.contour) else {
        return orig;
    };
    let orig_area = orig.area_mm2();
    if bx < min_w_comp + EPS_MM
        || by < min_w_comp + EPS_MM
        || orig_area < min_w_comp * min_w_comp * 5.0
    {
        // Tiny contour: preserve untouched.
        return orig;
    }

    // Build source ring segments in mm for spatial queries.
    let mut src_rings: Vec<Vec<(f64, f64)>> = Vec::with_capacity(1 + orig.holes.len());
    src_rings.push(poly_to_mm(&orig.contour));
    for h in &orig.holes {
        src_rings.push(poly_to_mm(h));
    }

    // Spatial hash grid over all source segments for O(1) neighborhood lookup.
    let cell_size = (0.7 * search_radius).max(0.25);
    let grid = SegGrid::build(&src_rings, cell_size);

    let mut resampled_rings: Vec<Vec<(f64, f64)>> = Vec::with_capacity(src_rings.len());
    let mut deltas: Vec<Vec<f64>> = Vec::with_capacity(src_rings.len());

    let dist_same_accept = 0.5 * compensation_mm * std::f64::consts::PI;

    for (ring_idx, src_ring) in src_rings.iter().enumerate() {
        let (pts, params, src_cum) = resample_ring(src_ring, RESAMPLE_INTERVAL_MM);
        if pts.len() < 3 {
            resampled_rings.push(src_ring.clone());
            deltas.push(vec![0.0; src_ring.len()]);
            continue;
        }
        let mut comp = vec![0.0_f64; pts.len()];
        let total_len = *src_cum.last().unwrap_or(&0.0);

        for (i, &(px, py)) in pts.iter().enumerate() {
            let dir_in = dir_inside_at_point(&pts, i);
            let mut min_dist = search_radius;

            grid.visit_box(
                px - search_radius,
                py - search_radius,
                px + search_radius,
                py + search_radius,
                |seg_ring_idx, seg_idx| {
                    let ring = &src_rings[seg_ring_idx];
                    let a = ring[seg_idx];
                    let b = ring[(seg_idx + 1) % ring.len()];
                    let vx = b.0 - a.0;
                    let vy = b.1 - a.1;
                    let l2 = vx * vx + vy * vy;
                    let t = if l2 <= 1e-18 {
                        0.0
                    } else {
                        (((px - a.0) * vx + (py - a.1) * vy) / l2).clamp(0.0, 1.0)
                    };
                    let fx = a.0 + t * vx;
                    let fy = a.1 + t * vy;
                    let bx_v = fx - px;
                    let by_v = fy - py;
                    let dist = bx_v.hypot(by_v);
                    if dist >= min_dist {
                        return;
                    }
                    if dir_in.0 * bx_v + dir_in.1 * by_v <= 0.0 {
                        return;
                    }

                    let mut accept = true;
                    if seg_ring_idx == ring_idx && total_len > 1e-9 {
                        let p_lo = params[i];
                        let seg_len = l2.sqrt();
                        let p_hi = src_cum[seg_idx] + t * seg_len;
                        let diff = (p_hi - p_lo).abs();
                        let along = diff.min((total_len - diff).max(0.0));
                        if along < dist_same_accept {
                            accept = false;
                        } else if dist < search_radius + EPS_MM {
                            let inside = if t <= 1e-9 {
                                inside_corner(ring, seg_idx, (px, py))
                            } else if t >= 1.0 - 1e-9 {
                                inside_corner(ring, (seg_idx + 1) % ring.len(), (px, py))
                            } else {
                                left_of_segment(a, b, (px, py))
                            };
                            accept = inside && along > 0.6 * std::f64::consts::PI * dist;
                        }
                    }

                    if accept && dist < min_dist {
                        min_dist = dist;
                    }
                },
            );

            // Convert local wall thickness `min_dist` to inward compensation `d <= 0`.
            comp[i] = if min_dist < min_w {
                0.0
            } else if min_dist > min_w_comp {
                -compensation_mm
            } else {
                -(min_dist - min_w) * 0.5
            };
        }

        smooth_compensation_banded(&pts, 0.8 * RESAMPLE_INTERVAL_MM, &mut comp, 0.3, 3);
        resampled_rings.push(pts);
        deltas.push(comp);
    }

    // Apply mitered variable inward offset to outer + holes, then boolean-clean.
    let shifted_outer = variable_offset_ring(&resampled_rings[0], &deltas[0], MITER_LIMIT);
    let Some(outer_poly) = clean_single_outer(shifted_outer) else {
        return orig;
    };

    let mut hole_clips: Vec<Polygon> = Vec::new();
    for h_idx in 1..resampled_rings.len() {
        let shifted_hole =
            variable_offset_ring(&resampled_rings[h_idx], &deltas[h_idx], MITER_LIMIT);
        if shifted_hole.len() >= 3 {
            // Flip CW hole to CCW for Clipper2 `difference_polygons`.
            let ccw_hole = ensure_ccw(shifted_hole);
            if signed_area_mm2(&ccw_hole) > 1e-6 {
                hole_clips.push(ccw_hole);
            }
        }
    }

    let final_polys = if hole_clips.is_empty() {
        vec![outer_poly]
    } else {
        difference_polygons(&[outer_poly], &hole_clips)
    };

    let mut out_ex = polygons_to_expolygons(&final_polys);
    if out_ex.len() == 1 {
        let candidate = out_ex.remove(0);
        let cand_area = candidate.area_mm2();
        if candidate.has_valid_orientation() && cand_area > 0.0 && cand_area < orig_area {
            return candidate;
        }
    }

    // Safety fallback: never return split/pinched/invalid geometry.
    orig
}

fn poly_to_mm(poly: &[Point]) -> Vec<(f64, f64)> {
    poly.iter().map(|p| p.to_mm()).collect()
}

fn bbox_size_mm(poly: &[Point]) -> Option<(f64, f64)> {
    if poly.is_empty() {
        return None;
    }
    let mut min_x = i64::MAX;
    let mut max_x = i64::MIN;
    let mut min_y = i64::MAX;
    let mut max_y = i64::MIN;
    for p in poly {
        min_x = min_x.min(p.x);
        max_x = max_x.max(p.x);
        min_y = min_y.min(p.y);
        max_y = max_y.max(p.y);
    }
    Some((unscale(max_x - min_x), unscale(max_y - min_y)))
}

fn resample_ring(ring: &[(f64, f64)], max_step: f64) -> (Vec<(f64, f64)>, Vec<f64>, Vec<f64>) {
    let n = ring.len();
    let mut pts = Vec::with_capacity(n * 2);
    let mut params = Vec::with_capacity(n * 2);
    let mut src_cum = Vec::with_capacity(n + 1);
    let mut acc = 0.0_f64;
    src_cum.push(0.0);

    for i in 0..n {
        let a = ring[i];
        let b = ring[(i + 1) % n];
        let seg_len = (b.0 - a.0).hypot(b.1 - a.1);
        pts.push(a);
        params.push(acc);
        if seg_len > max_step {
            let divs = (seg_len / max_step).ceil() as usize;
            for k in 1..divs {
                let t = k as f64 / divs as f64;
                pts.push((a.0 + t * (b.0 - a.0), a.1 + t * (b.1 - a.1)));
                params.push(acc + t * seg_len);
            }
        }
        acc += seg_len;
        src_cum.push(acc);
    }
    (pts, params, src_cum)
}

fn dir_inside_at_point(ring: &[(f64, f64)], i: usize) -> (f64, f64) {
    let n = ring.len();
    let prev = ring[(i + n - 1) % n];
    let cur = ring[i];
    let next = ring[(i + 1) % n];
    let v1x = cur.0 - prev.0;
    let v1y = cur.1 - prev.1;
    let v2x = next.0 - cur.0;
    let v2y = next.1 - cur.1;
    (-v1y - v2y, v1x + v2x)
}

fn cross2(ax: f64, ay: f64, bx: f64, by: f64) -> f64 {
    ax * by - ay * bx
}

fn left_of_segment(a: (f64, f64), b: (f64, f64), p: (f64, f64)) -> bool {
    cross2(b.0 - a.0, b.1 - a.1, p.0 - a.0, p.1 - a.1) > 0.0
}

fn inside_corner(ring: &[(f64, f64)], i: usize, p: (f64, f64)) -> bool {
    let n = ring.len();
    let prev = ring[(i + n - 1) % n];
    let cur = ring[i];
    let next = ring[(i + 1) % n];
    let v1x = cur.0 - prev.0;
    let v1y = cur.1 - prev.1;
    let v2x = next.0 - cur.0;
    let v2y = next.1 - cur.1;
    let left1 = cross2(v1x, v1y, p.0 - prev.0, p.1 - prev.1) > 0.0;
    let left2 = cross2(v2x, v2y, p.0 - cur.0, p.1 - cur.1) > 0.0;
    if cross2(v1x, v1y, v2x, v2y) > 0.0 {
        left1 && left2
    } else {
        left1 || left2
    }
}

fn smooth_compensation_banded(
    contour: &[(f64, f64)],
    band: f64,
    comp: &mut [f64],
    strength: f64,
    num_iter: usize,
) {
    let n = contour.len();
    if n < 3 {
        return;
    }
    let mut out = vec![0.0_f64; n];
    for _ in 0..num_iter {
        for i in 0..n {
            let pthis = contour[i];
            let prev_val = walk_band(contour, comp, i, pthis, band, false);
            let next_val = walk_band(contour, comp, i, pthis, band, true);
            let lap = comp[i] * (1.0 - strength) + 0.5 * strength * (prev_val + next_val);
            // Compensations are <= 0; `max` only reduces shrinkage magnitude.
            out[i] = lap.max(comp[i]);
        }
        comp.copy_from_slice(&out);
    }
}

fn walk_band(
    contour: &[(f64, f64)],
    comp: &[f64],
    start: usize,
    pthis: (f64, f64),
    band: f64,
    forward: bool,
) -> f64 {
    let n = contour.len();
    let mut l = 0.0_f64;
    let mut pprev = pthis;
    let mut jprev = start;
    let mut j = if forward {
        (start + 1) % n
    } else {
        (start + n - 1) % n
    };
    let mut val = comp[start];
    while j != start {
        let pp = contour[j];
        let lthis = (pp.0 - pprev.0).hypot(pp.1 - pprev.1);
        let lnext = l + lthis;
        if lnext > band && lthis > 1e-12 {
            let t = (band - l) / lthis;
            val = comp[jprev] + t * (comp[j] - comp[jprev]);
            break;
        }
        val = comp[j];
        pprev = pp;
        l = lnext;
        jprev = j;
        j = if forward {
            (j + 1) % n
        } else {
            (j + n - 1) % n
        };
    }
    val
}

fn variable_offset_ring(ring: &[(f64, f64)], deltas: &[f64], miter_limit: f64) -> Polygon {
    let n = ring.len();
    if n < 3 {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        let prev = ring[(i + n - 1) % n];
        let cur = ring[i];
        let next = ring[(i + 1) % n];
        let mag = (-deltas[i]).max(0.0);
        if mag <= 1e-9 {
            out.push(Point::new(scale(cur.0), scale(cur.1)));
            continue;
        }
        let e1 = unit(cur.0 - prev.0, cur.1 - prev.1);
        let e2 = unit(next.0 - cur.0, next.1 - cur.1);
        let n1 = (-e1.1, e1.0);
        let n2 = (-e2.1, e2.0);
        let denom = 1.0 + n1.0 * n2.0 + n1.1 * n2.1;
        let (ox, oy) = if denom > 1e-6 {
            let mx = (n1.0 + n2.0) / denom;
            let my = (n1.1 + n2.1) / denom;
            let mlen = mx.hypot(my);
            if mlen > miter_limit && mlen > 1e-9 {
                let s = miter_limit / mlen;
                (mx * s * mag, my * s * mag)
            } else {
                (mx * mag, my * mag)
            }
        } else {
            let nx = n1.0 + n2.0;
            let ny = n1.1 + n2.1;
            let nlen = nx.hypot(ny);
            if nlen > 1e-9 {
                (nx / nlen * mag, ny / nlen * mag)
            } else {
                (n1.0 * mag, n1.1 * mag)
            }
        };
        let x = (cur.0 + ox) * SCALING_FACTOR_F64;
        let y = (cur.1 + oy) * SCALING_FACTOR_F64;
        if x.is_finite() && y.is_finite() {
            out.push(Point::new(x.round() as i64, y.round() as i64));
        }
    }
    out
}

fn unit(x: f64, y: f64) -> (f64, f64) {
    let l = x.hypot(y);
    if l > 1e-12 {
        (x / l, y / l)
    } else {
        (1.0, 0.0)
    }
}

fn clean_single_outer(poly: Polygon) -> Option<Polygon> {
    if poly.len() < 3 {
        return None;
    }
    let cleaned = union_polygons(&[poly]);
    let mut outers: Vec<Polygon> = cleaned
        .into_iter()
        .filter(|p| p.len() >= 3 && signed_area_mm2(p) > 1e-6)
        .collect();
    if outers.len() == 1 {
        Some(outers.remove(0))
    } else {
        None
    }
}

struct SegGrid {
    cell: f64,
    cells: std::collections::HashMap<(i32, i32), Vec<(usize, usize)>>,
}

impl SegGrid {
    fn build(rings: &[Vec<(f64, f64)>], cell: f64) -> Self {
        let mut cells: std::collections::HashMap<(i32, i32), Vec<(usize, usize)>> =
            std::collections::HashMap::new();
        for (r_idx, ring) in rings.iter().enumerate() {
            let n = ring.len();
            for s_idx in 0..n {
                let a = ring[s_idx];
                let b = ring[(s_idx + 1) % n];
                let x0 = (a.0.min(b.0) / cell).floor() as i32;
                let x1 = (a.0.max(b.0) / cell).floor() as i32;
                let y0 = (a.1.min(b.1) / cell).floor() as i32;
                let y1 = (a.1.max(b.1) / cell).floor() as i32;
                for gx in x0..=x1 {
                    for gy in y0..=y1 {
                        cells.entry((gx, gy)).or_default().push((r_idx, s_idx));
                    }
                }
            }
        }
        Self { cell, cells }
    }

    fn visit_box(
        &self,
        min_x: f64,
        min_y: f64,
        max_x: f64,
        max_y: f64,
        mut f: impl FnMut(usize, usize),
    ) {
        let x0 = (min_x / self.cell).floor() as i32;
        let x1 = (max_x / self.cell).floor() as i32;
        let y0 = (min_y / self.cell).floor() as i32;
        let y1 = (max_y / self.cell).floor() as i32;
        for gx in x0..=x1 {
            for gy in y0..=y1 {
                if let Some(entries) = self.cells.get(&(gx, gy)) {
                    for &(r_idx, s_idx) in entries {
                        f(r_idx, s_idx);
                    }
                }
            }
        }
    }
}
