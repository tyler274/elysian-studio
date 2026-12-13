//! Belle (Zenless Zone Zero) 3.87M-triangle A1 mini organic-tree stress fixture.
//!
//! `tests/belle/belle_zzz.3mf` is a 147 mm assembled figure with two parts
//! (`belle base.stl` + `belle.stl` with `source_in_inches="1"`), 3,870,796
//! triangles total, Bambu Lab A1 mini 0.12 mm High Quality, 8% gyroid infill,
//! and organic tree supports.

mod common;

use elysian_alloc as _;

use elysian_config::{BrimType, InfillPattern, SupportType, WallGenerator};
use elysian_gcode::{assert_matches_cpp_with, parse_config_comments, parse_gcode};
use elysian_io::load_3mf;
use elysian_protocol::read_3mf_entry;

use common::{
    assert_golden_invariants, assert_ratio_in_bounds, bambu_studio_or_skip, run_cpp_slice_3mf,
    rust_slice_plate, scene_3mf,
};

const BELLE_ROLES: &[&str] = &[
    "Outer wall",
    "Inner wall",
    "Sparse infill",
    "Bottom surface",
    "Top surface",
    "Internal solid infill",
    "Brim",
    "Support",
    "Support interface",
];

#[test]
fn belle_3mf_loads() {
    let path = scene_3mf("belle");
    let meta = std::fs::metadata(&path).expect("stat belle_zzz.3mf");
    if meta.len() < 4096 {
        eprintln!(
            "skipping belle_3mf_loads: {} looks like an un-fetched Git LFS pointer ({} bytes)",
            path.display(),
            meta.len()
        );
        return;
    }

    let model = load_3mf(&path).expect("load belle_zzz.3mf");
    assert_eq!(model.plates.len(), 1, "expected 1 plate");
    assert_eq!(model.objects.len(), 1, "expected 1 assembled object");

    let names: Vec<&str> = model.objects[0]
        .volumes
        .iter()
        .map(|v| v.name.as_str())
        .collect();
    assert_eq!(
        names.len(),
        2,
        "expected 2 parts (belle base.stl + belle.stl), got {names:?}"
    );
    assert!(
        names.contains(&"belle base.stl") && names.contains(&"belle.stl"),
        "unexpected part names: {names:?}"
    );

    let belle_part = model.objects[0]
        .volumes
        .iter()
        .find(|v| v.name == "belle.stl")
        .expect("belle.stl volume");
    let base_part = model.objects[0]
        .volumes
        .iter()
        .find(|v| v.name == "belle base.stl")
        .expect("belle base.stl volume");

    let base_faces = base_part.mesh.indices.len();
    let belle_faces = belle_part.mesh.indices.len();
    assert_eq!(base_faces, 1_953_060, "belle base.stl face count");
    assert_eq!(belle_faces, 1_917_736, "belle.stl face count");
    assert_eq!(
        base_faces + belle_faces,
        3_870_796,
        "total assembled face count must be 3,870,796"
    );

    // Verify `source_in_inches` transform produces the ~147 mm assembled figure
    // (rather than an unscaled ~5.8 mm mesh) and inspect embedded model_settings.
    let mesh = model.mesh_for_plate(0).expect("plate 1 mesh");
    assert_eq!(mesh.indices.len(), 3_870_796);
    let aabb = mesh.aabb().expect("assembled aabb");
    assert!(
        (140.0..=155.0).contains(&aabb.size().z),
        "assembled Belle height with source_in_inches transform should be ~147mm, got {:?}",
        aabb.size()
    );

    let settings = model.settings.as_ref().expect("project_settings.config");
    assert!(
        (settings.layer_height_mm - 0.12).abs() < 1e-9,
        "layer_height {}",
        settings.layer_height_mm
    );
    assert!(
        (settings.first_layer_height_mm - 0.2).abs() < 1e-9,
        "first_layer_height {}",
        settings.first_layer_height_mm
    );
    assert_eq!(settings.wall_loops, 2);
    assert_eq!(settings.top_shell_layers, 5);
    assert_eq!(settings.bottom_shell_layers, 5);
    assert!(
        (settings.infill_density - 0.08).abs() < 1e-9,
        "infill_density {}",
        settings.infill_density
    );
    assert_eq!(settings.infill_pattern, InfillPattern::Gyroid);
    assert!(settings.enable_support);
    assert_eq!(settings.support_type, SupportType::Tree);
    assert_eq!(settings.brim_type, BrimType::AutoBrim);
    assert!(!settings.enable_prime_tower);
    assert_eq!(settings.wall_generator, WallGenerator::Classic);

    // Confirm raw 3MF metadata carries A1 mini profile, tree_organic style, and source_in_inches.
    let raw = std::fs::read(&path).expect("read belle_zzz.3mf");
    let proj_cfg = String::from_utf8(
        read_3mf_entry(&raw, "Metadata/project_settings.config")
            .expect("read project_settings.config")
            .expect("project_settings.config entry"),
    )
    .expect("utf8 project_settings.config");
    assert!(
        proj_cfg.contains("A1M") || proj_cfg.contains("A1 mini"),
        "expected A1 mini profile in project_settings.config"
    );
    assert!(
        proj_cfg.contains("tree_organic"),
        "expected tree_organic support_style in project_settings.config"
    );

    let model_cfg = String::from_utf8(
        read_3mf_entry(&raw, "Metadata/model_settings.config")
            .expect("read model_settings.config")
            .expect("model_settings.config entry"),
    )
    .expect("utf8 model_settings.config");
    assert!(
        model_cfg.contains("source_in_inches"),
        "expected source_in_inches metadata in model_settings.config"
    );
}

#[test]
#[ignore = "3.87M-face A1 mini 0.12 mm organic-tree stress plate (~1225 layers); cargo test --release -p elysian-cli --test golden_belle -- --ignored"]
fn belle_matches_cpp_bambu_studio() {
    let Some(bin) = bambu_studio_or_skip() else {
        return;
    };
    let path = scene_3mf("belle");
    let model = load_3mf(&path).expect("load belle_zzz.3mf");
    let settings = model
        .settings
        .clone()
        .expect("embedded project_settings.config");

    let ours_gcode = rust_slice_plate(&model, &settings, 0).expect("rust slice belle");
    let run = common::OracleRunDir::new("belle");
    let dir = run.path();
    let cpp_dir = dir.join("cpp_out");
    let cpp_data = dir.join("cpp_data");
    let _ = std::fs::create_dir_all(&cpp_dir);
    let _ = std::fs::create_dir_all(&cpp_data);
    std::fs::write(dir.join("belle_rs.gcode"), &ours_gcode).unwrap();

    let cpp_gcode = run_cpp_slice_3mf(&bin, &cpp_dir, &cpp_data, &path, 1).unwrap_or_else(|err| {
        panic!(
            "C++ Bambu Studio oracle failed using {}:\n{err}",
            bin.display()
        )
    });

    let ours = parse_gcode(&ours_gcode);
    let cpp = parse_gcode(&cpp_gcode);
    let cpp_cfg = parse_config_comments(&cpp_gcode);

    assert_eq!(
        cpp_cfg.get("layer_height").map(String::as_str),
        Some("0.12"),
        "C++ layer_height: {cpp_cfg:?}"
    );
    assert_eq!(
        cpp_cfg.get("wall_loops").map(String::as_str),
        Some("2"),
        "C++ wall_loops: {cpp_cfg:?}"
    );
    assert_eq!(
        cpp_cfg.get("sparse_infill_pattern").map(String::as_str),
        Some("gyroid"),
        "C++ sparse_infill_pattern: {cpp_cfg:?}"
    );
    assert_eq!(
        cpp_cfg.get("enable_support").map(String::as_str),
        Some("1"),
        "C++ enable_support: {cpp_cfg:?}"
    );

    eprintln!(
        "[golden_belle] RS: layers={} (obj={} sup_only={}) z_max={:.2} time={:?}s weight={:?}g wipes={} m204={} | CPP: layers={:?} (obj={} sup_only={}) z_max={:.2} time={:?}s weight={:?}g wipes={} m204={}",
        ours.layer_changes,
        ours.object_layer_count,
        ours.support_only_layer_count,
        ours.z_max,
        ours.estimated_seconds,
        ours.filament_g,
        ours.wipe_count,
        ours.m204_count,
        cpp.total_layer_number,
        cpp.object_layer_count,
        cpp.support_only_layer_count,
        cpp.z_max,
        cpp.estimated_seconds,
        cpp.filament_g,
        cpp.wipe_count,
        cpp.m204_count,
    );

    assert_golden_invariants("golden_belle", &ours_gcode, &ours);
    let cpp_layers = cpp
        .total_layer_number
        .map(|n| n as usize)
        .unwrap_or(cpp.layer_changes);
    let layer_slop = (cpp_layers / 20).max(5);
    assert_matches_cpp_with(&ours, &cpp, BELLE_ROLES, layer_slop, 0.5);

    if let (Some(rs_g), Some(cpp_g)) = (ours.filament_g, cpp.filament_g) {
        assert_ratio_in_bounds("golden_belle", "weight [g]", rs_g, cpp_g, 0.80, 1.20);
    }
    if let (Some(rs_s), Some(cpp_s)) = (ours.estimated_seconds, cpp.estimated_seconds) {
        assert_ratio_in_bounds("golden_belle", "time [s]", rs_s, cpp_s, 0.75, 1.25);
    }
}
