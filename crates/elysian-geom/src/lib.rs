//! Scaled integer geometry, Clipper2 wrappers, and triangle meshes.
//!
//! Coordinates use Slic3r's `SCALING_FACTOR` (1e6) so polygon booleans stay
//! on integers.

#![forbid(unsafe_code)]

mod arc_fitter;
mod bvh;
mod clipper;
mod geometry;
mod mesh;
mod point;

pub use arc_fitter::{
    calc_arc_length_mm, douglas_peucker, fit_arcs_and_simplify, ArcDir, ArcSegment, PathFit,
    PathFitKind,
};
pub use bvh::{Bvh, RayHit};
pub use clipper::{
    diff_ex, diff_pl, difference_polygons, intersect_polygons, intersection_ex, intersection_pl,
    offset2_ex, offset_ex, offset_polygons, offset_polygons_scaled, offset_polygons_square,
    offset_polygons_with_miter, offset_polyline_scaled, union_ex, union_poly_tree, union_polygons,
    ExPolygon, OffsetJoin, PolyTree,
};
pub use geometry::{
    chain_points, chain_polylines, circle_center_taubin_newton, circle_center_taubin_newton_points,
    convex_hull, convex_polygons_intersect, directions_parallel, min_area_bounding_box,
    polygon_area, polygon_centroid, polygon_concave_points, polygon_contains,
    polygon_convex_points, polygon_is_ccw, polygon_is_convex, polygon_is_cw, polygon_is_valid,
    polygon_line_intersection, polygon_lines, polygon_make_ccw, polygon_make_cw, polygon_simplify,
    polygon_split_at_first_point, polygon_split_at_index, polygon_split_at_vertex,
    polygon_triangulate_convex, polyline_length, polyline_lines, remove_collinear_points,
    rotate_point, smallest_enclosing_circle_welzl, Circle2D, Line, MinAreaBox, GEOM_EPSILON,
    SCALED_EPSILON,
};
pub use mesh::{Aabb3, TriangleMesh};
pub use point::{
    clip_end, scale, unscale, Point, Polygon, Polyline, SCALING_FACTOR, SCALING_FACTOR_F64,
};

pub type Polygons = Vec<Polygon>;
