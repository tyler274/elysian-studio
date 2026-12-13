//! Conformance suite ported from upstream BambuStudio `tests/libslic3r/`:
//! - `test_geometry.cpp`
//! - `test_polygon.cpp`
//! - `test_clipper_offset.cpp`
//! - `test_clipper_utils.cpp`
//! - `test_aabbindirect.cpp`

use std::f64::consts::PI;

use elysian_geom::{
    chain_points, chain_polylines, circle_center_taubin_newton, circle_center_taubin_newton_points,
    convex_hull, convex_polygons_intersect, diff_ex, diff_pl, directions_parallel, intersection_ex,
    intersection_pl, offset2_ex, offset_ex, offset_polygons_scaled, offset_polyline_scaled,
    polygon_area, polygon_centroid, polygon_concave_points, polygon_contains,
    polygon_convex_points, polygon_is_ccw, polygon_is_convex, polygon_is_cw, polygon_is_valid,
    polygon_line_intersection, polygon_lines, polygon_make_ccw, polygon_make_cw, polygon_simplify,
    polygon_split_at_first_point, polygon_split_at_index, polygon_split_at_vertex,
    polygon_triangulate_convex, polyline_length, polyline_lines, remove_collinear_points,
    rotate_point, smallest_enclosing_circle_welzl, union_ex, union_poly_tree, union_polygons, Bvh,
    ExPolygon, Line, OffsetJoin, Point, Polygon, Polyline, TriangleMesh, GEOM_EPSILON,
    SCALED_EPSILON, SCALING_FACTOR,
};
use glam::Vec3;

fn approx_f64(a: f64, b: f64, rel_or_abs: f64) {
    let diff = (a - b).abs();
    let tol = rel_or_abs.max(b.abs() * 1e-4);
    assert!(diff <= tol, "expected {a} ≈ {b} (diff={diff}, tol={tol})");
}

// ===========================================================================
// test_aabbindirect.cpp
// ===========================================================================

#[test]
fn aabb_tree_box_ray_caster_and_closest_point() {
    let mesh = TriangleMesh::cube(1.0);
    let tree = Bvh::build(&mesh);
    assert!(!tree.is_empty());

    let first = tree
        .intersect_ray_first_hit(&mesh, Vec3::new(0.5, 0.5, -5.0), Vec3::new(0.0, 0.0, 1.0))
        .expect("ray hits cube");
    assert!((first.t - 5.0).abs() < 1e-4, "t={}", first.t);

    let hits =
        tree.intersect_ray_all_hits(&mesh, Vec3::new(0.3, 0.5, -5.0), Vec3::new(0.0, 0.0, 1.0));
    assert_eq!(hits.len(), 2, "hits={hits:?}");
    assert!((hits.first().unwrap().t - 5.0).abs() < 1e-4);
    assert!((hits.last().unwrap().t - 6.0).abs() < 1e-4);

    let (_tri1, cp1, sq1) = tree
        .closest_point(&mesh, Vec3::new(0.3, 0.5, -5.0))
        .expect("closest point below");
    assert!((sq1 - 25.0).abs() < 1e-3, "sq1={sq1}");
    assert!((cp1.x - 0.3).abs() < 1e-4);
    assert!((cp1.y - 0.5).abs() < 1e-4);
    assert!(cp1.z.abs() < 1e-4);

    let (_tri2, cp2, sq2) = tree
        .closest_point(&mesh, Vec3::new(0.3, 0.5, 5.0))
        .expect("closest point above");
    assert!((sq2 - 16.0).abs() < 1e-3, "sq2={sq2}");
    assert!((cp2.x - 0.3).abs() < 1e-4);
    assert!((cp2.y - 0.5).abs() < 1e-4);
    assert!((cp2.z - 1.0).abs() < 1e-4);

    assert!(
        (tree
            .squared_distance(&mesh, Vec3::new(0.3, 0.5, 5.0))
            .unwrap()
            - 16.0)
            .abs()
            < 1e-3
    );
}

// ===========================================================================
// test_polygon.cpp
// ===========================================================================

#[test]
fn polygon_basic_properties_winding_centroid_contains_split_triangulate() {
    let ccw_square = vec![
        Point::new(100, 100),
        Point::new(200, 100),
        Point::new(200, 200),
        Point::new(100, 200),
    ];
    let mut cw_square = ccw_square.clone();
    cw_square.reverse();

    assert!(polygon_is_valid(&ccw_square));
    assert!(polygon_is_valid(&cw_square));
    approx_f64(polygon_area(&ccw_square), 100.0 * 100.0, 1e-6);
    approx_f64(polygon_area(&cw_square), -100.0 * 100.0, 1e-6);
    assert_eq!(polygon_centroid(&ccw_square), Point::new(150, 150));
    assert_eq!(polygon_centroid(&cw_square), Point::new(150, 150));
    assert!(polygon_contains(&ccw_square, Point::new(150, 150)));
    assert!(polygon_contains(&cw_square, Point::new(150, 150)));

    assert_eq!(
        polygon_lines(&ccw_square),
        vec![
            Line::new(Point::new(100, 100), Point::new(200, 100)),
            Line::new(Point::new(200, 100), Point::new(200, 200)),
            Line::new(Point::new(200, 200), Point::new(100, 200)),
            Line::new(Point::new(100, 200), Point::new(100, 100)),
        ]
    );
    assert_eq!(
        polygon_split_at_first_point(&ccw_square),
        vec![
            ccw_square[0],
            ccw_square[1],
            ccw_square[2],
            ccw_square[3],
            ccw_square[0]
        ]
    );
    assert_eq!(
        polygon_split_at_index(&ccw_square, 2),
        vec![
            ccw_square[2],
            ccw_square[3],
            ccw_square[0],
            ccw_square[1],
            ccw_square[2]
        ]
    );
    assert_eq!(
        polygon_split_at_vertex(&ccw_square, ccw_square[2]),
        vec![
            ccw_square[2],
            ccw_square[3],
            ccw_square[0],
            ccw_square[1],
            ccw_square[2]
        ]
    );

    assert!(polygon_is_ccw(&ccw_square));
    assert!(!polygon_is_ccw(&cw_square));
    polygon_make_ccw(&mut cw_square);
    assert!(polygon_is_ccw(&cw_square));
    polygon_make_ccw(&mut cw_square);
    assert!(polygon_is_ccw(&cw_square));

    // Triangulating hexagon
    let mut hexagon = vec![Point::new(100, 0)];
    for i in 1..6 {
        hexagon.push(rotate_point(
            hexagon[0],
            PI / 3.0 * i as f64,
            Point::new(0, 0),
        ));
    }
    let tris = polygon_triangulate_convex(&hexagon);
    assert_eq!(tris.len(), 4);
    assert!(tris.iter().all(|t| !polygon_is_cw(t)));

    // General triangle line intersection
    let tri = vec![
        Point::new(50_000_000, 100_000_000),
        Point::new(300_000_000, 102_000_000),
        Point::new(50_000_000, 104_000_000),
    ];
    let line = Line::new(
        Point::new(175_992_032, 102_000_000),
        Point::new(47_983_964, 102_000_000),
    );
    assert_eq!(
        polygon_line_intersection(&tri, line),
        Some(Point::new(50_000_000, 102_000_000))
    );
}

#[test]
fn polygon_trapezoid_centroid_is_inside() {
    let trapezoid = vec![
        Point::new(4_702_134, 1_124_765_853),
        Point::new(-4_702_134, 1_124_765_853),
        Point::new(-9_404_268, 1_049_531_706),
        Point::new(9_404_268, 1_049_531_706),
    ];
    let centroid = polygon_centroid(&trapezoid);
    assert!(
        polygon_contains(&trapezoid, centroid),
        "centroid={centroid:?}"
    );
}

#[test]
fn polygon_remove_collinear_points_matches_upstream() {
    let mut p = vec![
        Point::from_mm(0.0, 0.0),
        Point::from_mm(10.0, 0.0),
        Point::from_mm(20.0, 0.0),
        Point::from_mm(30.0, 10.0),
        Point::from_mm(40.0, 20.0),
        Point::from_mm(40.0, 30.0),
        Point::from_mm(30.0, 40.0),
        Point::from_mm(20.0, 40.0),
        Point::from_mm(10.0, 40.0),
        Point::from_mm(-10.0, 20.0),
        Point::from_mm(-20.0, 10.0),
        Point::from_mm(-20.0, 0.0),
        Point::from_mm(-10.0, 0.0),
        Point::from_mm(-5.0, 0.0),
    ];
    remove_collinear_points(&mut p);
    assert_eq!(p.first().copied(), Some(Point::from_mm(20.0, 0.0)));
    assert_eq!(p.last().copied(), Some(Point::from_mm(-20.0, 0.0)));
    assert_eq!(p.len(), 7);
}

// ===========================================================================
// test_geometry.cpp
// ===========================================================================

#[test]
fn geometry_line_parallel_and_perpendicular() {
    let mut l = Line::new(Point::new(100_000, 0), Point::new(0, 0));
    let l2 = Line::new(Point::new(200_000, 0), Point::new(0, 0));
    assert!(l.parallel_to(l));
    assert!(l.parallel_to(l2));

    let mut l3 = l2;
    l3.rotate(0.9 * GEOM_EPSILON, Point::new(0, 0));
    assert!(l.parallel_to(l3));

    let mut l4 = l2;
    l4.rotate(1.1 * GEOM_EPSILON, Point::new(0, 0));
    assert!(!l.parallel_to(l4));

    let mut l5 = Line::new(Point::new(20_000, 0), Point::new(0, 0));
    l5.rotate(1.1 * GEOM_EPSILON, Point::new(0, 0));
    assert!(l.parallel_to(l5));

    let offset = Point::new(342_876, 97_636_249);
    l.rotate(1.0, Point::new(0, 0));
    l.translate(offset);
    l3.rotate(1.0, Point::new(0, 0));
    l3.translate(offset);
    l4.rotate(1.0, Point::new(0, 0));
    l4.translate(offset);
    assert!(l.parallel_to(l3));
    assert!(!l.parallel_to(l4));

    // Perpendicular
    let mut p1 = Line::new(Point::new(100_000, 0), Point::new(0, 0));
    let p2 = Line::new(Point::new(0, 200_000), Point::new(0, 0));
    assert!(!p1.perpendicular_to(p1));
    assert!(p1.perpendicular_to(p2));

    let mut p3 = p2;
    p3.rotate(0.9 * GEOM_EPSILON, Point::new(0, 0));
    assert!(p1.perpendicular_to(p3));

    let mut p4 = p2;
    p4.rotate(1.1 * GEOM_EPSILON, Point::new(0, 0));
    assert!(!p1.perpendicular_to(p4));

    let mut p5 = Line::new(Point::new(0, 20_000), Point::new(0, 0));
    p5.rotate(1.1 * GEOM_EPSILON, Point::new(0, 0));
    assert!(p1.perpendicular_to(p5));

    p1.rotate(1.0, Point::new(0, 0));
    p1.translate(offset);
    p3.rotate(1.0, Point::new(0, 0));
    p3.translate(offset);
    p4.rotate(1.0, Point::new(0, 0));
    p4.translate(offset);
    assert!(p1.perpendicular_to(p3));
    assert!(!p1.perpendicular_to(p4));
}

#[test]
fn geometry_polygon_contains_gh1950_and_segment_intersections() {
    let polygon = vec![
        Point::new(207_802_834, -57_084_522),
        Point::new(196_528_149, -37_556_190),
        Point::new(173_626_821, -25_420_928),
        Point::new(171_285_751, -21_366_123),
        Point::new(118_673_592, -21_366_123),
        Point::new(116_332_562, -25_420_928),
        Point::new(93_431_208, -37_556_191),
        Point::new(82_156_517, -57_084_523),
        Point::new(129_714_478, -84_542_120),
        Point::new(160_244_873, -84_542_120),
    ];
    assert!(polygon_contains(
        &polygon,
        Point::new(95_706_562, -57_294_774)
    ));

    let line1 = Line::new(Point::new(5, 15), Point::new(30, 15));
    let line2 = Line::new(Point::new(10, 20), Point::new(10, 10));
    assert_eq!(line1.intersection(line2), Some(Point::new(10, 15)));

    let sline1 = Line::new(
        Point::new(
            (73.6310778185108 / 0.00001) as i64,
            (371.74239268924 / 0.00001) as i64,
        ),
        Point::new(
            (73.6310778185108 / 0.00001) as i64,
            (501.74239268924 / 0.00001) as i64,
        ),
    );
    let sline2 = Line::new(
        Point::new((75.0 / 0.00001) as i64, (437.9853 / 0.00001) as i64),
        Point::new((62.7484 / 0.00001) as i64, (440.4223 / 0.00001) as i64),
    );
    assert!(sline1.intersection(sline2).is_some());

    // Polyline lines and polygon split
    let pl = vec![Point::new(0, 0), Point::new(10, 0), Point::new(20, 0)];
    let lines = polyline_lines(&pl);
    assert_eq!(lines[0], Line::new(Point::new(0, 0), Point::new(10, 0)));
    assert_eq!(lines[1], Line::new(Point::new(10, 0), Point::new(20, 0)));

    let tri = vec![Point::new(0, 0), Point::new(10, 0), Point::new(5, 5)];
    let split = polygon_split_at_index(&tri, 1);
    assert_eq!(
        split,
        vec![
            Point::new(10, 0),
            Point::new(5, 5),
            Point::new(0, 0),
            Point::new(10, 0)
        ]
    );

    // Line distances
    let dist_line = Line::new(Point::new(0, 0), Point::new(20, 0));
    approx_f64(dist_line.distance_to(Point::new(0, 0)), 0.0, 1e-9);
    approx_f64(dist_line.distance_to(Point::new(20, 0)), 0.0, 1e-9);
    approx_f64(dist_line.distance_to(Point::new(10, 0)), 0.0, 1e-9);
    approx_f64(dist_line.distance_to(Point::new(10, 10)), 10.0, 1e-9);
    approx_f64(dist_line.distance_to(Point::new(50, 0)), 30.0, 1e-9);

    // Offset polyline generates rectangle with area 10 * 10 = 100
    let seg = vec![Point::new(10, 10), Point::new(20, 10)];
    let off = offset_polyline_scaled(&seg, 5.0);
    assert_eq!(off.len(), 1);
    approx_f64(polygon_area(&off[0]).abs(), 100.0, 1e-6);
}

#[test]
fn geometry_taubin_circle_fit_and_welzl_enclosing_circle() {
    let base = [
        (6.0, 0.0),
        (5.196_152_4, 3.0),
        (3.0, 5.196_152_4),
        (0.0, 6.0),
        (3.0, 5.196_152_4),
        (-5.196_152_4, 3.0),
        (-6.0, 0.0),
    ];

    for expected in [(-6.0, 0.0), (-3.0, 9.0)] {
        let sample: Vec<(f64, f64)> = base
            .iter()
            .map(|&(x, y)| (x + expected.0, y + expected.1))
            .collect();
        for slice in [&sample[..], &sample[..4], &sample[2..6]] {
            let c = circle_center_taubin_newton(slice);
            approx_f64(c.0, expected.0, 1e-3);
            approx_f64(c.1, expected.1, 1e-3);
        }
    }

    // Scaled integer points variant
    let expected_pt = Point::from_mm(-3.0, 9.0);
    let sample_pts: Vec<Point> = base
        .iter()
        .map(|&(x, y)| Point::from_mm(x, y) + expected_pt)
        .collect();
    for slice in [&sample_pts[..], &sample_pts[..4], &sample_pts[2..6]] {
        let c = circle_center_taubin_newton_points(slice);
        assert!(
            (c.x - expected_pt.x).abs() < 1000,
            "cx={} vs {}",
            c.x,
            expected_pt.x
        );
        assert!(
            (c.y - expected_pt.y).abs() < 1000,
            "cy={} vs {}",
            c.y,
            expected_pt.y
        );
    }

    // Welzl smallest enclosing circle
    let pts = vec![
        Point::new(89_243, 4_359),
        Point::new(763_465, 59_687),
        Point::new(3_245, 734_987),
        Point::new(2_459_867, 987_634),
        Point::new(759_866, 67_843_982),
        Point::new(9_754_687, 9_834_658),
        Point::new(87_235_089, 743_984_373),
        Point::new(65_874_456, 2_987_546),
        Point::new(98_234_524, 657_654_873),
        Point::new(786_243_598, 287_934_765),
        Point::new(824_356, 734_265),
        Point::new(82_576_449, 7_864_534),
        Point::new(7_826_345, 3_984_765),
    ];
    let c = smallest_enclosing_circle_welzl(&pts);
    assert!(pts
        .iter()
        .all(|p| c.contains((p.x as f64, p.y as f64), 0.0)));
    let mut c2 = c;
    c2.radius -= SCALED_EPSILON * 2.1;
    let num_on_boundary = pts
        .iter()
        .filter(|p| !c2.contains((p.x as f64, p.y as f64), SCALED_EPSILON))
        .count();
    assert_eq!(num_on_boundary, 3);
}

#[test]
fn geometry_path_chaining_convex_concave_hull_and_rotcalip() {
    // Path chaining (grid)
    let pts = vec![
        Point::new(26, 26),
        Point::new(52, 26),
        Point::new(0, 26),
        Point::new(26, 52),
        Point::new(26, 0),
        Point::new(0, 52),
        Point::new(52, 52),
        Point::new(52, 0),
    ];
    let indices = chain_points(&pts);
    for w in indices.windows(2) {
        let d = pts[w[0]] - pts[w[1]];
        let dist = (d.x as f64).hypot(d.y as f64);
        assert!((dist - 26.0).abs() <= GEOM_EPSILON, "dist={dist}");
    }

    // Gyroid infill endpoints chaining
    let gyroid: Vec<Polyline> = vec![
        vec![
            Point::new(28_122_608, 3_221_037),
            Point::new(27_919_139, 56_036_027),
        ],
        vec![
            Point::new(33_642_863, 3_400_772),
            Point::new(30_875_220, 56_450_360),
        ],
        vec![
            Point::new(34_579_315, 3_599_827),
            Point::new(35_049_758, 55_971_572),
        ],
        vec![
            Point::new(26_483_070, 3_374_004),
            Point::new(23_971_830, 55_763_598),
        ],
        vec![
            Point::new(38_931_405, 4_678_879),
            Point::new(38_740_053, 55_077_714),
        ],
        vec![
            Point::new(20_311_895, 5_015_778),
            Point::new(20_079_051, 54_551_952),
        ],
        vec![
            Point::new(16_463_068, 6_773_342),
            Point::new(18_823_514, 53_992_958),
        ],
        vec![
            Point::new(44_433_771, 7_424_951),
            Point::new(42_629_462, 53_346_059),
        ],
        vec![
            Point::new(15_697_614, 7_329_492),
            Point::new(15_350_896, 52_089_991),
        ],
        vec![
            Point::new(48_085_792, 10_147_132),
            Point::new(46_435_427, 50_792_118),
        ],
        vec![
            Point::new(48_828_819, 10_972_330),
            Point::new(49_126_582, 48_368_374),
        ],
        vec![
            Point::new(9_654_526, 12_656_711),
            Point::new(10_264_020, 47_691_584),
        ],
        vec![
            Point::new(5_726_905, 18_648_632),
            Point::new(8_070_762, 45_082_416),
        ],
        vec![
            Point::new(54_818_187, 39_579_970),
            Point::new(52_974_912, 43_271_272),
        ],
        vec![
            Point::new(4_464_342, 37_371_742),
            Point::new(5_027_890, 39_106_220),
        ],
        vec![
            Point::new(54_139_746, 18_417_661),
            Point::new(55_177_987, 38_472_580),
        ],
        vec![
            Point::new(56_527_590, 32_058_461),
            Point::new(56_316_456, 34_067_185),
        ],
        vec![
            Point::new(3_303_988, 29_215_290),
            Point::new(3_569_863, 32_985_633),
        ],
        vec![
            Point::new(56_255_666, 25_025_857),
            Point::new(56_478_310, 27_144_087),
        ],
        vec![
            Point::new(4_300_034, 22_805_361),
            Point::new(3_667_946, 25_752_601),
        ],
        vec![
            Point::new(8_266_122, 14_250_611),
            Point::new(6_244_813, 17_751_595),
        ],
        vec![
            Point::new(12_177_955, 9_886_741),
            Point::new(10_703_348, 11_491_900),
        ],
    ];
    let chained = chain_polylines(&gyroid, None);
    let conn_len: f64 = chained
        .windows(2)
        .map(|w| {
            let d = w[1][0] - *w[0].last().unwrap();
            (d.x as f64).hypot(d.y as f64)
        })
        .sum();
    assert!(conn_len < 85_206_000.0, "conn_len={conn_len}");

    // Loop pieces connected without a gap
    let a = Point::new(2_185_796, 19_058_485);
    let b = Point::new(3_957_902, 18_149_382);
    let c = Point::new(2_912_841, 18_790_564);
    let d = Point::new(2_831_848, 18_832_390);
    let e = Point::new(3_179_601, 18_627_769);
    let f = Point::new(3_137_952, 18_653_370);
    let loop_chained = chain_polylines(
        &[
            vec![a, b],
            vec![c, d],
            vec![e, f],
            vec![d, a],
            vec![f, c],
            vec![b, e],
        ],
        Some(a),
    );
    for i in 0..loop_chained.len() {
        let prev = if i == 0 {
            loop_chained.last().unwrap()
        } else {
            &loop_chained[i - 1]
        };
        assert_eq!(prev.last(), loop_chained[i].first());
    }

    // Convex / concave detection
    let cw_sq = vec![
        Point::new(0, 0),
        Point::new(0, 10),
        Point::new(10, 10),
        Point::new(10, 0),
    ];
    let ccw_sq = vec![
        Point::new(0, 0),
        Point::new(10, 0),
        Point::new(10, 10),
        Point::new(0, 10),
    ];
    let concave = vec![
        Point::new(0, 0),
        Point::new(10, 0),
        Point::new(10, 10),
        Point::new(0, 10),
        Point::new(0, 6),
        Point::new(4, 6),
        Point::new(4, 4),
        Point::new(0, 4),
    ];
    assert!(!polygon_is_convex(&cw_sq));
    assert!(polygon_is_convex(&ccw_sq));
    assert!(!polygon_is_convex(&concave));

    let mut sq100 = vec![
        Point::new(100, 100),
        Point::new(200, 100),
        Point::new(200, 200),
        Point::new(100, 200),
    ];
    assert_eq!(polygon_concave_points(&sq100, PI * 4.0 / 3.0).len(), 0);
    assert_eq!(polygon_convex_points(&sq100, PI * 2.0 / 3.0).len(), 4);
    polygon_make_cw(&mut sq100);
    assert_eq!(polygon_concave_points(&sq100, PI * 4.0 / 3.0).len(), 4);
    assert_eq!(polygon_convex_points(&sq100, PI * 2.0 / 3.0).len(), 0);

    // Polygon with exact 4/3 * PI concave angles
    let star_poly = vec![
        Point::new(60_246_458, 14_802_768),
        Point::new(64_477_191, 12_360_001),
        Point::new(63_727_343, 11_060_995),
        Point::new(64_086_449, 10_853_608),
        Point::new(66_393_722, 14_850_069),
        Point::new(66_034_704, 15_057_334),
        Point::new(65_284_646, 13_758_387),
        Point::new(61_053_864, 16_200_839),
        Point::new(69_200_258, 30_310_849),
        Point::new(62_172_547, 42_483_120),
        Point::new(61_137_680, 41_850_279),
        Point::new(67_799_985, 30_310_848),
        Point::new(51_399_866, 1_905_506),
        Point::new(38_092_663, 1_905_506),
        Point::new(38_092_663, 692_699),
        Point::new(52_100_125, 692_699),
    ];
    assert_eq!(polygon_concave_points(&star_poly, PI * 4.0 / 3.0).len(), 6);
    assert_eq!(polygon_convex_points(&star_poly, PI * 2.0 / 3.0).len(), 10);

    // Triangle simplification never drops below 3 points
    let tri_big = vec![
        Point::new(16_000_170, 26_257_364),
        Point::new(714_223, 461_012),
        Point::new(31_286_371, 461_008),
    ];
    assert_eq!(polygon_simplify(&tri_big, 250_000.0)[0].len(), 3);

    // Convex hull & directions_parallel
    let hull_pts = vec![
        Point::new(100, 100),
        Point::new(100, 200),
        Point::new(200, 200),
        Point::new(200, 100),
        Point::new(150, 150),
    ];
    assert_eq!(convex_hull(&hull_pts).len(), 4);

    assert!(directions_parallel(0.0, 0.0, 0.0));
    assert!(directions_parallel(0.0, PI, 0.0));
    assert!(directions_parallel(0.0, 0.0, PI / 180.0));
    assert!(directions_parallel(0.0, PI, PI / 180.0));
    assert!(!directions_parallel(PI / 2.0, PI, 0.0));
    assert!(!directions_parallel(PI / 2.0, PI, PI / 180.0));

    // Convex polygon intersection (5 cases)
    let sq_a = vec![
        Point::from_mm(0.0, 0.0),
        Point::from_mm(10.0, 0.0),
        Point::from_mm(10.0, 10.0),
        Point::from_mm(0.0, 10.0),
    ];
    let shift = |dx: f64, dy: f64| -> Polygon {
        sq_a.iter().map(|&p| p + Point::from_mm(dx, dy)).collect()
    };
    assert!(!convex_polygons_intersect(&sq_a, &shift(20.0, 0.0)));
    assert!(convex_polygons_intersect(&sq_a, &shift(5.0, 5.0)));
    assert!(!convex_polygons_intersect(&sq_a, &shift(10.0, 0.0)));
    assert!(!convex_polygons_intersect(&sq_a, &shift(10.0, 10.0)));
    assert!(convex_polygons_intersect(&sq_a, &sq_a));
}

// ===========================================================================
// test_clipper_offset.cpp
// ===========================================================================

#[test]
fn clipper_constant_offset_box_hole_and_right_triangle_miter_sweep() {
    let s = SCALING_FACTOR;
    let s2 = (s as f64) * (s as f64);

    // 20mm box
    let box20 = vec![
        Point::new(0, 0),
        Point::new(20 * s, 0),
        Point::new(20 * s, 20 * s),
        Point::new(0, 20 * s),
    ];
    for miter in [2.0, 1.5, 1.2] {
        let plus = offset_polygons_scaled(
            std::slice::from_ref(&box20),
            s as f64,
            OffsetJoin::Miter,
            miter,
        );
        assert_eq!(plus.len(), 1);
        approx_f64(polygon_area(&plus[0]), 22.0 * 22.0 * s2, 1e-3 * s2);

        let minus = offset_polygons_scaled(
            std::slice::from_ref(&box20),
            -(s as f64),
            OffsetJoin::Miter,
            miter,
        );
        assert_eq!(minus.len(), 1);
        approx_f64(polygon_area(&minus[0]), 18.0 * 18.0 * s2, 1e-3 * s2);
    }

    // 20mm box with 10mm hole
    let box_hole = ExPolygon::new(
        box20,
        vec![vec![
            Point::new(5 * s, 5 * s),
            Point::new(5 * s, 15 * s),
            Point::new(15 * s, 15 * s),
            Point::new(15 * s, 5 * s),
        ]],
    );
    for miter in [2.0, 1.5, 1.2] {
        let plus = offset_ex(&box_hole, s as f64, OffsetJoin::Miter, miter);
        assert_eq!(plus.len(), 1);
        approx_f64(plus[0].area(), (22.0 * 22.0 - 8.0 * 8.0) * s2, 1e-3 * s2);

        let minus = offset_ex(&box_hole, -(s as f64), OffsetJoin::Miter, miter);
        assert_eq!(minus.len(), 1);
        approx_f64(minus[0].area(), (18.0 * 18.0 - 12.0 * 12.0) * s2, 1e-3 * s2);
    }

    // 20mm right triangle with miter 2.0
    let tri20 = vec![
        Point::new(0, 0),
        Point::new(20 * s, 0),
        Point::new(0, 20 * s),
    ];
    let offset = 1.0;
    let angle_bisector = PI / 8.0;
    let area_tapered = (offset * (1.0 / angle_bisector.sin() - 1.0)).powi(2) * angle_bisector.tan();
    let l_side = 20.0 + offset * (1.0 + 1.0 / angle_bisector.tan());
    let area_expected = (0.5 * l_side * l_side - 2.0 * area_tapered) * s2;
    let out = offset_polygons_scaled(&[tri20], offset * s as f64, OffsetJoin::Miter, 2.0);
    assert_eq!(out.len(), 1);
    approx_f64(polygon_area(&out[0]), area_expected, 1e-2 * s2);
}

// ===========================================================================
// test_clipper_utils.cpp
// ===========================================================================

#[test]
fn clipper_utils_offset2_diff_intersection_polyline_bugs_and_polytree() {
    let square = vec![
        Point::new(200, 100),
        Point::new(200, 200),
        Point::new(100, 200),
        Point::new(100, 100),
    ];
    let hole = vec![
        Point::new(160, 140),
        Point::new(140, 140),
        Point::new(140, 160),
        Point::new(160, 160),
    ];
    let sq_hole = ExPolygon::new(square.clone(), vec![hole.clone()]);

    let off = offset_ex(&sq_hole, 5.0, OffsetJoin::Miter, 2.0);
    assert_eq!(off.len(), 1);
    approx_f64(off[0].area(), 110.0 * 110.0 - 10.0 * 10.0, 1e-3);

    let off2 = offset2_ex(
        std::slice::from_ref(&sq_hole),
        5.0,
        -2.0,
        OffsetJoin::Miter,
        2.0,
    );
    assert_eq!(off2.len(), 1);
    approx_f64(off2[0].area(), 106.0 * 106.0 - 14.0 * 14.0, 1e-3);

    // offset2_ex(-1, +1) preserves area on large square with hole
    let big_sq_hole = ExPolygon::new(
        vec![
            Point::new(20_000_000, 20_000_000),
            Point::new(0, 20_000_000),
            Point::new(0, 0),
            Point::new(20_000_000, 0),
        ],
        vec![vec![
            Point::new(5_000_000, 15_000_000),
            Point::new(15_000_000, 15_000_000),
            Point::new(15_000_000, 5_000_000),
            Point::new(5_000_000, 5_000_000),
        ]],
    );
    let roundtrip = offset2_ex(
        std::slice::from_ref(&big_sq_hole),
        -1.0,
        1.0,
        OffsetJoin::Miter,
        2.0,
    );
    assert_eq!(roundtrip.len(), 1);
    approx_f64(roundtrip[0].area(), big_sq_hole.area(), 1e-2);

    // diff_ex creates hole
    let diff = diff_ex(std::slice::from_ref(&square), std::slice::from_ref(&hole));
    assert_eq!(diff.len(), 1);
    approx_f64(diff[0].area(), sq_hole.area(), 1e-3);

    // Polyline intersection & diff
    let pl = vec![Point::new(50, 150), Point::new(300, 150)];
    let ipl = intersection_pl(std::slice::from_ref(&pl), &[square.clone(), hole.clone()]);
    assert_eq!(ipl.len(), 2);
    approx_f64(polyline_length(&ipl[0]), 40.0, 1e-6);
    approx_f64(polyline_length(&ipl[1]), 40.0, 1e-6);

    let dpl = diff_pl(&[pl], &[square, hole]);
    assert_eq!(dpl.len(), 3);
    let mut dlens: Vec<i64> = dpl
        .iter()
        .map(|p| polyline_length(p).round() as i64)
        .collect();
    dlens.sort_unstable();
    assert_eq!(dlens, vec![20, 50, 100]);

    // Clipper bug #96 / Slic3r #2028
    let bug96_subj = vec![
        Point::new(44_735_000, 31_936_670),
        Point::new(55_270_000, 31_936_670),
        Point::new(55_270_000, 25_270_000),
        Point::new(74_730_000, 25_270_000),
        Point::new(74_730_000, 44_730_000),
        Point::new(68_063_296, 44_730_000),
        Point::new(68_063_296, 55_270_000),
        Point::new(74_730_000, 55_270_000),
        Point::new(74_730_000, 74_730_000),
        Point::new(55_270_000, 74_730_000),
        Point::new(55_270_000, 68_063_296),
        Point::new(44_730_000, 68_063_296),
        Point::new(44_730_000, 74_730_000),
        Point::new(25_270_000, 74_730_000),
        Point::new(25_270_000, 55_270_000),
        Point::new(31_936_670, 55_270_000),
        Point::new(31_936_670, 44_730_000),
        Point::new(25_270_000, 44_730_000),
        Point::new(25_270_000, 25_270_000),
        Point::new(44_730_000, 25_270_000),
        Point::new(44_730_000, 31_936_670),
    ];
    let bug96_clip = vec![
        Point::new(75_200_000, 45_200_000),
        Point::new(54_800_000, 45_200_000),
        Point::new(54_800_000, 24_800_000),
        Point::new(75_200_000, 24_800_000),
    ];
    assert_eq!(intersection_pl(&[bug96_subj], &[bug96_clip]).len(), 1);

    // Clipper bug #122
    let bug122_subj = vec![
        Point::new(1975, 1975),
        Point::new(25, 1975),
        Point::new(25, 25),
        Point::new(1975, 25),
        Point::new(1975, 1975),
    ];
    let bug122_clip = vec![
        vec![
            Point::new(2025, 2025),
            Point::new(-25, 2025),
            Point::new(-25, -25),
            Point::new(2025, -25),
        ],
        vec![
            Point::new(525, 525),
            Point::new(525, 1475),
            Point::new(1475, 1475),
            Point::new(1475, 525),
        ],
    ];
    let r122 = intersection_pl(&[bug122_subj], &bug122_clip);
    assert_eq!(r122.len(), 1);
    assert_eq!(r122[0].len(), 5);

    // Clipper bug #126
    let bug126_subj = vec![
        Point::new(200_000, 19_799_999),
        Point::new(200_000, 200_000),
        Point::new(24_304_692, 200_000),
        Point::new(15_102_879, 17_506_106),
        Point::new(13_883_200, 19_799_999),
        Point::new(200_000, 19_799_999),
    ];
    let bug126_clip = vec![
        Point::new(15_257_205, 18_493_894),
        Point::new(14_350_057, 20_200_000),
        Point::new(-200_000, 20_200_000),
        Point::new(-200_000, -200_000),
        Point::new(25_196_917, -200_000),
    ];
    let r126 = intersection_pl(std::slice::from_ref(&bug126_subj), &[bug126_clip]);
    assert_eq!(r126.len(), 1);
    approx_f64(
        polyline_length(&r126[0]),
        polyline_length(&bug126_subj),
        1.0,
    );

    // intersection_ex preserves holes
    let sq_a = vec![
        Point::new(10, 10),
        Point::new(20, 10),
        Point::new(20, 20),
        Point::new(10, 20),
    ];
    let sq_b = vec![
        Point::new(5, 12),
        Point::new(25, 12),
        Point::new(25, 18),
        Point::new(5, 18),
    ];
    let hole_a = vec![
        Point::new(14, 14),
        Point::new(14, 16),
        Point::new(16, 16),
        Point::new(16, 14),
    ];
    let inter = intersection_ex(&[sq_a, hole_a], &[sq_b]);
    assert_eq!(inter.len(), 1);
    approx_f64(inter[0].area(), 10.0 * 6.0 - 2.0 * 2.0, 1e-6);

    // union_ex and diff_ex on nested squares
    let s40 = vec![
        Point::new(0, 0),
        Point::new(40, 0),
        Point::new(40, 40),
        Point::new(0, 40),
    ];
    let s20 = vec![
        Point::new(10, 10),
        Point::new(30, 10),
        Point::new(30, 30),
        Point::new(10, 30),
    ];
    let h10 = vec![
        Point::new(15, 15),
        Point::new(15, 25),
        Point::new(25, 25),
        Point::new(25, 15),
    ];
    let u = union_ex(&[s40.clone(), s20.clone(), h10.clone()]);
    assert_eq!(u.len(), 1);
    assert!(u[0].holes.is_empty());
    approx_f64(u[0].area(), 1600.0, 1e-6);

    let d = diff_ex(&[s40, s20], &[h10]);
    assert_eq!(d.len(), 1);
    approx_f64(d[0].area(), 1600.0 - 100.0, 1e-6);

    // No-op diff_pl
    let sq_pl = polygon_split_at_first_point(&[
        Point::new(10, 10),
        Point::new(20, 10),
        Point::new(20, 20),
        Point::new(10, 20),
    ]);
    let noop = diff_pl(std::slice::from_ref(&sq_pl), &[]);
    assert_eq!(noop.len(), 1);
    assert_eq!(noop[0].len(), sq_pl.len());

    // PolyTree traversal with & without spatial ordering
    let u_unit = SCALING_FACTOR;
    let rect = |x: i64, y: i64, w: i64, h: i64, rev: bool| -> Polygon {
        let mut p = vec![
            Point::new(x * u_unit, y * u_unit),
            Point::new((x + w) * u_unit, y * u_unit),
            Point::new((x + w) * u_unit, (y + h) * u_unit),
            Point::new(x * u_unit, (y + h) * u_unit),
        ];
        if rev {
            p.reverse();
        }
        p
    };
    let box_frame = rect(0, 0, 20, 10, false);
    let hole_left = rect(1, 1, 8, 8, true);
    let hole_right = rect(11, 1, 8, 8, true);
    let inner_left = rect(3, 3, 4, 4, false);
    let inner_right = rect(13, 3, 4, 4, false);

    let inputs = vec![box_frame, hole_left, hole_right, inner_left, inner_right];
    let area_sum: f64 = inputs.iter().map(|p| polygon_area(p)).sum();
    assert!(area_sum > 0.0);

    let reference = union_polygons(&inputs);
    let tree = union_poly_tree(&reference);

    for spatial in [false, true] {
        let polys = tree.to_polygons(spatial);
        let p_area: f64 = polys.iter().map(|p| polygon_area(p)).sum();
        approx_f64(p_area, area_sum, 1e-2);
        assert_eq!(polys.len(), reference.len());

        let exs = tree.to_expolygons(spatial);
        let ex_area: f64 = exs.iter().map(ExPolygon::area).sum();
        approx_f64(ex_area, area_sum, 1e-2);
        let total_polys: usize = exs.iter().map(|ep| 1 + ep.holes.len()).sum();
        assert_eq!(total_polys, reference.len());
    }
}
