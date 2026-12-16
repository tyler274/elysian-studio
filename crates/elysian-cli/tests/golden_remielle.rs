//! Remielle 4-colour lithophane: rewrite G-code vs upstream C++ Bambu Studio.
//!
//! `tests/remielle/*.3mf` is H2C 0.08 mm High Quality, 100% zig-zag fill, four
//! PETG colour volumes plus a board with a prime tower. The C++ compare is
//! ignored by default: 848k faces at 0.08 mm is too heavy for every workspace
//! run (`--ignored` to opt in).

mod common;

use elysian_alloc as _;

use elysian_config::SupportType;
use elysian_gcode::{assert_matches_cpp_with, parse_config_comments, parse_gcode};
use elysian_io::load_3mf;

use common::{
    assert_golden_invariants, assert_ratio_in_bounds, bambu_studio_or_skip, run_cpp_slice_3mf,
    rust_slice_plate, scene_3mf,
};

const OBJECT_ROLES: &[&str] = &[
    "Outer wall",
    "Bottom surface",
    "Top surface",
    "Internal solid infill",
    "Brim",
    "Prime tower",
];

#[test]
fn remielle_3mf_loads() {
    let path = scene_3mf("remielle");
    let model = load_3mf(&path).expect("load remielle 3mf");
    assert_eq!(model.objects.len(), 1, "one assembled colour object");
    assert_eq!(model.plates.len(), 1);
    let names: Vec<_> = model.objects[0]
        .volumes
        .iter()
        .map(|v| v.name.as_str())
        .collect();
    assert_eq!(names, ["White", "Board", "Red", "Yellow", "Blue"]);
    let extruders: Vec<_> = model.objects[0]
        .volumes
        .iter()
        .map(|v| v.config.get("extruder").map(String::as_str))
        .collect();
    assert_eq!(
        extruders,
        [Some("1"), Some("1"), Some("2"), Some("3"), Some("4")]
    );
    let settings = model.settings.as_ref().expect("project_settings.config");
    assert!(
        (settings.layer_height_mm - 0.08).abs() < 1e-9,
        "layer_height {}",
        settings.layer_height_mm
    );
    assert!(
        (settings.first_layer_height_mm - 0.08).abs() < 1e-9,
        "first_layer {}",
        settings.first_layer_height_mm
    );
    assert_eq!(settings.wall_loops, 1);
    assert!((settings.infill_density - 1.0).abs() < 1e-9);
    assert_eq!(settings.top_shell_layers, 0);
    assert_eq!(settings.bottom_shell_layers, 1);
    assert!(!settings.enable_support);
    assert_eq!(settings.support_type, SupportType::Tree);
    assert!(settings.enable_prime_tower);
    let mesh = model.mesh_for_plate(0).expect("plate 1 mesh");
    let faces = mesh.indices.len() / 3;
    assert!(
        faces > 100_000,
        "lithophane should be a dense colour mesh, got {faces} faces"
    );
    let aabb = mesh.aabb().expect("aabb");
    assert!(
        aabb.size().x > 50.0 && aabb.size().y > 50.0,
        "XY too small: {:?}",
        aabb.size()
    );
}

#[test]
#[ignore = "848k-face 0.08 mm colour plate; cargo test --release -p elysian-cli --test golden_remielle -- --ignored"]
fn remielle_matches_cpp_bambu_studio() {
    let Some(bin) = bambu_studio_or_skip() else {
        return;
    };
    let path = scene_3mf("remielle");
    let model = load_3mf(&path).expect("load remielle 3mf");
    let settings = model
        .settings
        .clone()
        .expect("embedded project_settings.config");
    let ours_gcode = rust_slice_plate(&model, &settings, 0).expect("rust slice");
    let run = common::OracleRunDir::new("remielle");
    let dir = run.path();
    let cpp_dir = dir.join("cpp_out");
    let cpp_data = dir.join("cpp_data");
    let _ = std::fs::create_dir_all(&cpp_dir);
    let _ = std::fs::create_dir_all(&cpp_data);
    std::fs::write(dir.join("remielle_rs.gcode"), &ours_gcode).unwrap();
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
        Some("0.08"),
        "C++ layer_height: {cpp_cfg:?}"
    );
    assert_eq!(
        cpp_cfg.get("wall_loops").map(String::as_str),
        Some("1"),
        "C++ wall_loops: {cpp_cfg:?}"
    );
    let density = cpp_cfg
        .get("sparse_infill_density")
        .map(String::as_str)
        .unwrap_or("");
    assert!(
        density.contains("100"),
        "C++ sparse_infill_density should be 100%, got {density:?}"
    );

    eprintln!(
        "[golden_remielle] RS: layers={} z_max={:.2} time={:?}s weight={:?}g wipes={} tc={} m620={}/{} | CPP: layers={:?} z_max={:.2} time={:?}s weight={:?}g wipes={} tc={} m620={}/{}",
        ours.layer_changes,
        ours.z_max,
        ours.estimated_seconds,
        ours.filament_g,
        ours.wipe_count,
        ours.toolchange_commands,
        ours.m620_count,
        ours.m621_count,
        cpp.total_layer_number,
        cpp.z_max,
        cpp.estimated_seconds,
        cpp.filament_g,
        cpp.wipe_count,
        cpp.toolchange_commands,
        cpp.m620_count,
        cpp.m621_count,
    );

    assert_golden_invariants("golden_remielle", &ours_gcode, &ours);
    let cpp_layers = cpp
        .total_layer_number
        .map(|n| n as usize)
        .unwrap_or(cpp.layer_changes);
    let layer_slop = (cpp_layers / 20).max(5);
    assert_matches_cpp_with(&ours, &cpp, OBJECT_ROLES, layer_slop, 0.4);

    if let (Some(rs_g), Some(cpp_g)) = (ours.filament_g, cpp.filament_g) {
        assert_ratio_in_bounds("golden_remielle", "weight [g]", rs_g, cpp_g, 0.75, 1.25);
    }
    if let (Some(rs_s), Some(cpp_s)) = (ours.estimated_seconds, cpp.estimated_seconds) {
        assert_ratio_in_bounds("golden_remielle", "time [s]", rs_s, cpp_s, 0.65, 1.35);
    }
}
