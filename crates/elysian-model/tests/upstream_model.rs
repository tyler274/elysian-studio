//! Conformance suite ported from upstream BambuStudio:
//! - `tests/libslic3r/test_indexed_triangle_set.cpp` (`its_split` 5 cases)
//! - `tests/fff_print/test_trianglemesh.cpp` (stats, transforms, primitives, split, merge, cut)
//! - `tests/fff_print/test_model.cpp` (model construction, arrange, bed alignment)
//! - `tests/libnest2d/libnest2d_tests_main.cpp` (convex hull, `MinAreaBB`, arrange packing).

use std::f32::consts::FRAC_PI_4;
use std::f64::consts::PI;

use elysian_config::BedShape;
use elysian_geom::{
    convex_hull, min_area_bounding_box, polygon_area, polygon_is_ccw, rotate_point, Point,
    TriangleMesh, SCALING_FACTOR,
};
use elysian_model::{
    cut_mesh_at_z, drop_instance_to_bed, is_mesh_manifold, merge_mesh_vertices, mesh_signed_volume,
    primitive_mesh, split_mesh_connected_components, Instance, Model, ModelObject, PrimitiveKind,
};
use glam::{Mat4, Vec3};

fn approx_f64(a: f64, b: f64, tol: f64) {
    assert!(
        (a - b).abs() <= tol,
        "expected {a} ≈ {b} (diff={}, tol={tol})",
        (a - b).abs()
    );
}

fn approx_vec3(a: Vec3, b: Vec3, tol: f32) {
    assert!(
        (a - b).abs().max_element() <= tol,
        "expected {a:?} ≈ {b:?} (tol={tol})"
    );
}

/// Outward-CCW cube `[0..sx] x [0..sy] x [0..sz]` matching Slic3r `its_make_cube`.
fn make_ccw_cube(sx: f32, sy: f32, sz: f32) -> TriangleMesh {
    let vertices = vec![
        Vec3::new(sx, sy, 0.0),
        Vec3::new(sx, 0.0, 0.0),
        Vec3::new(0.0, 0.0, 0.0),
        Vec3::new(0.0, sy, 0.0),
        Vec3::new(sx, sy, sz),
        Vec3::new(0.0, sy, sz),
        Vec3::new(0.0, 0.0, sz),
        Vec3::new(sx, 0.0, sz),
    ];
    let indices = vec![
        [0, 1, 2],
        [0, 2, 3],
        [4, 5, 6],
        [4, 6, 7],
        [0, 4, 7],
        [0, 7, 1],
        [1, 7, 6],
        [1, 6, 2],
        [2, 6, 5],
        [2, 5, 3],
        [4, 0, 3],
        [4, 3, 5],
    ];
    TriangleMesh { vertices, indices }
}

// ===========================================================================
// test_indexed_triangle_set.cpp (`its_split` 5 cases)
// ===========================================================================

#[test]
fn its_split_empty_mesh() {
    let empty = TriangleMesh::default();
    let res = split_mesh_connected_components(&empty);
    assert!(res.is_empty());
}

#[test]
fn its_split_single_part_cube() {
    let cube = make_ccw_cube(10.0, 10.0, 10.0);
    let res = split_mesh_connected_components(&cube);
    assert_eq!(res.len(), 1);
    assert_eq!(res[0].indices.len(), cube.indices.len());
    assert_eq!(res[0].vertices.len(), cube.vertices.len());
}

#[test]
fn its_split_two_non_watertight_meshes() {
    let mut cube1 = make_ccw_cube(10.0, 10.0, 10.0);
    cube1.indices.pop();
    let mut cube2 = cube1.clone();
    cube1.translate(Vec3::new(-5.0, 0.0, 0.0));
    cube2.translate(Vec3::new(5.0, 0.0, 0.0));
    let expected_tris = cube2.indices.len();
    let expected_verts = cube2.vertices.len();

    cube1.append(&cube2);
    let res = split_mesh_connected_components(&cube1);
    assert_eq!(res.len(), 2);
    assert_eq!(res[0].indices.len(), expected_tris);
    assert_eq!(res[1].indices.len(), expected_tris);
    assert_eq!(res[0].vertices.len(), expected_verts);
    assert_eq!(res[1].vertices.len(), expected_verts);
}

#[test]
fn its_split_non_manifold_vertex_pinch() {
    let mut cube = make_ccw_cube(10.0, 10.0, 10.0);
    let mut cube_hi = cube.clone();
    cube_hi.translate(Vec3::new(10.0, 10.0, 10.0));
    let expected_tris = cube_hi.indices.len();
    let expected_verts = cube_hi.vertices.len();

    cube.append(&cube_hi);
    // Merge the shared corner vertex (10, 10, 10) into a single non-manifold vertex.
    merge_mesh_vertices(&mut cube);
    assert_eq!(cube.vertices.len(), expected_verts * 2 - 1);

    let res = split_mesh_connected_components(&cube);
    assert_eq!(res.len(), 2);
    assert_eq!(res[0].indices.len(), expected_tris);
    assert_eq!(res[1].indices.len(), expected_tris);
    assert_eq!(res[0].vertices.len(), expected_verts);
    assert_eq!(res[1].vertices.len(), expected_verts);
}

#[test]
fn its_split_two_watertight_spheres() {
    let mut s1 = primitive_mesh(PrimitiveKind::Sphere, 20.0);
    let mut s2 = s1.clone();
    s1.translate(Vec3::new(-5.0, 0.0, 0.0));
    s2.translate(Vec3::new(5.0, 0.0, 0.0));
    let expected_tris = s2.indices.len();
    let expected_verts = s2.vertices.len();

    s1.append(&s2);
    let res = split_mesh_connected_components(&s1);
    assert_eq!(res.len(), 2);
    assert_eq!(res[0].indices.len(), expected_tris);
    assert_eq!(res[1].indices.len(), expected_tris);
    assert_eq!(res[0].vertices.len(), expected_verts);
    assert_eq!(res[1].vertices.len(), expected_verts);
}

// ===========================================================================
// test_trianglemesh.cpp
// ===========================================================================

#[test]
fn trianglemesh_basic_stats_transforms_primitives_split_merge_and_cut() {
    let cube = make_ccw_cube(20.0, 20.0, 20.0);
    approx_f64(mesh_signed_volume(&cube), 20.0 * 20.0 * 20.0, 1e-2);
    assert_eq!(cube.indices.len(), 12);
    assert_eq!(cube.vertices.len(), 8);
    assert!(is_mesh_manifold(&cube));

    let aabb = cube.aabb().unwrap();
    approx_vec3((aabb.min + aabb.max) * 0.5, Vec3::splat(10.0), 1e-4);
    approx_vec3(aabb.size(), Vec3::splat(20.0), 1e-4);

    // Uniform scale 200% -> 40^3
    let mut scaled2 = cube.clone();
    scaled2.transform(Mat4::from_scale(Vec3::splat(2.0)));
    approx_f64(mesh_signed_volume(&scaled2), 40.0 * 40.0 * 40.0, 1e-1);

    // X scale 200% -> 2 * 20^3
    let mut scaled_x = cube.clone();
    scaled_x.transform(Mat4::from_scale(Vec3::new(2.0, 1.0, 1.0)));
    approx_f64(mesh_signed_volume(&scaled_x), 2.0 * 8000.0, 1e-1);
    approx_f64(f64::from(scaled_x.vertices[0].x), 40.0, 1e-4);

    // X scale 25% -> 0.25 * 20^3
    let mut scaled_x25 = cube.clone();
    scaled_x25.transform(Mat4::from_scale(Vec3::new(0.25, 1.0, 1.0)));
    approx_f64(mesh_signed_volume(&scaled_x25), 0.25 * 8000.0, 1e-1);
    approx_f64(f64::from(scaled_x25.vertices[0].x), 5.0, 1e-4);

    // Rotate Z 45 deg -> X extent = sqrt(2) * 20
    let mut rot45 = cube.clone();
    rot45.transform(Mat4::from_rotation_z(FRAC_PI_4));
    approx_f64(
        f64::from(rot45.aabb().unwrap().size().x),
        2.0_f64.sqrt() * 20.0,
        1e-2,
    );

    // Translate (5, 10, 0) & align to origin
    let mut moved = cube.clone();
    moved.translate(Vec3::new(5.0, 10.0, 0.0));
    approx_vec3(moved.vertices[0], Vec3::new(25.0, 30.0, 0.0), 1e-4);
    let min_corner = moved.aabb().unwrap().min;
    moved.translate(-min_corner);
    approx_vec3(moved.vertices[2], Vec3::ZERO, 1e-4);
    approx_vec3(moved.aabb().unwrap().size(), Vec3::splat(20.0), 1e-4);

    // Primitives: cube, cylinder, sphere
    let p_cube = primitive_mesh(PrimitiveKind::Cube, 20.0);
    assert_eq!(p_cube.indices.len(), 12);
    approx_f64(mesh_signed_volume(&p_cube), 8000.0, 1e-1);
    assert!(is_mesh_manifold(&p_cube));

    let p_cyl = primitive_mesh(PrimitiveKind::Cylinder, 20.0);
    let cyl_vol = PI * 10.0 * 10.0 * 20.0;
    assert!(
        (mesh_signed_volume(&p_cyl) - cyl_vol).abs() / cyl_vol < 0.02,
        "cyl_vol={}",
        mesh_signed_volume(&p_cyl)
    );
    assert!(is_mesh_manifold(&p_cyl));

    let p_sph = primitive_mesh(PrimitiveKind::Sphere, 20.0);
    let sph_vol = (4.0 / 3.0) * PI * 10.0_f64.powi(3);
    assert!(
        (mesh_signed_volume(&p_sph) - sph_vol).abs() / sph_vol < 0.03,
        "sph_vol={}",
        mesh_signed_volume(&p_sph)
    );
    assert!(is_mesh_manifold(&p_sph));

    // Merge & split twin cubes
    let mut merged = cube.clone();
    merged.append(&cube);
    assert_eq!(merged.indices.len(), 24);
    let split = split_mesh_connected_components(&merged);
    assert_eq!(split.len(), 2);
    assert_eq!(split[0].aabb().unwrap(), cube.aabb().unwrap());
    assert_eq!(split[1].aabb().unwrap(), cube.aabb().unwrap());

    // Planar cut at bottom (z = 0) and center (z = 10)
    let cut_bottom = cut_mesh_at_z(&cube, 0.0);
    assert!(cut_bottom.lower.is_none());
    let upper0 = cut_bottom.upper.expect("upper at z=0");
    assert_eq!(upper0.indices.len(), 12);

    let cut_mid = cut_mesh_at_z(&cube, 10.0);
    let upper = cut_mid.upper.expect("upper half");
    let lower = cut_mid.lower.expect("lower half");
    assert!(is_mesh_manifold(&upper));
    assert!(is_mesh_manifold(&lower));
    approx_f64(mesh_signed_volume(&upper), 4000.0, 1.0);
    approx_f64(mesh_signed_volume(&lower), 4000.0, 1.0);
    approx_f64(f64::from(upper.aabb().unwrap().min.z), 10.0, 1e-3);
    approx_f64(f64::from(lower.aabb().unwrap().max.z), 10.0, 1e-3);
}

// ===========================================================================
// test_model.cpp
// ===========================================================================

#[test]
fn model_construction_arrange_and_ensure_on_bed() {
    let sample_mesh = make_ccw_cube(20.0, 20.0, 20.0);
    let mut model = Model::from_mesh("cube", sample_mesh.clone());
    assert_eq!(model.objects.len(), 1);
    assert_eq!(model.objects[0].volumes.len(), 1);
    assert!(model.objects[0].volumes[0].volume_type.is_model_part());

    for (a, b) in model.objects[0].volumes[0]
        .mesh
        .vertices
        .iter()
        .zip(sample_mesh.vertices.iter())
    {
        approx_vec3(*a, *b, 1e-5);
    }

    // Lift off bed, then arrange & ensure_on_bed
    model.objects[0].instances[0].offset = Vec3::new(0.0, 0.0, 15.0);
    let bed = BedShape::square(200.0);
    model.arrange_on_plate(0, &bed, 6.0);
    let mesh_ref = model.objects[0].printable_mesh();
    drop_instance_to_bed(&mesh_ref, &mut model.objects[0].instances[0]);

    let world = model.merged_mesh().unwrap();
    let aabb = world.aabb().unwrap();
    approx_f64(f64::from(aabb.min.z), 0.0, 1e-3);
    approx_vec3(aabb.size(), Vec3::splat(20.0), 1e-3);
    // Centered on 200x200 bed
    let center = (aabb.min + aabb.max) * 0.5;
    approx_f64(f64::from(center.x), 100.0, 1.0);
    approx_f64(f64::from(center.y), 100.0, 1.0);
}

// ===========================================================================
// libnest2d: convex hull, MinAreaBB (rotating calipers), and arrange tests
// ===========================================================================

/// Brute-force reference minimum-area bounding box over dense angles `[0, PI/2)`.
fn brute_force_min_area_bb(pts: &[Point], steps: usize) -> f64 {
    let mut best = f64::INFINITY;
    for k in 0..steps {
        let ang = (PI * 0.5) * (k as f64) / (steps as f64);
        let (s, c) = ang.sin_cos();
        let (mut min_u, mut max_u) = (f64::INFINITY, f64::NEG_INFINITY);
        let (mut min_v, mut max_v) = (f64::INFINITY, f64::NEG_INFINITY);
        for &p in pts {
            let x = p.x as f64;
            let y = p.y as f64;
            let u = x * c + y * s;
            let v = -x * s + y * c;
            min_u = min_u.min(u);
            max_u = max_u.max(u);
            min_v = min_v.min(v);
            max_v = max_v.max(v);
        }
        best = best.min((max_u - min_u) * (max_v - min_v));
    }
    best
}

#[test]
fn libnest2d_convex_hull_and_min_area_bb_rotating_calipers() {
    let s = SCALING_FACTOR;
    let s2 = (s as f64) * (s as f64);

    // 1. Axis-aligned rectangle 20x10mm -> MinAreaBB area = 200 mm²
    let rect: Vec<Point> = vec![
        Point::new(0, 0),
        Point::new(20 * s, 0),
        Point::new(20 * s, 10 * s),
        Point::new(0, 10 * s),
    ];
    let bb = min_area_bounding_box(&rect);
    approx_f64(bb.area, 200.0 * s2, 1e-2 * s2);

    // 2. Rotated rectangle (by 33 degrees) -> MinAreaBB recovers exact 200 mm² area
    let rotated_rect: Vec<Point> = rect
        .iter()
        .map(|&p| rotate_point(p, 33.0_f64.to_radians(), Point::new(0, 0)))
        .collect();
    let rbb = min_area_bounding_box(&rotated_rect);
    approx_f64(rbb.area, 200.0 * s2, 1e-2 * s2);

    // 3. Concave L-shape -> convex hull has 5 vertices, CCW, MinAreaBB <= brute-force ref
    let l_shape = vec![
        Point::from_mm(0.0, 0.0),
        Point::from_mm(30.0, 0.0),
        Point::from_mm(30.0, 10.0),
        Point::from_mm(10.0, 10.0),
        Point::from_mm(10.0, 25.0),
        Point::from_mm(0.0, 25.0),
    ];
    let hull = convex_hull(&l_shape);
    assert_eq!(hull.len(), 5);
    assert!(polygon_is_ccw(&hull));
    assert!(polygon_area(&hull) > polygon_area(&l_shape));

    let l_bb = min_area_bounding_box(&l_shape);
    let l_ref = brute_force_min_area_bb(&hull, 3600);
    assert!(
        l_bb.area <= l_ref + 1e-2 * s2,
        "MinAreaBB={} should be <= brute_force={}",
        l_bb.area / s2,
        l_ref / s2
    );
    assert!(
        (l_bb.area - l_ref).abs() <= 1.0 * s2,
        "MinAreaBB={} vs ref={}",
        l_bb.area / s2,
        l_ref / s2
    );

    // 4. Irregular multi-vertex printer-part-like polygon
    let part = vec![
        Point::from_mm(0.0, 4.0),
        Point::from_mm(12.0, 0.0),
        Point::from_mm(28.0, 2.0),
        Point::from_mm(35.0, 14.0),
        Point::from_mm(22.0, 26.0),
        Point::from_mm(14.0, 19.0),
        Point::from_mm(6.0, 22.0),
        Point::from_mm(-3.0, 11.0),
    ];
    let p_bb = min_area_bounding_box(&part);
    let p_ref = brute_force_min_area_bb(&part, 3600);
    assert!(p_bb.area <= p_ref + 1e-2 * s2);
    assert!((p_bb.area - p_ref).abs() <= 1.0 * s2);
}

#[test]
fn libnest2d_arrange_nine_boxes_non_overlapping_and_centered() {
    let mut model = Model {
        objects: (0..9)
            .map(|i| ModelObject::new(format!("box_{i}"), make_ccw_cube(10.0, 10.0, 10.0)))
            .collect(),
        plates: vec![elysian_model::PartPlate {
            name: "Plate 1".into(),
            object_indices: (0..9).collect(),
            locked: false,
        }],
        settings: None,
    };
    let bed = BedShape::square(256.0);
    model.arrange_on_plate(0, &bed, 2.0);

    let aabbs: Vec<_> = model
        .objects
        .iter()
        .map(|o| {
            o.instances[0]
                .apply_to_mesh(&o.printable_mesh())
                .aabb()
                .unwrap()
        })
        .collect();

    // All 9 boxes stay on the bed (z=0, within [0..256]^2) and pairwise non-overlapping
    for (i, a) in aabbs.iter().enumerate() {
        approx_f64(f64::from(a.min.z), 0.0, 1e-3);
        assert!(a.min.x >= -1e-3 && a.max.x <= 256.001, "box {i} X: {a:?}");
        assert!(a.min.y >= -1e-3 && a.max.y <= 256.001, "box {i} Y: {a:?}");
        for (j, b) in aabbs.iter().enumerate().skip(i + 1) {
            let ox = a.min.x < b.max.x - 1e-3 && b.min.x < a.max.x - 1e-3;
            let oy = a.min.y < b.max.y - 1e-3 && b.min.y < a.max.y - 1e-3;
            assert!(!(ox && oy), "boxes {i} and {j} overlap: {a:?} vs {b:?}");
        }
    }

    // Group bounding box is centered on the 256x256 bed
    let pile = aabbs.into_iter().reduce(|a, b| a.union(b)).unwrap();
    let cx = (pile.min.x + pile.max.x) * 0.5;
    let cy = (pile.min.y + pile.max.y) * 0.5;
    approx_f64(f64::from(cx), 128.0, 1.0);
    approx_f64(f64::from(cy), 128.0, 1.0);

    // Instance default sanity
    assert!(Instance::default().is_identity());
}
