//! Upstream Bambu Studio `fff_print` & `libslic3r` slicer conformance suite.
//!
//! Ported hermetically from:
//! - `tests/libslic3r/test_elephant_foot_compensation.cpp` (all scenarios incl. GH #2085 & #2998)
//! - `tests/fff_print/test_fill.cpp`
//! - `tests/fff_print/test_printobject.cpp`
//! - `tests/fff_print/test_print.cpp`
//! - `tests/fff_print/test_skirt_brim.cpp`
//! - `tests/fff_print/test_support_material.cpp`
//! - `tests/fff_print/test_support_material_on_wipe_tower.cpp`

use std::f64::consts::PI;

use elysian_config::{BrimType, InfillPattern, SliceSettings, SupportType};
use elysian_geom::{union_polygons, Point, Polygon, TriangleMesh};
use elysian_slicer::{
    compute_support_layers_z, elephant_foot_compensation, fill_rectilinear, generate_object_layers,
    point_in_polygons, slice_mesh, support_material_on_wipe_tower, ExPolygon,
    SupportWipeTowerObject,
};

fn pts_scaled(raw: &[(i64, i64)]) -> Polygon {
    raw.iter().map(|&(x, y)| Point::new(x, y)).collect()
}

fn pts_mm(raw: &[(f64, f64)]) -> Polygon {
    raw.iter().map(|&(x, y)| Point::from_mm(x, y)).collect()
}

fn flow_min_contour_width_mm(width_mm: f64, height_mm: f64) -> f64 {
    let spacing = width_mm - height_mm * (1.0 - std::f64::consts::FRAC_PI_4);
    width_mm + spacing
}

fn is_efc_result_smaller(efc: &ExPolygon, orig: &ExPolygon) -> bool {
    let efc_area = efc.area_mm2();
    let orig_area = orig.area_mm2();
    efc_area > 0.0 && efc_area < orig_area && efc.has_valid_orientation()
}

fn circle_poly_mm(cx: f64, cy: f64, r: f64, steps: usize, ccw: bool) -> Polygon {
    let mut pts = Vec::with_capacity(steps);
    for i in 0..steps {
        let a = if ccw {
            2.0 * PI * (i as f64) / (steps as f64)
        } else {
            -2.0 * PI * (i as f64) / (steps as f64)
        };
        pts.push(Point::from_mm(cx + r * a.cos(), cy + r * a.sin()));
    }
    pts
}

// =========================================================================
// 1. Upstream `libslic3r/test_elephant_foot_compensation.cpp`
// =========================================================================

#[test]
fn upstream_efc_tiny_contour_is_not_compensated() {
    // Exact scaled coordinates from `test_elephant_foot_compensation.cpp:434`.
    let expoly = ExPolygon::new(
        pts_scaled(&[
            (133_382_606, 94_912_473),
            (134_232_493, 95_001_115),
            (133_783_926, 95_159_440),
            (133_441_897, 95_180_666),
            (133_408_242, 95_191_984),
            (133_339_012, 95_166_830),
            (132_991_642, 95_011_087),
            (133_206_549, 94_908_304),
        ]),
        Vec::new(),
    );
    let min_w = flow_min_contour_width_mm(0.42, 0.2);
    let compensated = elephant_foot_compensation(&expoly, min_w, 0.2);
    assert_eq!(
        compensated, expoly,
        "tiny contour must be preserved untouched"
    );
}

#[test]
fn upstream_efc_large_box_is_smaller_and_valid() {
    let expoly = ExPolygon::new(
        pts_scaled(&[
            (0, 0),
            (50_000_000, 0),
            (50_000_000, 50_000_000),
            (0, 50_000_000),
        ]),
        Vec::new(),
    );
    let min_w = flow_min_contour_width_mm(0.42, 0.2);
    let compensated = elephant_foot_compensation(&expoly, min_w, 0.21);
    assert!(
        is_efc_result_smaller(&compensated, &expoly),
        "50mm box compensated area={} orig={}",
        compensated.area_mm2(),
        expoly.area_mm2()
    );
    // Exact inward inset of 0.21mm on 50x50mm box -> ~49.58^2 = 2458.18 mm².
    let expected = 49.58 * 49.58;
    assert!(
        (compensated.area_mm2() - expected).abs() < 2.0,
        "expected ~{expected:.2}, got {:.2}",
        compensated.area_mm2()
    );
}

#[test]
fn upstream_efc_contour_with_hole_does_not_pinch() {
    // Outer shape with internal hole (CW), matching upstream `contour_with_hole` invariant.
    let expoly = ExPolygon::new(
        pts_mm(&[(0.0, 0.0), (40.0, 0.0), (40.0, 40.0), (0.0, 40.0)]),
        vec![pts_mm(&[
            (15.0, 15.0),
            (15.0, 25.0),
            (25.0, 25.0),
            (25.0, 15.0),
        ])],
    );
    let min_w = flow_min_contour_width_mm(0.42, 0.2);
    let compensated = elephant_foot_compensation(&expoly, min_w, 0.2);
    assert!(is_efc_result_smaller(&compensated, &expoly));
    assert_eq!(compensated.holes.len(), 1);
}

#[test]
fn upstream_efc_thin_ring_gh_2085_never_pinches() {
    // GH #2085: thin circular ring OD 15.6mm (R=7.8mm), ID 13.6mm (r=6.8mm, wall thickness 1.0mm).
    let outer = circle_poly_mm(7.8, 7.8, 7.8, 128, true);
    let hole = circle_poly_mm(7.8, 7.8, 6.798, 128, false);
    let expoly = ExPolygon::new(outer, vec![hole]);
    let min_w = flow_min_contour_width_mm(0.42, 0.2);
    let compensated = elephant_foot_compensation(&expoly, min_w, 0.25);
    assert!(
        is_efc_result_smaller(&compensated, &expoly),
        "thin ring GH #2085 must remain valid and smaller without collapsing: comp_area={} orig_area={} valid={}",
        compensated.area_mm2(),
        expoly.area_mm2(),
        compensated.has_valid_orientation()
    );
    assert_eq!(
        compensated.holes.len(),
        1,
        "thin ring hole must remain intact"
    );
    // Naive uniform -0.25mm offset would lose half the wall (area drop > 50%); medial EFC preserves >= 60% of the ring.
    assert!(
        compensated.area_mm2() > expoly.area_mm2() * 0.55,
        "thin ring was over-shrunk: comp={} orig={}",
        compensated.area_mm2(),
        expoly.area_mm2()
    );
}

#[test]
fn upstream_efc_rectangle_with_narrow_tab_partial_and_full() {
    // 10x10mm rectangle with a narrow 0.8mm tab sticking out from x=10 to x=20.
    let rect = pts_mm(&[(0.0, 0.0), (10.0, 0.0), (10.0, 10.0), (0.0, 10.0)]);
    let tab = pts_mm(&[(9.99, 5.0), (20.0, 5.0), (20.0, 5.8), (9.99, 5.8)]);
    let merged = union_polygons(&[rect, tab]);
    assert_eq!(merged.len(), 1);
    let expoly = ExPolygon::new(merged[0].clone(), Vec::new());

    // Partially compensated: Flow(0.45, 0.2), comp=0.25mm
    let partial = elephant_foot_compensation(&expoly, flow_min_contour_width_mm(0.45, 0.2), 0.25);
    assert!(is_efc_result_smaller(&partial, &expoly));
    // Verify narrow tab tip near x=20 is preserved (not annihilated!).
    let max_x_partial = partial
        .contour
        .iter()
        .map(|p| p.to_mm().0)
        .fold(f64::NEG_INFINITY, f64::max);
    assert!(
        max_x_partial > 19.0,
        "narrow 0.8mm tab was annihilated by partial EFC: max_x={max_x_partial}"
    );

    // Fully compensated: Flow(0.35, 0.2), comp=0.17mm
    let full = elephant_foot_compensation(&expoly, flow_min_contour_width_mm(0.35, 0.2), 0.17);
    assert!(is_efc_result_smaller(&full, &expoly));
}

#[test]
fn upstream_efc_box_with_hole_close_to_wall_gh_2998() {
    // GH #2998: 20x20mm box with circular hole centered at (10, 3.7), radius 3.2mm
    // (wall thickness at bottom edge is only 0.50mm).
    let outer = pts_mm(&[(0.0, 0.0), (20.0, 0.0), (20.0, 20.0), (0.0, 20.0)]);
    let hole = circle_poly_mm(10.0, 3.7, 3.198, 96, false);
    let expoly = ExPolygon::new(outer, vec![hole]);
    let min_w = flow_min_contour_width_mm(0.42, 0.2);
    let compensated = elephant_foot_compensation(&expoly, min_w, 0.25);
    assert!(
        is_efc_result_smaller(&compensated, &expoly),
        "GH #2998 box-with-hole-close-to-wall failed: area={} orig={}",
        compensated.area_mm2(),
        expoly.area_mm2()
    );
    assert_eq!(
        compensated.holes.len(),
        1,
        "thin wall between hole and outer edge must not break open"
    );
}

// =========================================================================
// 2. Upstream `fff_print/test_fill.cpp`
// =========================================================================

#[test]
fn upstream_fill_rectilinear_square_all_rotations_and_diamond() {
    let base = [(0.0, 0.0), (100.0, 0.0), (100.0, 100.0), (0.0, 100.0)];
    for rot in 0..4 {
        let mut pts = Vec::with_capacity(4);
        for i in 0..4 {
            let (x, y) = base[(rot + i) % 4];
            pts.push(Point::from_mm(x, y));
        }
        let paths = fill_rectilinear(&[pts], 25.0, 0, -90.0);
        assert!(
            !paths.is_empty(),
            "square rotation {rot} produced empty rectilinear fill"
        );
        let total_len: f64 = paths
            .iter()
            .map(|p| {
                p.windows(2)
                    .map(|w| {
                        let (x0, y0) = w[0].to_mm();
                        let (x1, y1) = w[1].to_mm();
                        (x1 - x0).hypot(y1 - y0)
                    })
                    .sum::<f64>()
            })
            .sum();
        assert!(
            total_len >= 300.0,
            "expected >= 300mm of rectilinear lines on 100x100 square (rot={rot}), got {total_len}"
        );
    }

    // Diamond with endpoints on grid.
    let diamond = pts_mm(&[
        (0.0, 0.0),
        (100.0, 0.0),
        (150.0, 50.0),
        (100.0, 100.0),
        (0.0, 100.0),
        (-50.0, 50.0),
    ]);
    let paths = fill_rectilinear(&[diamond], 25.0, 0, -90.0);
    assert!(!paths.is_empty(), "diamond produced empty rectilinear fill");
}

#[test]
fn upstream_fill_rectilinear_square_with_hole_never_crosses_hole() {
    let square = pts_mm(&[(0.0, 0.0), (100.0, 0.0), (100.0, 100.0), (0.0, 100.0)]);
    // CW hole (25..75, 25..75).
    let hole = pts_mm(&[(25.0, 25.0), (25.0, 75.0), (75.0, 75.0), (75.0, 25.0)]);
    let region = vec![square, hole];

    let angles_deg = [-90.0, -45.0, -180.0, 90.0, 180.0];
    let spacings = [25.0, 5.0, 7.5, 8.5];

    for &angle in &angles_deg {
        for &spacing in &spacings {
            let paths = fill_rectilinear(&region, spacing, 0, angle);
            assert!(
                !paths.is_empty(),
                "empty fill for angle={angle} spacing={spacing}"
            );
            for path in &paths {
                for seg in path.windows(2) {
                    let (x0, y0) = seg[0].to_mm();
                    let (x1, y1) = seg[1].to_mm();
                    // Sample interior points along each segment to ensure zero crossing of the (25,75)x(25,75) hole.
                    for step in 0..=8 {
                        let t = step as f64 / 8.0;
                        let x = x0 + (x1 - x0) * t;
                        let y = y0 + (y1 - y0) * t;
                        let strictly_inside_hole = x > 25.05 && x < 74.95 && y > 25.05 && y < 74.95;
                        assert!(
                            !strictly_inside_hole,
                            "rectilinear path crossed hole at ({x:.2}, {y:.2}) for angle={angle} spacing={spacing}"
                        );
                        assert!(
                            (-0.05..=100.05).contains(&x) && (-0.05..=100.05).contains(&y),
                            "path escaped outer square at ({x:.2}, {y:.2})"
                        );
                    }
                }
            }
        }
    }
}

#[test]
fn upstream_fill_rectilinear_rotated_square_no_missing_segments() {
    let base = [(0.0, 0.0), (50.0, 0.0), (50.0, 50.0), (0.0, 50.0)];
    for &rot_deg in &[0.0_f64, 45.0] {
        let rad = rot_deg.to_radians();
        let (s, c) = rad.sin_cos();
        let poly: Polygon = base
            .iter()
            .map(|&(x, y)| Point::from_mm(x * c - y * s, x * s + y * c))
            .collect();
        let paths = fill_rectilinear(std::slice::from_ref(&poly), 0.65, 0, 0.0);
        assert!(
            !paths.is_empty(),
            "rotated square ({rot_deg} deg) missing fill"
        );
        // Verify center of rotated square is surrounded by generated infill segments.
        let cx = 25.0 * c - 25.0 * s;
        let cy = 25.0 * s + 25.0 * c;
        let has_near_center = paths.iter().any(|p| {
            p.windows(2).any(|w| {
                let (x0, y0) = w[0].to_mm();
                let (x1, y1) = w[1].to_mm();
                let mx = 0.5 * (x0 + x1);
                let my = 0.5 * (y0 + y1);
                (mx - cx).hypot(my - cy) < 5.0
            })
        });
        assert!(
            has_near_center,
            "rotated square ({rot_deg} deg) has missing segments near center"
        );
        assert!(point_in_polygons(Point::from_mm(cx, cy), &[poly]));
    }
}

// =========================================================================
// 3. Upstream `fff_print/test_printobject.cpp`
// =========================================================================

#[test]
fn upstream_printobject_object_layer_heights() {
    // Case 1: 20mm cube, first=2, lh=2, noz=3 -> 10 layers at 2mm steps.
    let s1 = SliceSettings {
        first_layer_height_mm: 2.0,
        layer_height_mm: 2.0,
        nozzle_diameter_mm: 3.0,
        min_layer_height_mm: 0.5,
        max_layer_height_mm: 3.0,
        ..SliceSettings::default()
    };
    let l1 = generate_object_layers(20.0, &s1);
    assert_eq!(l1.len(), 10);
    let mut prev = 0.0;
    for spec in &l1 {
        assert!((spec.print_z_mm - prev - 2.0).abs() < 1e-6);
        prev = spec.print_z_mm;
    }

    // Case 2: 20mm cube, first=2, lh=10, noz=11 -> 3 layers (2, 12, 22).
    let s2 = SliceSettings {
        first_layer_height_mm: 2.0,
        layer_height_mm: 10.0,
        nozzle_diameter_mm: 11.0,
        min_layer_height_mm: 0.5,
        max_layer_height_mm: 11.0,
        ..SliceSettings::default()
    };
    let l2 = generate_object_layers(20.0, &s2);
    assert_eq!(l2.len(), 3);
    assert!((l2[0].print_z_mm - 2.0).abs() < 1e-6);
    assert!((l2[1].print_z_mm - 12.0).abs() < 1e-6);

    // Case 3: 20mm cube, first=2, lh=15, noz=16 -> 2 layers (2, 17).
    let s3 = SliceSettings {
        first_layer_height_mm: 2.0,
        layer_height_mm: 15.0,
        nozzle_diameter_mm: 16.0,
        min_layer_height_mm: 0.5,
        max_layer_height_mm: 16.0,
        ..SliceSettings::default()
    };
    let l3 = generate_object_layers(20.0, &s3);
    assert_eq!(l3.len(), 2);
    assert!((l3[0].print_z_mm - 2.0).abs() < 1e-6);
    assert!((l3[1].print_z_mm - 17.0).abs() < 1e-6);
}

// =========================================================================
// 4. Upstream `fff_print/test_print.cpp`
// =========================================================================

#[test]
fn upstream_print_perimeters_islands_and_loop_counts() {
    let cube = TriangleMesh::cube(20.0);
    let settings = SliceSettings {
        infill_density: 0.0,
        wall_loops: 3,
        layer_height_mm: 0.3,
        first_layer_height_mm: 0.35,
        top_shell_layers: 0,
        bottom_shell_layers: 0,
        ..SliceSettings::default()
    };
    let res = slice_mesh(&cube, &settings).unwrap();
    assert_eq!(res.layers.len(), 66);
    for layer in &res.layers {
        assert_eq!(layer.outer_walls.len(), 1);
        assert_eq!(layer.outer_walls.len() + layer.inner_walls.len(), 3);
    }
}

#[test]
fn upstream_print_skirt_two_loops() {
    let cube = TriangleMesh::cube(20.0);
    let settings = SliceSettings {
        skirt_loops: 2,
        skirt_height: 1,
        skirt_distance_mm: 1.0,
        brim_type: BrimType::NoBrim,
        ..SliceSettings::default()
    };
    let res = slice_mesh(&cube, &settings).unwrap();
    assert_eq!(res.layers[0].skirt.len(), 2);
    assert!(res.layers[1].skirt.is_empty());
}

#[test]
fn upstream_print_changing_top_solid_layers_preserves_bottom_solid() {
    let cube = TriangleMesh::cube(20.0);
    let mut settings = SliceSettings {
        top_shell_layers: 2,
        bottom_shell_layers: 1,
        top_shell_thickness_mm: 0.0,
        bottom_shell_thickness_mm: 0.0,
        layer_height_mm: 0.25,
        first_layer_height_mm: 0.25,
        infill_pattern: InfillPattern::Rectilinear,
        ..SliceSettings::default()
    };
    let res2 = slice_mesh(&cube, &settings).unwrap();
    assert_eq!(res2.layers.len(), 80);
    assert!(!res2.layers[0].bottom_surface.is_empty());
    assert!(!res2.layers[79].top_surface.is_empty());
    assert!(!res2.layers[78].solid_infill.is_empty() || !res2.layers[78].top_surface.is_empty());

    settings.top_shell_layers = 3;
    let res3 = slice_mesh(&cube, &settings).unwrap();
    assert_eq!(res3.layers.len(), 80);
    assert!(
        !res3.layers[0].bottom_surface.is_empty(),
        "bottom solid layer 0 must be preserved when top_shell_layers changes"
    );
    assert!(!res3.layers[79].top_surface.is_empty());
    assert!(!res3.layers[78].solid_infill.is_empty() || !res3.layers[78].top_surface.is_empty());
    assert!(!res3.layers[77].solid_infill.is_empty() || !res3.layers[77].top_surface.is_empty());
}

#[test]
fn upstream_print_brim_exact_loop_counts() {
    let cube = TriangleMesh::cube(20.0);

    // 3mm brim @ 1mm first-layer width -> 3 loops.
    let s3 = SliceSettings {
        brim_type: BrimType::OuterOnly,
        brim_width_mm: 3.0,
        initial_layer_line_width_mm: 1.0,
        skirt_loops: 0,
        ..SliceSettings::default()
    };
    assert_eq!(slice_mesh(&cube, &s3).unwrap().layers[0].brim.len(), 3);

    // 6mm brim @ 1mm first-layer width -> 6 loops.
    let s6 = SliceSettings {
        brim_width_mm: 6.0,
        ..s3.clone()
    };
    assert_eq!(slice_mesh(&cube, &s6).unwrap().layers[0].brim.len(), 6);

    // 6mm brim @ 0.5mm first-layer width -> 12..14 loops.
    let s12 = SliceSettings {
        initial_layer_line_width_mm: 0.5,
        ..s6
    };
    let n12 = slice_mesh(&cube, &s12).unwrap().layers[0].brim.len();
    assert!(
        (12..=14).contains(&n12),
        "expected 12..=14 brim loops for 6mm @ 0.5mm, got {n12}"
    );
}

// =========================================================================
// 5. Upstream `fff_print/test_skirt_brim.cpp`
// =========================================================================

#[test]
fn upstream_skirt_brim_height_brim_width_and_edge_cases() {
    let cube = TriangleMesh::cube(20.0);

    // skirt_height = 5 honored across exactly 5 layers.
    let s_height = SliceSettings {
        skirt_loops: 1,
        skirt_height: 5,
        brim_type: BrimType::NoBrim,
        ..SliceSettings::default()
    };
    let r_height = slice_mesh(&cube, &s_height).unwrap();
    let skirt_layers = r_height
        .layers
        .iter()
        .filter(|l| !l.skirt.is_empty())
        .count();
    assert_eq!(skirt_layers, 5);

    // brim_width = 5 generates brim on L0.
    let s_brim = SliceSettings {
        skirt_loops: 0,
        brim_type: BrimType::OuterOnly,
        brim_width_mm: 5.0,
        ..SliceSettings::default()
    };
    assert!(!slice_mesh(&cube, &s_brim).unwrap().layers[0]
        .brim
        .is_empty());

    // Skirt area smaller than brim (skirts=1, brim_width=10) slices cleanly.
    let s_small_skirt = SliceSettings {
        skirt_loops: 1,
        skirt_height: 1,
        brim_type: BrimType::OuterOnly,
        brim_width_mm: 10.0,
        ..SliceSettings::default()
    };
    let r_small = slice_mesh(&cube, &s_small_skirt).unwrap();
    assert!(!r_small.layers[0].brim.is_empty());
    assert!(!r_small.layers[0].skirt.is_empty());

    // skirt_height = 0 with skirts > 0 slices cleanly and emits 0 skirt loops.
    let s_zero = SliceSettings {
        skirt_loops: 2,
        skirt_height: 0,
        ..SliceSettings::default()
    };
    let r_zero = slice_mesh(&cube, &s_zero).unwrap();
    assert!(r_zero.layers.iter().all(|l| l.skirt.is_empty()));

    // brim_width = 1 with initial_layer_line_width = 0.5 -> 2 brim loops.
    let s_two = SliceSettings {
        skirt_loops: 0,
        brim_type: BrimType::OuterOnly,
        brim_width_mm: 1.0,
        initial_layer_line_width_mm: 0.5,
        ..SliceSettings::default()
    };
    assert_eq!(slice_mesh(&cube, &s_two).unwrap().layers[0].brim.len(), 2);

    // Large skirt distance + multiple loops slices cleanly without crash.
    let s_wide = SliceSettings {
        skirt_loops: 3,
        skirt_height: 1,
        skirt_distance_mm: 20.0,
        ..SliceSettings::default()
    };
    let r_wide = slice_mesh(&cube, &s_wide).unwrap();
    assert_eq!(r_wide.layers[0].skirt.len(), 3);
}

// =========================================================================
// 6. Upstream `fff_print/test_support_material.cpp`
// =========================================================================

#[test]
fn upstream_support_three_raft_layers_created() {
    let cube = TriangleMesh::cube(20.0);
    let settings = SliceSettings {
        enable_support: true,
        raft_layers: 3,
        ..SliceSettings::default()
    };
    let res = slice_mesh(&cube, &settings).unwrap();
    let raft_layers = res
        .layers
        .iter()
        .take_while(|l| {
            l.outer_walls.is_empty() && (!l.support.is_empty() || !l.support_interface.is_empty())
        })
        .count();
    assert_eq!(raft_layers, 3);
    assert_eq!(res.layers.len(), 100 + 3);
}

#[test]
fn upstream_support_layers_z_and_independent_interleaving() {
    let table = TriangleMesh::overhang_table(8.0, 8.0, 24.0, 4.0);

    // Port all 3 `WHEN` branches from `test_support_material.cpp:74-118`.
    for &(first_h, lh, noz) in &[(0.4, 0.2, 0.4), (0.3, 0.2, 0.4), (0.3, 0.4, 0.4)] {
        let settings = SliceSettings {
            enable_support: true,
            support_type: SupportType::Classic,
            independent_support_layer_height: true,
            first_layer_height_mm: first_h,
            layer_height_mm: lh,
            nozzle_diameter_mm: noz,
            min_layer_height_mm: 0.07,
            max_layer_height_mm: 0.28,
            enable_prime_tower: false,
            infill_pattern: InfillPattern::Rectilinear,
            ..SliceSettings::default()
        };
        let res = slice_mesh(&table, &settings).unwrap();
        let sup_zs: Vec<f64> = res
            .layers
            .iter()
            .filter(|l| !l.support.is_empty() || !l.support_interface.is_empty())
            .map(|l| l.print_z_mm)
            .collect();
        assert!(
            sup_zs.len() >= 5,
            "expected support layers for (first={first_h}, lh={lh}), got {}",
            sup_zs.len()
        );
        // First support layer honors first_layer_height.
        assert!(
            (sup_zs[0] - first_h).abs() < 1e-4,
            "first support z={} != first_layer_height={first_h}",
            sup_zs[0]
        );
        let eff_max = noz.min(settings.max_layer_height_mm).max(lh.min(noz));
        let eff_min = settings.min_layer_height_mm.min(lh);
        for pair in sup_zs.windows(2) {
            let dz = pair[1] - pair[0];
            assert!(
                dz >= eff_min - 1e-3,
                "null/negative/too-thin support layer delta {dz} (min={eff_min})"
            );
            assert!(
                dz <= eff_max + 1e-3,
                "support layer delta {dz} thicker than max {eff_max}"
            );
        }
    }

    // Verify independent_support_layer_height produces fewer support layers AND interleaves
    // dedicated support-only Z stops compared to synchronized support.
    let sync_settings = SliceSettings {
        enable_support: true,
        support_type: SupportType::Tree,
        independent_support_layer_height: false,
        layer_height_mm: 0.20,
        first_layer_height_mm: 0.20,
        max_layer_height_mm: 0.28,
        nozzle_diameter_mm: 0.40,
        enable_prime_tower: false,
        infill_pattern: InfillPattern::Rectilinear,
        ..SliceSettings::default()
    };
    let indep_settings = SliceSettings {
        independent_support_layer_height: true,
        ..sync_settings.clone()
    };
    let sync_res = slice_mesh(&table, &sync_settings).unwrap();
    let indep_res = slice_mesh(&table, &indep_settings).unwrap();
    let sync_sup = sync_res
        .layers
        .iter()
        .filter(|l| !l.support.is_empty() || !l.support_interface.is_empty())
        .count();
    let indep_sup = indep_res
        .layers
        .iter()
        .filter(|l| !l.support.is_empty() || !l.support_interface.is_empty())
        .count();
    assert!(
        indep_sup < sync_sup,
        "independent support should need fewer support layers than synchronized: indep={indep_sup} sync={sync_sup}"
    );
    let support_only = indep_res
        .layers
        .iter()
        .filter(|l| {
            l.contours.is_empty() && (!l.support.is_empty() || !l.support_interface.is_empty())
        })
        .count();
    assert!(
        support_only > 0,
        "independent support should interleave dedicated support-only Z stops"
    );
    assert!(indep_res.layers.len() > sync_res.layers.len());
    // Layers remain sorted by print_z_mm with contiguous indices.
    for (i, l) in indep_res.layers.iter().enumerate() {
        assert_eq!(l.index, i);
        if i > 0 {
            assert!(l.print_z_mm >= indep_res.layers[i - 1].print_z_mm - 1e-6);
        }
    }

    // Direct `compute_support_layers_z` check matching Eous P1 parameters (0.20 -> 2.00 @ max 0.28).
    let plan = compute_support_layers_z(&[2.0], &[], 0.20, 0.20, 0.07, 0.28, 0.40);
    assert_eq!(plan.len(), 8); // 0.20 + 7 steps of 0.257143mm up to 2.00
    assert!((plan[1].0 - (0.20 + 1.8 / 7.0)).abs() < 1e-6);
}

// =========================================================================
// 7. Upstream `fff_print/test_support_material_on_wipe_tower.cpp` (All 5 rules)
// =========================================================================

fn make_wipe_tower_support_settings() -> SliceSettings {
    SliceSettings {
        enable_prime_tower: true,
        enable_support: true,
        timelapse_type: 1, // smooth timelapse
        filament_count: 2,
        ..SliceSettings::default()
    }
}

fn wt_obj(
    enable_support: bool,
    object_filaments_1based: Vec<i32>,
    support_filament: i32,
    support_interface_filament: i32,
) -> SupportWipeTowerObject {
    SupportWipeTowerObject {
        object_filaments_1based,
        enable_support,
        support_filament,
        support_interface_filament,
    }
}

#[test]
fn upstream_support_material_on_wipe_tower_all_5_rules() {
    let settings = make_wipe_tower_support_settings();

    // 1. PLA model with Supp.PLA interface (support=0, interface=2) -> true
    let pla_supp_pla = [wt_obj(true, vec![1], 0, 2)];
    assert!(support_material_on_wipe_tower(&settings, &pla_supp_pla));

    // 2. TPU model with PLA support (support=2, interface=2) -> true
    let tpu_pla = [wt_obj(true, vec![1], 2, 2)];
    assert!(support_material_on_wipe_tower(&settings, &tpu_pla));

    // 3. PLA/PETG cross support interfaces -> true
    let pla_petg_cross = [wt_obj(true, vec![1], 0, 2), wt_obj(true, vec![2], 0, 1)];
    assert!(support_material_on_wipe_tower(&settings, &pla_petg_cross));

    // 4. Default support filament (support=0, interface=0) -> false
    let default_support = [wt_obj(true, vec![1], 0, 0)];
    assert!(!support_material_on_wipe_tower(&settings, &default_support));

    // 5. Support same as model body (ext=1, support=1, interface=1) -> false
    let same_as_body = [wt_obj(true, vec![1], 1, 1)];
    assert!(!support_material_on_wipe_tower(&settings, &same_as_body));

    // Guard: disabled wipe tower or disabled support -> false even with distinct support filament.
    let mut no_tower = settings.clone();
    no_tower.enable_prime_tower = false;
    assert!(!support_material_on_wipe_tower(&no_tower, &tpu_pla));

    let mut no_support = settings;
    no_support.enable_support = false;
    let no_support_obj = [wt_obj(false, vec![1], 2, 2)];
    assert!(!support_material_on_wipe_tower(
        &no_support,
        &no_support_obj
    ));
}
