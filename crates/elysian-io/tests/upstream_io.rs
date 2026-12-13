//! Conformance suite ported from upstream BambuStudio `tests/libslic3r/`:
//! - `test_stl.cpp` (UTF-8/Czech binary path, ASCII LF, ASCII CRLF, nonstandard ASCII with `inf` normals & trailing tokens)
//! - `test_3mf.cpp` (UTF-8/umlaut path, full 4-component offset+rot+scale+mirror export+import roundtrip,
//!   2D convex hull of sinking rotated+scaled object).

use std::path::PathBuf;

use elysian_geom::{Point, TriangleMesh};
use elysian_io::{
    load_3mf, load_stl, load_stl_bytes, write_model_3mf, write_model_3mf_bytes, write_stl,
};
use elysian_model::{Instance, Model};
use glam::{EulerRot, Mat4, Vec3};

fn upstream_test_data_dir() -> Option<PathBuf> {
    if let Ok(dir) = std::env::var("BAMBU_STUDIO_DIR") {
        let p = PathBuf::from(dir).join("tests/data");
        if p.is_dir() {
            return Some(p);
        }
    }
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    for rel in [
        "../../../BambuStudio/tests/data",
        "../../BambuStudio/tests/data",
    ] {
        let p = manifest.join(rel);
        if p.is_dir() {
            return Some(p);
        }
    }
    None
}

fn temp_test_dir(tag: &str) -> PathBuf {
    let dir =
        std::env::temp_dir().join(format!("elysian_upstream_io_{tag}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn assert_vec3_approx(a: Vec3, b: Vec3, eps: f32) {
    assert!(
        (a - b).abs().max_element() <= eps,
        "expected {a:?} ≈ {b:?} (eps={eps})"
    );
}

const ASCII_CUBE_LF: &str = "\
solid cube
  facet normal 0 0 -1
    outer loop
      vertex 20 20 0
      vertex 20 0 0
      vertex 0 0 0
    endloop
  endfacet
  facet normal 0 0 -1
    outer loop
      vertex 20 20 0
      vertex 0 0 0
      vertex 0 20 0
    endloop
  endfacet
  facet normal 0 0 1
    outer loop
      vertex 20 20 20
      vertex 0 20 20
      vertex 0 0 20
    endloop
  endfacet
  facet normal 0 0 1
    outer loop
      vertex 20 20 20
      vertex 0 0 20
      vertex 20 0 20
    endloop
  endfacet
  facet normal 1 0 0
    outer loop
      vertex 20 20 0
      vertex 20 20 20
      vertex 20 0 20
    endloop
  endfacet
  facet normal 1 0 0
    outer loop
      vertex 20 20 0
      vertex 20 0 20
      vertex 20 0 0
    endloop
  endfacet
  facet normal 0 -1 0
    outer loop
      vertex 20 0 0
      vertex 20 0 20
      vertex 0 0 20
    endloop
  endfacet
  facet normal 0 -1 0
    outer loop
      vertex 20 0 0
      vertex 0 0 20
      vertex 0 0 0
    endloop
  endfacet
  facet normal +inf -inf weirdvalue
    outer loop
      vertex 0 0 0
      vertex 0 0 20
      vertex 0 20 20
    endloop
  endfacet
  facet normal -1 0 0
    outer loop
      vertex 0 0 0
      vertex 0 20 20
      vertex 0 20 0
    endloop
  endfacet blah
  facet normal 0 1 0
    outer loop
      vertex 20 20 20
      vertex 20 20 0
      vertex 0 20 0
    endloop foo
  endfacet bar 
  facet normal 0 1 0
    outer loop
      vertex 20 20 20
      vertex 0 20 0
      vertex 0 20 20
    endloop foo 
  endfacet bar
endsolid some blah blah
";

// ===========================================================================
// test_stl.cpp
// ===========================================================================

#[test]
fn stl_utf8_czech_binary_ascii_lf_crlf_and_nonstandard_inf_normals() {
    // 1. Always-on self-contained tests (UTF-8 path, LF, CRLF, nonstandard `inf` + trailing tokens)
    let tmp = temp_test_dir("stl");
    let utf8_dir = tmp.join("Geräte");
    std::fs::create_dir_all(&utf8_dir).unwrap();
    let utf8_path = utf8_dir.join("20mmbox-čřšřěá.stl");
    write_stl(&utf8_path, &TriangleMesh::cube(20.0)).unwrap();
    let loaded_bin = load_stl(&utf8_path).unwrap();
    assert_eq!(loaded_bin.indices.len(), 12);
    assert_vec3_approx(loaded_bin.aabb().unwrap().size(), Vec3::splat(20.0), 1e-4);

    // Nonstandard ASCII LF (with +inf -inf weirdvalue normals & trailing tokens)
    let loaded_nonstd = load_stl_bytes(ASCII_CUBE_LF.as_bytes()).unwrap();
    assert_eq!(loaded_nonstd.indices.len(), 12);
    assert_vec3_approx(
        loaded_nonstd.aabb().unwrap().size(),
        Vec3::splat(20.0),
        1e-4,
    );

    // Nonstandard ASCII CRLF
    let crlf = ASCII_CUBE_LF.replace('\n', "\r\n");
    let loaded_crlf = load_stl_bytes(crlf.as_bytes()).unwrap();
    assert_eq!(loaded_crlf.indices.len(), 12);
    assert_vec3_approx(loaded_crlf.aabb().unwrap().size(), Vec3::splat(20.0), 1e-4);

    let _ = std::fs::remove_dir_all(&tmp);

    // 2. Upstream BambuStudio fixtures when sibling checkout is available
    if let Some(data_dir) = upstream_test_data_dir() {
        for rel in [
            "test_stl/Geräte/20mmbox-čřšřěá.stl",
            "test_stl/ASCII/20mmbox-LF.stl",
            "test_stl/ASCII/20mmbox-CRLF.stl",
            "test_stl/ASCII/20mmbox-nonstandard.stl",
        ] {
            let p = data_dir.join(rel);
            if p.is_file() {
                let mesh = load_stl(&p).unwrap_or_else(|e| panic!("failed {rel}: {e}"));
                assert_vec3_approx(mesh.aabb().unwrap().size(), Vec3::splat(20.0), 1e-3);
            }
        }
    }
}

// ===========================================================================
// test_3mf.cpp
// ===========================================================================

#[test]
fn threemf_utf8_umlaut_path_roundtrip_and_upstream_buechse() {
    let tmp = temp_test_dir("3mf_utf8");
    let umlaut_dir = tmp.join("Geräte");
    std::fs::create_dir_all(&umlaut_dir).unwrap();
    let path = umlaut_dir.join("Büchse.3mf");

    let model = Model::from_mesh("Büchse", TriangleMesh::cube(20.0));
    write_model_3mf(&path, &model).unwrap();
    let loaded = load_3mf(&path).unwrap();
    assert_eq!(loaded.objects.len(), 1);
    assert_vec3_approx(
        loaded.merged_mesh().unwrap().aabb().unwrap().size(),
        Vec3::splat(20.0),
        1e-3,
    );
    let _ = std::fs::remove_dir_all(&tmp);

    if let Some(data_dir) = upstream_test_data_dir() {
        let buechse = data_dir.join("test_3mf/Geräte/Büchse.3mf");
        if buechse.is_file() {
            let loaded_up = load_3mf(&buechse).unwrap();
            assert!(!loaded_up.objects.is_empty());
        }
    }
}

#[test]
fn threemf_export_import_full_4component_transform_roundtrip() {
    // Use upstream Prusa.stl when present, otherwise a deterministic asymmetric mesh.
    let base_mesh = upstream_test_data_dir()
        .map(|d| d.join("test_3mf/Prusa.stl"))
        .filter(|p| p.is_file())
        .and_then(|p| load_stl(p).ok())
        .unwrap_or_else(|| TriangleMesh::overhang_table(6.0, 12.0, 20.0, 4.0));

    let mut src_model = Model::from_mesh("Prusa", base_mesh);
    let obj = &mut src_model.objects[0];

    // Apply 4-component volume transform (offset + rotation + scale + mirror)
    let vol_mat = Mat4::from_translation(Vec3::new(10.0, 20.0, 0.0))
        * Mat4::from_euler(
            EulerRot::XYZ,
            25.0_f32.to_radians(),
            35.0_f32.to_radians(),
            45.0_f32.to_radians(),
        )
        * Mat4::from_scale(Vec3::new(-1.1, 1.2, -1.3));
    obj.volumes[0].mesh.transform(vol_mat);
    obj.volumes[0].matrix = Mat4::IDENTITY;
    obj.rebuild_printable_mesh();

    // Apply 4-component instance transform (offset + rotation + scale + mirror)
    obj.instances[0] = Instance {
        offset: Vec3::new(5.0, 10.0, 0.0),
        rotation_deg: Vec3::new(12.0, 13.0, 14.0),
        scale: Vec3::new(0.9, -0.8, -0.7),
    };

    let src_world = src_model.merged_mesh().unwrap();
    let bytes = write_model_3mf_bytes(&src_model).unwrap();
    let dst_model = elysian_io::load_3mf_bytes(&bytes).unwrap();
    let dst_world = dst_model.merged_mesh().unwrap();

    assert_eq!(src_world.vertices.len(), dst_world.vertices.len());
    assert_eq!(src_world.indices.len(), dst_world.indices.len());
    for (i, (&s, &d)) in src_world
        .vertices
        .iter()
        .zip(dst_world.vertices.iter())
        .enumerate()
    {
        assert!(
            (s - d).abs().max_element() < 1e-2,
            "vertex {i} mismatch: src={s:?} dst={d:?}"
        );
    }
}

#[test]
fn threemf_2d_convex_hull_of_sinking_rotated_object() {
    // 1. Always-on synthetic sinking rotated cube check
    let mut synth = Model::from_mesh("cube", TriangleMesh::cube(20.0));
    synth.objects[0].center_around_origin();
    let inst_mat = Mat4::from_euler(EulerRot::XYZ, -std::f32::consts::FRAC_PI_4, 0.0, 0.0)
        * Mat4::from_scale(Vec3::splat(2.0));
    let hull = synth.objects[0].convex_hull_2d(inst_mat);
    assert!(hull.len() >= 4, "hull={hull:?}");
    // All vertices are strictly within the scaled cube's X span [-20..20] mm
    for p in &hull {
        let (x, _y) = p.to_mm();
        assert!((-20.01..=20.01).contains(&x), "x={x}");
    }

    // 2. Exact upstream Prusa.stl sinking convex hull check (1 um tolerance)
    if let Some(data_dir) = upstream_test_data_dir() {
        let prusa = data_dir.join("test_3mf/Prusa.stl");
        if prusa.is_file() {
            let mesh = load_stl(&prusa).unwrap();
            let mut model = Model::from_mesh("Prusa", mesh);
            model.objects[0].center_around_origin();
            let xf = Mat4::from_euler(EulerRot::XYZ, -std::f32::consts::FRAC_PI_4, 0.0, 0.0)
                * Mat4::from_scale(Vec3::splat(2.0));
            let hull_2d = model.objects[0].convex_hull_2d(xf);

            let expected = [
                Point::new(-91_501_496, -15_914_144),
                Point::new(91_501_496, -15_914_144),
                Point::new(91_501_496, 4_243),
                Point::new(78_229_680, 4_246_883),
                Point::new(56_898_100, 4_246_883),
                Point::new(-85_501_496, 4_242_641),
                Point::new(-91_501_496, 4_243),
            ];
            assert_eq!(hull_2d.len(), expected.len(), "hull_2d={hull_2d:?}");
            // Compare cyclically (convex hull may start at a different vertex than Slic3r's Andrew chain).
            let start = (0..hull_2d.len())
                .find(|&s| {
                    (hull_2d[s].x - expected[0].x).abs() <= 5
                        && (hull_2d[s].y - expected[0].y).abs() <= 5
                })
                .unwrap_or_else(|| {
                    panic!(
                        "expected start {:?} not found in hull {:?}",
                        expected[0], hull_2d
                    )
                });
            for i in 0..expected.len() {
                let p1 = expected[i];
                let p2 = hull_2d[(start + i) % hull_2d.len()];
                assert!(
                    (p1.x - p2.x).abs() <= 10 && (p1.y - p2.y).abs() <= 10,
                    "idx {i}: expected {p1:?}, got {p2:?}"
                );
            }
        }
    }
}
