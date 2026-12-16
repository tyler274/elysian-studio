//! Clipper2 (pure Rust) boolean, offset, polyline clipping, and PolyTree helpers.

use clipper2_rust::clipper::{
    boolean_op_tree_64, difference_64, inflate_paths_64, intersect_64, union_subjects_64,
};
use clipper2_rust::core::{FillRule, Path64, Paths64, Point64};
use clipper2_rust::engine::ClipType;
use clipper2_rust::engine_public::{Clipper64, PolyTree64};
use clipper2_rust::offset::{EndType, JoinType};

use crate::geometry::polygon_area;
use crate::point::{Point, Polygon, Polyline, SCALING_FACTOR_F64};

/// Outer CCW contour plus zero or more CW holes (Slic3r `ExPolygon`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ExPolygon {
    pub contour: Polygon,
    pub holes: Vec<Polygon>,
}

impl ExPolygon {
    pub fn new(contour: Polygon, holes: Vec<Polygon>) -> Self {
        Self { contour, holes }
    }

    /// Net signed area in scaled² units (`contour.area + sum(holes.area)`).
    pub fn area(&self) -> f64 {
        let mut a = polygon_area(&self.contour);
        for h in &self.holes {
            a += polygon_area(h);
        }
        a
    }

    pub fn to_polygons(&self) -> Vec<Polygon> {
        let mut out = Vec::with_capacity(1 + self.holes.len());
        out.push(self.contour.clone());
        out.extend(self.holes.iter().cloned());
        out
    }
}

/// Join style for Clipper2 polygon offsets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OffsetJoin {
    Miter,
    Square,
    Round,
}

impl OffsetJoin {
    fn to_clipper(self) -> JoinType {
        match self {
            Self::Miter => JoinType::Miter,
            Self::Square => JoinType::Square,
            Self::Round => JoinType::Round,
        }
    }
}

fn to_path64(poly: &[Point]) -> Path64 {
    poly.iter().map(|p| Point64::new(p.x, p.y)).collect()
}

fn from_path64(path: &Path64) -> Polygon {
    path.iter().map(|p| Point::new(p.x, p.y)).collect()
}

fn to_paths64(polygons: &[Polygon]) -> Paths64 {
    polygons.iter().map(|p| to_path64(p)).collect()
}

fn from_paths64(paths: &Paths64) -> Vec<Polygon> {
    paths
        .iter()
        .map(from_path64)
        .filter(|p| p.len() >= 3)
        .collect()
}

/// Union a set of polygons (NonZero fill).
pub fn union_polygons(polygons: &[Polygon]) -> Vec<Polygon> {
    if polygons.is_empty() {
        return Vec::new();
    }
    let subjects = to_paths64(polygons);
    from_paths64(&union_subjects_64(&subjects, FillRule::NonZero))
}

/// Subjects minus clips (NonZero fill).
pub fn difference_polygons(subjects: &[Polygon], clips: &[Polygon]) -> Vec<Polygon> {
    if subjects.is_empty() {
        return Vec::new();
    }
    if clips.is_empty() {
        return union_polygons(subjects);
    }
    from_paths64(&difference_64(
        &to_paths64(subjects),
        &to_paths64(clips),
        FillRule::NonZero,
    ))
}

/// Intersection of two polygon sets (NonZero fill).
pub fn intersect_polygons(a: &[Polygon], b: &[Polygon]) -> Vec<Polygon> {
    if a.is_empty() || b.is_empty() {
        return Vec::new();
    }
    from_paths64(&intersect_64(
        &to_paths64(a),
        &to_paths64(b),
        FillRule::NonZero,
    ))
}

/// Offset polygons by `delta_mm` (positive = expand, negative = shrink).
pub fn offset_polygons(polygons: &[Polygon], delta_mm: f64) -> Vec<Polygon> {
    offset_polygons_with_miter(polygons, delta_mm, 2.0)
}

/// Offset polygons by `delta_mm` using miter joins and an explicit `miter_limit`.
pub fn offset_polygons_with_miter(
    polygons: &[Polygon],
    delta_mm: f64,
    miter_limit: f64,
) -> Vec<Polygon> {
    offset_polygons_scaled(
        polygons,
        delta_mm * SCALING_FACTOR_F64,
        OffsetJoin::Miter,
        miter_limit,
    )
}

/// C++ `ClipperLib::jtSquare` offset (`discover_vertical_shells` regularization).
pub fn offset_polygons_square(polygons: &[Polygon], delta_mm: f64) -> Vec<Polygon> {
    offset_polygons_scaled(
        polygons,
        delta_mm * SCALING_FACTOR_F64,
        OffsetJoin::Square,
        2.0,
    )
}

/// Offset polygons by `delta_scaled` (in scaled integer units) with configurable join & miter limit.
pub fn offset_polygons_scaled(
    polygons: &[Polygon],
    delta_scaled: f64,
    join: OffsetJoin,
    miter_limit: f64,
) -> Vec<Polygon> {
    if polygons.is_empty() {
        return Vec::new();
    }
    let paths: Paths64 = polygons.iter().map(|p| to_path64(p)).collect();
    // Match Slic3r/BambuStudio Clipper1 semantics (`clipper.cpp:3516`):
    // MiterLimit is floored at 2.0 so 90° corners stay mitered even when callers pass 1.2/1.5.
    let effective_miter = miter_limit.max(2.0);
    inflate_paths_64(
        &paths,
        delta_scaled,
        join.to_clipper(),
        EndType::Polygon,
        effective_miter,
        0.25,
    )
    .iter()
    .map(from_path64)
    .filter(|p| p.len() >= 3)
    .collect()
}

/// Offset an open polyline by `delta_scaled` with butt/square caps (Slic3r `offset(Polyline, delta)`).
pub fn offset_polyline_scaled(polyline: &Polyline, delta_scaled: f64) -> Vec<Polygon> {
    if polyline.len() < 2 {
        return Vec::new();
    }
    let paths = vec![to_path64(polyline)];
    inflate_paths_64(
        &paths,
        delta_scaled,
        JoinType::Miter,
        EndType::Butt,
        2.0,
        0.25,
    )
    .iter()
    .map(from_path64)
    .filter(|p| p.len() >= 3)
    .collect()
}

/// Convert a [`PolyTree64`] hierarchy into [`ExPolygon`]s (optionally spatially sorted).
fn polytree_to_expolygons(tree: &PolyTree64, spatial_order: bool) -> Vec<ExPolygon> {
    let mut out = Vec::new();
    collect_expolygons(tree, 0, &mut out);
    if spatial_order {
        out.sort_by_key(|ep| {
            let p = ep.contour.first().copied().unwrap_or_default();
            (p.x, p.y)
        });
    }
    out
}

fn collect_expolygons(tree: &PolyTree64, parent_idx: usize, out: &mut Vec<ExPolygon>) {
    for &outer_idx in tree.nodes[parent_idx].children() {
        let contour = from_path64(tree.nodes[outer_idx].polygon());
        if contour.len() < 3 {
            continue;
        }
        let mut holes = Vec::new();
        for &hole_idx in tree.nodes[outer_idx].children() {
            let hole = from_path64(tree.nodes[hole_idx].polygon());
            if hole.len() >= 3 {
                holes.push(hole);
            }
            // Islands nested inside holes become top-level ExPolygons.
            collect_expolygons(tree, hole_idx, out);
        }
        out.push(ExPolygon { contour, holes });
    }
}

fn polytree_to_polygons(tree: &PolyTree64, spatial_order: bool) -> Vec<Polygon> {
    let mut out = Vec::new();
    fn visit(tree: &PolyTree64, idx: usize, out: &mut Vec<Polygon>) {
        for &child_idx in tree.nodes[idx].children() {
            let poly = from_path64(tree.nodes[child_idx].polygon());
            if poly.len() >= 3 {
                out.push(poly);
            }
            visit(tree, child_idx, out);
        }
    }
    visit(tree, 0, &mut out);
    if spatial_order {
        out.sort_by_key(|poly| {
            let p = poly.first().copied().unwrap_or_default();
            (p.x, p.y)
        });
    }
    out
}

/// Union polygons into hole-aware [`ExPolygon`]s (Slic3r `union_ex`).
pub fn union_ex(polygons: &[Polygon]) -> Vec<ExPolygon> {
    if polygons.is_empty() {
        return Vec::new();
    }
    let mut tree = PolyTree64::new();
    boolean_op_tree_64(
        ClipType::Union,
        FillRule::NonZero,
        &to_paths64(polygons),
        &Paths64::new(),
        &mut tree,
    );
    polytree_to_expolygons(&tree, false)
}

/// Difference `subjects - clips` into hole-aware [`ExPolygon`]s (Slic3r `diff_ex`).
/// Note: normalizes clip polygons to positive (CCW) orientation matching Slic3r's `diff_ex`.
pub fn diff_ex(subjects: &[Polygon], clips: &[Polygon]) -> Vec<ExPolygon> {
    if subjects.is_empty() {
        return Vec::new();
    }
    let mut norm_clips: Vec<Polygon> = clips.to_vec();
    for c in &mut norm_clips {
        crate::geometry::polygon_make_ccw(c);
    }
    let mut tree = PolyTree64::new();
    boolean_op_tree_64(
        ClipType::Difference,
        FillRule::NonZero,
        &to_paths64(subjects),
        &to_paths64(&norm_clips),
        &mut tree,
    );
    polytree_to_expolygons(&tree, false)
}

/// Intersection of `subjects` and `clips` into hole-aware [`ExPolygon`]s (Slic3r `intersection_ex`).
pub fn intersection_ex(subjects: &[Polygon], clips: &[Polygon]) -> Vec<ExPolygon> {
    if subjects.is_empty() || clips.is_empty() {
        return Vec::new();
    }
    let mut tree = PolyTree64::new();
    boolean_op_tree_64(
        ClipType::Intersection,
        FillRule::NonZero,
        &to_paths64(subjects),
        &to_paths64(clips),
        &mut tree,
    );
    polytree_to_expolygons(&tree, false)
}

/// Offset an [`ExPolygon`] by `delta_scaled` and return structured [`ExPolygon`]s (Slic3r `offset_ex`).
pub fn offset_ex(
    expoly: &ExPolygon,
    delta_scaled: f64,
    join: OffsetJoin,
    miter_limit: f64,
) -> Vec<ExPolygon> {
    let raw = offset_polygons_scaled(&expoly.to_polygons(), delta_scaled, join, miter_limit);
    union_ex(&raw)
}

/// Two-stage offset (`delta1_scaled` then `delta2_scaled`) returning [`ExPolygon`]s (Slic3r `offset2_ex`).
pub fn offset2_ex(
    expolys: &[ExPolygon],
    delta1_scaled: f64,
    delta2_scaled: f64,
    join: OffsetJoin,
    miter_limit: f64,
) -> Vec<ExPolygon> {
    let mut all_polys = Vec::new();
    for ep in expolys {
        all_polys.extend(ep.to_polygons());
    }
    let step1 = offset_polygons_scaled(&all_polys, delta1_scaled, join, miter_limit);
    let step2 = offset_polygons_scaled(&step1, delta2_scaled, join, miter_limit);
    union_ex(&step2)
}

/// Clip open polylines against clip polygons (Slic3r `intersection_pl`).
pub fn intersection_pl(polylines: &[Polyline], clips: &[Polygon]) -> Vec<Polyline> {
    if polylines.is_empty() || clips.is_empty() {
        return Vec::new();
    }
    let mut clipper = Clipper64::new();
    clipper.add_open_subject(&to_paths64(polylines));
    clipper.add_clip(&to_paths64(clips));
    let mut closed = Paths64::new();
    let mut open = Paths64::new();
    clipper.execute(
        ClipType::Intersection,
        FillRule::NonZero,
        &mut closed,
        Some(&mut open),
    );
    open.iter()
        .map(from_path64)
        .filter(|p| p.len() >= 2)
        .collect()
}

/// Subtract clip polygons from open polylines (Slic3r `diff_pl`).
pub fn diff_pl(polylines: &[Polyline], clips: &[Polygon]) -> Vec<Polyline> {
    if polylines.is_empty() {
        return Vec::new();
    }
    if clips.is_empty() {
        return polylines.to_vec();
    }
    let mut clipper = Clipper64::new();
    clipper.add_open_subject(&to_paths64(polylines));
    clipper.add_clip(&to_paths64(clips));
    let mut closed = Paths64::new();
    let mut open = Paths64::new();
    clipper.execute(
        ClipType::Difference,
        FillRule::NonZero,
        &mut closed,
        Some(&mut open),
    );
    open.iter()
        .map(from_path64)
        .filter(|p| p.len() >= 2)
        .collect()
}

/// Wrapper around a Clipper2 polygon hierarchy tree (Slic3r `ClipperLib::PolyTree`).
pub struct PolyTree {
    inner: PolyTree64,
}

impl PolyTree {
    /// Traverse the tree into flat [`Polygon`]s (optionally spatially ordered).
    pub fn to_polygons(&self, spatial_order: bool) -> Vec<Polygon> {
        polytree_to_polygons(&self.inner, spatial_order)
    }

    /// Traverse the tree into structured [`ExPolygon`]s (optionally spatially ordered).
    pub fn to_expolygons(&self, spatial_order: bool) -> Vec<ExPolygon> {
        polytree_to_expolygons(&self.inner, spatial_order)
    }
}

/// Union polygons into a [`PolyTree`] (Slic3r `union_pt`).
pub fn union_poly_tree(polygons: &[Polygon]) -> PolyTree {
    let mut tree = PolyTree64::new();
    if !polygons.is_empty() {
        boolean_op_tree_64(
            ClipType::Union,
            FillRule::NonZero,
            &to_paths64(polygons),
            &Paths64::new(),
            &mut tree,
        );
    }
    PolyTree { inner: tree }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::point::Point;

    fn square(size_mm: f64) -> Polygon {
        vec![
            Point::from_mm(0.0, 0.0),
            Point::from_mm(size_mm, 0.0),
            Point::from_mm(size_mm, size_mm),
            Point::from_mm(0.0, size_mm),
        ]
    }

    #[test]
    fn union_overlapping_squares() {
        let a = square(10.0);
        let b = vec![
            Point::from_mm(5.0, 5.0),
            Point::from_mm(15.0, 5.0),
            Point::from_mm(15.0, 15.0),
            Point::from_mm(5.0, 15.0),
        ];
        let out = union_polygons(&[a, b]);
        assert_eq!(out.len(), 1);
        assert!(out[0].len() >= 6);
    }

    #[test]
    fn offset_expands_square() {
        let poly = square(10.0);
        let grown = offset_polygons(&[poly], 1.0);
        assert_eq!(grown.len(), 1);
        let xs: Vec<i64> = grown[0].iter().map(|p| p.x).collect();
        let min_x = *xs.iter().min().unwrap();
        let max_x = *xs.iter().max().unwrap();
        // 10mm square grown by 1mm → width ~12mm
        let width_mm = crate::unscale(max_x - min_x);
        assert!((width_mm - 12.0).abs() < 0.05, "width_mm={width_mm}");
    }

    #[test]
    fn difference_removes_overlap() {
        let a = square(10.0);
        let hole = vec![
            Point::from_mm(2.0, 2.0),
            Point::from_mm(8.0, 2.0),
            Point::from_mm(8.0, 8.0),
            Point::from_mm(2.0, 8.0),
        ];
        let out = difference_polygons(std::slice::from_ref(&a), &[hole]);
        assert!(!out.is_empty());
        let overlap = intersect_polygons(&[a], &[square(1.0)]);
        assert!(!overlap.is_empty());
    }
}
