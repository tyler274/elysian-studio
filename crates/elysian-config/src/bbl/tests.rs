use super::parse::value_text;
use super::*;
use crate::InfillPattern;
use std::collections::BTreeMap;

#[test]
fn inline_process_json() {
    let dir = std::env::temp_dir().join("bambu-rs-bbl-process");
    let _ = std::fs::create_dir_all(&dir);
    let parent = dir.join("base.json");
    std::fs::write(
        &parent,
        r#"{
                "type": "process",
                "name": "base",
                "wall_loops": "2",
                "layer_height": "0.2",
                "sparse_infill_density": "15%",
                "sparse_infill_pattern": "grid",
                "brim_width": "5"
            }"#,
    )
    .unwrap();
    let child = dir.join("child.json");
    std::fs::write(
        &child,
        r#"{
                "inherits": "base",
                "top_shell_layers": "5",
                "sparse_infill_pattern": "gyroid",
                "wall_generator": "arachne",
                "min_feature_size": "25%",
                "min_bead_width": "85%"
            }"#,
    )
    .unwrap();
    let s = load_bbl_process(&child).unwrap();
    assert_eq!(s.wall_loops, 2);
    assert_eq!(s.top_shell_layers, 5);
    assert!((s.infill_density - 0.15).abs() < 1e-9);
    assert_eq!(s.infill_pattern, InfillPattern::Gyroid);
    assert!((s.brim_width_mm - 5.0).abs() < 1e-9);
    assert_eq!(s.wall_generator, crate::WallGenerator::Arachne);
    assert!((s.min_feature_size - 0.25).abs() < 1e-9);
    assert!((s.min_bead_width - 0.85).abs() < 1e-9);
}

#[test]
fn vertical_shell_region_keys() {
    let mut s = SliceSettings::default();
    let mut pairs = BTreeMap::new();
    pairs.insert("ensure_vertical_shell_thickness".into(), "disabled".into());
    pairs.insert("top_shell_thickness".into(), "0.6".into());
    pairs.insert("bottom_shell_thickness".into(), "0.8".into());
    pairs.insert("minimum_sparse_infill_area".into(), "12".into());
    pairs.insert("infill_direction".into(), "30".into());
    pairs.insert("bridge_angle".into(), "90".into());
    pairs.insert("infill_wall_overlap".into(), "25%".into());
    pairs.insert("bridge_flow".into(), "0.95".into());
    pairs.insert("top_solid_infill_flow_ratio".into(), "0.92".into());
    pairs.insert("initial_layer_flow_ratio".into(), "1.05".into());
    pairs.insert("print_flow_ratio".into(), "1.1".into());
    pairs.insert("monotonic_travel_into_wall".into(), "45.0".into());
    pairs.insert("top_surface_density".into(), "40%".into());
    pairs.insert("bottom_surface_density".into(), "60".into());
    apply_config_pairs(&mut s, &pairs, true);
    assert_eq!(
        s.ensure_vertical_shell_thickness,
        crate::EnsureVerticalShellThickness::Disabled
    );
    assert!((s.top_shell_thickness_mm - 0.6).abs() < 1e-9);
    assert!((s.bottom_shell_thickness_mm - 0.8).abs() < 1e-9);
    assert!((s.minimum_sparse_infill_area_mm2 - 12.0).abs() < 1e-9);
    assert!((s.infill_direction_deg - 30.0).abs() < 1e-9);
    assert!((s.bridge_angle_deg - 90.0).abs() < 1e-9);
    assert!((s.infill_wall_overlap - 0.25).abs() < 1e-9);
    assert!((s.bridge_flow - 0.95).abs() < 1e-9);
    assert!((s.top_solid_infill_flow_ratio - 0.92).abs() < 1e-9);
    assert!((s.initial_layer_flow_ratio - 1.05).abs() < 1e-9);
    assert!((s.print_flow_ratio - 1.1).abs() < 1e-9);
    assert!((s.monotonic_travel_into_wall - 0.45).abs() < 1e-9);
    assert!((s.top_surface_density - 0.40).abs() < 1e-9);
    assert!((s.bottom_surface_density - 0.60).abs() < 1e-9);
    pairs.insert("seam_gap".into(), "20%".into());
    apply_config_pairs(&mut s, &pairs, true);
    assert!((s.seam_gap - 0.20).abs() < 1e-9);
    assert!((s.seam_gap_mm() - 0.08).abs() < 1e-9);
    pairs.insert("only_one_wall_first_layer".into(), "1".into());
    apply_config_pairs(&mut s, &pairs, true);
    assert!(s.only_one_wall_first_layer);
    pairs.insert("skirt_height".into(), "3".into());
    apply_config_pairs(&mut s, &pairs, true);
    assert_eq!(s.skirt_height, 1);
    apply_config_pairs(&mut s, &pairs, false);
    assert_eq!(s.skirt_height, 3);
    pairs.insert("draft_shield".into(), "enabled".into());
    apply_config_pairs(&mut s, &pairs, true);
    assert_eq!(s.draft_shield, crate::DraftShield::Disabled);
    apply_config_pairs(&mut s, &pairs, false);
    assert_eq!(s.draft_shield, crate::DraftShield::Enabled);
    pairs.insert("ooze_prevention".into(), "1".into());
    apply_config_pairs(&mut s, &pairs, true);
    assert!(!s.ooze_prevention);
    apply_config_pairs(&mut s, &pairs, false);
    assert!(s.ooze_prevention);
    pairs.insert("reduce_infill_retraction_mode".into(), "Enabled".into());
    apply_config_pairs(&mut s, &pairs, false);
    assert_eq!(
        s.reduce_infill_retraction_mode,
        crate::ReduceInfillRetractionMode::Enabled
    );
    pairs.insert("filament_metal_stickiness".into(), "High".into());
    apply_config_pairs(&mut s, &pairs, false);
    assert_eq!(
        s.filament_metal_stickiness,
        crate::FilamentMetalStickiness::High
    );
    assert!(s.should_reduce_infill_retraction());
    s.reduce_infill_retraction_mode = crate::ReduceInfillRetractionMode::Auto;
    assert!(!s.should_reduce_infill_retraction());
    s.filament_metal_stickiness = crate::FilamentMetalStickiness::None;
    assert!(s.should_reduce_infill_retraction());
}

#[test]
fn wall_infill_order_remaps_to_wall_sequence() {
    let mut s = SliceSettings::default();
    let mut pairs = BTreeMap::new();
    pairs.insert(
        "wall_infill_order".into(),
        "outer wall/inner wall/infill".into(),
    );
    apply_config_pairs(&mut s, &pairs, true);
    assert_eq!(s.wall_sequence, crate::WallSequence::OuterInner);
    assert!(!s.is_infill_first);

    let mut s = SliceSettings::default();
    let mut pairs = BTreeMap::new();
    pairs.insert(
        "wall_infill_order".into(),
        "infill/inner wall/outer wall".into(),
    );
    apply_config_pairs(&mut s, &pairs, false);
    assert_eq!(s.wall_sequence, crate::WallSequence::InnerOuter);
    assert!(s.is_infill_first);

    let mut s = SliceSettings::default();
    let mut pairs = BTreeMap::new();
    pairs.insert(
        "wall_infill_order".into(),
        "inner-outer-inner wall/infill".into(),
    );
    apply_config_pairs(&mut s, &pairs, true);
    assert_eq!(s.wall_sequence, crate::WallSequence::InnerOuterInner);
    assert!(s.weaves_inner_outer_inner());

    let mut s = SliceSettings::default();
    let mut pairs = BTreeMap::new();
    pairs.insert("wall_sequence".into(), "outer wall/inner wall".into());
    apply_config_pairs(&mut s, &pairs, true);
    assert_eq!(s.wall_sequence, crate::WallSequence::OuterInner);
    assert!(s.outer_walls_first());
    assert!(!s.weaves_inner_outer_inner());
}

#[test]
fn upstream_fdm_process_0_20() {
    let Some(res) = bbl_resources_dir() else {
        panic!(
                "upstream BambuStudio resources not found; set BAMBU_STUDIO_RESOURCES or keep ../BambuStudio checked out"
            );
    };
    let path = res.join("profiles/BBL/process/fdm_process_single_0.20.json");
    assert!(path.is_file(), "missing {}", path.display());
    let s = load_bbl_process(&path).unwrap();
    assert!((s.layer_height_mm - 0.2).abs() < 1e-9);
    assert_eq!(s.wall_loops, 2);
    assert_eq!(s.top_shell_layers, 5);
    assert_eq!(s.bottom_shell_layers, 3);
    assert!((s.top_shell_thickness_mm - 1.0).abs() < 1e-9);
    assert!(s.bottom_shell_thickness_mm.abs() < 1e-9);
    assert_eq!(
        s.ensure_vertical_shell_thickness,
        crate::EnsureVerticalShellThickness::Enabled
    );
    assert_eq!(s.skirt_loops, 0);
    assert_eq!(s.skirt_height, 1);
    assert_eq!(s.draft_shield, crate::DraftShield::Disabled);
    assert!(!s.ooze_prevention);
    assert!((s.brim_width_mm - 5.0).abs() < 1e-9);
    assert!((s.brim_object_gap_mm - 0.1).abs() < 1e-9);
    assert!((s.line_width_mm - 0.42).abs() < 1e-9);
    assert!((s.initial_layer_line_width_mm - 0.5).abs() < 1e-9);
    assert!((s.initial_layer_infill_line_width_mm - 0.5).abs() < 1e-9);
    assert!((s.inner_wall_line_width_mm - 0.45).abs() < 1e-9);
    assert!((s.outer_wall_line_width_mm - 0.42).abs() < 1e-9);
    assert!((s.sparse_infill_line_width_mm - 0.45).abs() < 1e-9);
    assert!((s.internal_solid_infill_line_width_mm - 0.42).abs() < 1e-9);
    assert!((s.top_surface_line_width_mm - 0.42).abs() < 1e-9);
    assert!((s.support_line_width_mm - 0.42).abs() < 1e-9);
    assert!((s.infill_density - 0.15).abs() < 1e-9);
    assert_eq!(s.infill_pattern, InfillPattern::Grid);
    assert_eq!(s.fill_multiline, 1);
    assert!(!s.infill_combination);
    assert!((s.infill_direction_deg - 45.0).abs() < 1e-9);
    assert!(s.bridge_angle_deg.abs() < 1e-9);
    assert_eq!(s.brim_type, crate::BrimType::AutoBrim);
    assert!(!s.symmetric_infill_y_axis);
    assert!((s.minimum_sparse_infill_area_mm2 - 15.0).abs() < 1e-9);
    assert!((s.infill_wall_overlap - 0.15).abs() < 1e-9);
    assert!((s.bridge_flow - 1.0).abs() < 1e-9);
    assert!((s.top_solid_infill_flow_ratio - 1.0).abs() < 1e-9);
    assert!((s.initial_layer_flow_ratio - 1.0).abs() < 1e-9);
    assert!((s.print_flow_ratio - 1.0).abs() < 1e-9);
    assert!(!s.thick_bridges);
    assert!(!s.alternate_extra_wall);
    assert!(s.enable_arc_fitting);
    assert!((s.resolution_mm - 0.012).abs() < 1e-9);
    assert!(!s.enable_support);
    assert_eq!(s.support_filament, 0);
    assert_eq!(s.support_interface_filament, 0);
    assert!(!s.support_on_build_plate_only);
    assert!(s.max_bridge_length_mm.abs() < 1e-9);
    assert!(!s.bridge_no_support);
    assert!(s.support_remove_small_overhang);
    assert!(!s.support_critical_regions_only);
    assert!(!s.support_interface_loop_pattern);
    assert_eq!(s.support_base_pattern, crate::SupportBasePattern::Default);
    assert!((s.support_base_pattern_spacing_mm - 2.5).abs() < 1e-9);
    assert_eq!(
        s.support_interface_pattern,
        crate::SupportInterfacePattern::Auto
    );
    assert!((s.support_interface_spacing_mm - 0.5).abs() < 1e-9);
    assert_eq!(s.support_interface_bottom_layers, 2);
    assert!((s.support_bottom_interface_spacing_mm - 0.5).abs() < 1e-9);
    assert!((s.support_top_z_distance_mm - 0.2).abs() < 1e-9);
    assert!((s.support_bottom_z_distance_mm - 0.2).abs() < 1e-9);
    assert!(s.support_angle_deg.abs() < 1e-9);
    assert!(!s.enable_support_ironing);
    assert!(s.support_ironing_direction_deg.abs() < 1e-9);
    assert!((s.support_ironing_flow - 0.10).abs() < 1e-9);
    assert!((s.support_ironing_speed_mm_s - 30.0).abs() < 1e-9);
    assert!(s.support_expansion_mm.abs() < 1e-9);
    assert!(!s.enable_wrapping_detection);
    assert_eq!(s.support_type, crate::SupportType::Tree);
    assert!((s.support_object_first_layer_gap_mm - 0.2).abs() < 1e-9);
    assert!((s.tree_branch_diameter_mm - 2.0).abs() < 1e-9);
    assert!((s.tree_branch_diameter_angle_deg - 5.0).abs() < 1e-9);
    assert!((s.tree_branch_distance_mm - 5.0).abs() < 1e-9);
    assert_eq!(s.tree_support_wall_count, -1);
    assert!(!s.interface_shells);
    assert_eq!(s.ironing_type, crate::IroningType::NoIroning);
    assert!((s.ironing_direction_deg - 45.0).abs() < 1e-9);
    assert_eq!(
        s.reduce_infill_retraction_mode,
        crate::ReduceInfillRetractionMode::Auto
    );
    assert!(!s.reduce_crossing_wall);
    assert!(s.max_travel_detour_distance.abs() < 1e-9);
    assert!(!s.max_travel_detour_is_percent);
    assert!(!s.avoid_crossing_wall_includes_support);
    assert!((s.ironing_flow - 0.10).abs() < 1e-9);
    assert!((s.elephant_foot_mm - 0.15).abs() < 1e-9);
    assert!(!s.precise_z_height);
    assert_eq!(s.top_surface_pattern, crate::SurfacePattern::MonotonicLine);
    assert_eq!(s.bottom_surface_pattern, crate::SurfacePattern::Monotonic);
    assert_eq!(
        s.internal_solid_infill_pattern,
        crate::SurfacePattern::Rectilinear
    );
    assert_eq!(s.sub_top_surface_pattern, crate::SurfacePattern::Monotonic);
    assert!(s.monotonic_travel_into_wall.abs() < 1e-9);
    assert!((s.top_surface_density - 1.0).abs() < 1e-9);
    assert!((s.bottom_surface_density - 1.0).abs() < 1e-9);
    assert_eq!(s.raft_layers, 0);
    assert_eq!(s.top_one_wall, crate::TopOneWallType::AllTop);
    assert!(!s.only_one_wall_first_layer);
    assert_eq!(s.fuzzy_skin, crate::FuzzySkinType::None);
    assert_eq!(s.fuzzy_skin_noise_type, crate::FuzzySkinNoiseType::Classic);
    assert_eq!(s.fuzzy_skin_mode, crate::FuzzySkinMode::Displacement);
    assert!((s.fuzzy_skin_scale - 1.0).abs() < 1e-9);
    assert_eq!(s.fuzzy_skin_octaves, 4);
    assert!((s.fuzzy_skin_persistence - 0.5).abs() < 1e-9);
    assert_eq!(s.wall_generator, crate::WallGenerator::Classic);
    assert!(!s.detect_thin_wall);
    assert_eq!(s.wall_sequence, crate::WallSequence::InnerOuter);
    assert!(!s.precise_outer_wall);
    assert!(!s.is_infill_first);
    assert_eq!(s.seam, crate::SeamPosition::Aligned);
    assert!(!s.seam_placement_away_from_overhangs);
    assert!((s.seam_gap - 0.15).abs() < 1e-9);
    assert!((s.seam_gap_mm() - 0.06).abs() < 1e-9);
    assert_eq!(s.seam_slope_type, crate::SeamScarfType::None);
    assert_eq!(s.filament_scarf_seam_type, crate::SeamScarfType::None);
    assert!(!s.override_filament_scarf_seam_setting);
    assert!(s.seam_slope_start_height_is_percent);
    assert!((s.seam_slope_start_height - 10.0).abs() < 1e-9);
    assert!((s.scarf_start_ratio(0.2) - 0.10).abs() < 1e-9);
    assert!(s.seam_slope_gap.abs() < 1e-9);
    assert!(!s.seam_slope_gap_is_percent);
    assert!((s.seam_slope_min_length_mm - 10.0).abs() < 1e-9);
    assert!(!s.seam_slope_entire_loop);
    assert_eq!(s.seam_slope_steps, 10);
    assert!(s.seam_slope_inner_walls);
    assert!(s.seam_slope_conditional);
    assert_eq!(s.scarf_angle_threshold_deg, 155);
    assert!(!s.apply_scarf_seam_on_circles);
    assert!(s.filament_scarf_height_is_percent);
    assert!((s.filament_scarf_height - 10.0).abs() < 1e-9);
    assert!(s.filament_scarf_gap_is_percent);
    assert!(s.filament_scarf_gap.abs() < 1e-9);
    assert!((s.filament_scarf_length_mm - 10.0).abs() < 1e-9);
    assert!(crate::is_region_key("vertical_shell_speed"));
    assert!(crate::is_region_key("filter_out_gap_fill"));
    assert!(crate::is_region_key("seam_slope_conditional"));
    assert!(!crate::is_region_key("filament_scarf_height"));
    assert_eq!(s.effective_seam_slope_type(), crate::SeamScarfType::None);
    assert!((s.min_feature_size - 0.25).abs() < 1e-9);
    assert!((s.min_bead_width - 0.85).abs() < 1e-9);
    assert!(s.small_perimeter_speed_is_percent);
    assert!((s.small_perimeter_speed - 50.0).abs() < 1e-9);
    assert!(s.small_perimeter_threshold_mm.abs() < 1e-9);
    assert!((s.small_perimeter_speed_mm_s() - 100.0).abs() < 1e-9);
    assert!(s.enable_prime_tower);
    assert!((s.prime_tower_width_mm - 35.0).abs() < 1e-9);
    assert!((s.prime_tower_brim_width_mm - 3.0).abs() < 1e-9);
    assert!((s.prime_tower_max_speed_mm_s - 90.0).abs() < 1e-9);
    assert!(!s.wipe_tower_no_sparse_layers);
    assert!(
        !s.has_wipe_tower(),
        "single-filament 0.20 has no wipe tower"
    );
    assert!(s.detect_floating_vertical_shell);
    assert!(s.detect_narrow_internal_solid_infill);
    assert!(s.vertical_shell_speed_is_percent);
    assert!((s.vertical_shell_speed - 80.0).abs() < 1e-9);
    assert!((s.support_speed_mm_s - 150.0).abs() < 1e-9);
    assert!((s.support_interface_speed_mm_s - 80.0).abs() < 1e-9);
    assert!((s.gap_infill_speed_mm_s - 250.0).abs() < 1e-9);
    let baked = SliceSettings::bbl_0_20();
    assert_eq!(baked.top_shell_layers, s.top_shell_layers);
    assert!((baked.top_shell_thickness_mm - s.top_shell_thickness_mm).abs() < 1e-9);
    assert_eq!(baked.wall_loops, s.wall_loops);
    assert_eq!(baked.infill_pattern, s.infill_pattern);
    assert_eq!(baked.top_surface_pattern, s.top_surface_pattern);
    assert_eq!(baked.bottom_surface_pattern, s.bottom_surface_pattern);
    assert!((baked.infill_density - s.infill_density).abs() < 1e-9);
    assert!((baked.brim_width_mm - s.brim_width_mm).abs() < 1e-9);
    assert_eq!(baked.elephant_foot_mm, s.elephant_foot_mm);
    assert!((baked.brim_object_gap_mm - s.brim_object_gap_mm).abs() < 1e-9);
    assert!((baked.initial_layer_line_width_mm - s.initial_layer_line_width_mm).abs() < 1e-9);
    assert!(
        (baked.initial_layer_infill_line_width_mm - s.initial_layer_infill_line_width_mm).abs()
            < 1e-9
    );
    assert_eq!(
        baked.internal_solid_infill_pattern,
        s.internal_solid_infill_pattern
    );
    assert_eq!(baked.sub_top_surface_pattern, s.sub_top_surface_pattern);
    assert!((baked.inner_wall_line_width_mm - s.inner_wall_line_width_mm).abs() < 1e-9);
    assert!((baked.sparse_infill_line_width_mm - s.sparse_infill_line_width_mm).abs() < 1e-9);
    assert_eq!(baked.top_one_wall, s.top_one_wall);
    assert_eq!(baked.support_type, crate::SupportType::Tree);
}

#[test]
fn line_width_for_matches_cpp_print_region_flow() {
    let mut s = SliceSettings {
        line_width_mm: 0.42,
        ..SliceSettings::default()
    };
    assert!((s.line_width_for(crate::FlowRole::Perimeter, false) - 0.42).abs() < 1e-9);
    assert!((s.line_width_for(crate::FlowRole::Perimeter, true) - 0.42).abs() < 1e-9);
    s.initial_layer_line_width_mm = 0.5;
    s.inner_wall_line_width_mm = 0.45;
    s.outer_wall_line_width_mm = 0.42;
    s.sparse_infill_line_width_mm = 0.45;
    assert!((s.line_width_for(crate::FlowRole::Perimeter, true) - 0.5).abs() < 1e-9);
    assert!((s.line_width_for(crate::FlowRole::SparseInfill, true) - 0.5).abs() < 1e-9);
    s.initial_layer_infill_line_width_mm = 0.8;
    assert!((s.line_width_for(crate::FlowRole::Perimeter, true) - 0.5).abs() < 1e-9);
    assert!((s.line_width_for(crate::FlowRole::ExternalPerimeter, true) - 0.5).abs() < 1e-9);
    assert!((s.line_width_for(crate::FlowRole::SparseInfill, true) - 0.8).abs() < 1e-9);
    assert!((s.line_width_for(crate::FlowRole::SolidInfill, true) - 0.8).abs() < 1e-9);
    assert!((s.line_width_for(crate::FlowRole::TopSolidInfill, true) - 0.8).abs() < 1e-9);
    assert!((s.line_width_for(crate::FlowRole::SupportMaterial, true) - 0.5).abs() < 1e-9);
    assert!((s.line_width_for(crate::FlowRole::Perimeter, false) - 0.45).abs() < 1e-9);
    assert!((s.line_width_for(crate::FlowRole::ExternalPerimeter, false) - 0.42).abs() < 1e-9);
    assert!((s.line_width_for(crate::FlowRole::SparseInfill, false) - 0.45).abs() < 1e-9);
    let baked = SliceSettings::bbl_0_20();
    assert!((baked.arc_fit_tolerance_mm(crate::FlowRole::SparseInfill) - 0.04).abs() < 1e-9);
    assert!((baked.arc_fit_tolerance_mm(crate::FlowRole::SupportMaterial) - 0.0375).abs() < 1e-9);
    assert!((baked.arc_fit_tolerance_mm(crate::FlowRole::ExternalPerimeter) - 0.012).abs() < 1e-9);
}

#[test]
fn gcode_path_flow_factor_matches_cpp_extrude() {
    let mut s = SliceSettings {
        top_solid_infill_flow_ratio: 0.8,
        initial_layer_flow_ratio: 1.2,
        ..SliceSettings::default()
    };
    assert!(
        (s.gcode_path_flow_factor(crate::FlowRole::TopSolidInfill, true) - 0.8).abs() < 1e-9,
        "top solid wins over the first-layer factor"
    );
    assert!((s.gcode_path_flow_factor(crate::FlowRole::TopSolidInfill, false) - 0.8).abs() < 1e-9);
    assert!((s.gcode_path_flow_factor(crate::FlowRole::Perimeter, true) - 1.2).abs() < 1e-9);
    assert!((s.gcode_path_flow_factor(crate::FlowRole::SolidInfill, true) - 1.2).abs() < 1e-9);
    assert!((s.gcode_path_flow_factor(crate::FlowRole::Perimeter, false) - 1.0).abs() < 1e-9);
    s.print_flow_ratio = 2.0;
    assert!(
        (s.gcode_path_flow_factor(crate::FlowRole::TopSolidInfill, true) - 1.6).abs() < 1e-9,
        "print_flow_ratio multiplies before top solid"
    );
    assert!((s.gcode_path_flow_factor(crate::FlowRole::Perimeter, true) - 2.4).abs() < 1e-9);
    assert!((s.gcode_path_flow_factor(crate::FlowRole::Perimeter, false) - 2.0).abs() < 1e-9);
}

#[test]
fn brim_type_and_bridge_angle_match_cpp() {
    let mut s = SliceSettings {
        brim_width_mm: 5.0,
        ..SliceSettings::default()
    };
    assert!(s.has_outer_brim());
    s.brim_type = crate::BrimType::NoBrim;
    assert!(!s.has_outer_brim());
    s.brim_type = crate::BrimType::InnerOnly;
    assert!(!s.has_outer_brim());
    s.brim_type = crate::BrimType::OuterOnly;
    assert!(s.has_outer_brim());
    s.infill_direction_deg = 45.0;
    s.bridge_angle_deg = 90.0;
    assert!((s.bridge_fill_angle_deg(false) - 45.0).abs() < 1e-9);
    assert!((s.bridge_fill_angle_deg(true) - 90.0).abs() < 1e-9);
    s.bridge_angle_deg = 0.0;
    assert!((s.bridge_fill_angle_deg(true) - 45.0).abs() < 1e-9);
}

#[test]
fn print_flow_ratio_and_xy_hole_compensation_match_cpp() {
    let s = SliceSettings::default();
    assert!((s.print_flow_ratio - 1.0).abs() < 1e-9);
    assert!(s.xy_hole_compensation_mm.abs() < 1e-9);
}

#[test]
fn support_ironing_flow_and_speed_match_cpp() {
    let s = SliceSettings::default();
    assert!((s.support_ironing_flow - 0.10).abs() < 1e-9);
    assert!((s.support_ironing_speed_mm_s - 20.0).abs() < 1e-9);
    let baked = SliceSettings::bbl_0_20();
    assert!((baked.support_ironing_flow - 0.10).abs() < 1e-9);
    assert!((baked.support_ironing_speed_mm_s - 30.0).abs() < 1e-9);
}

#[test]
fn ironing_direction_and_support_ironing_direction_match_cpp() {
    let mut s = SliceSettings::default();
    assert!((s.ironing_direction_deg - 45.0).abs() < 1e-9);
    assert!(s.support_ironing_direction_deg.abs() < 1e-9);
    assert!((s.ironing_angle_deg() - 90.0).abs() < 1e-9);
    s.infill_direction_deg = 0.0;
    s.ironing_direction_deg = 45.0;
    assert!((s.ironing_angle_deg() - 45.0).abs() < 1e-9);
}

#[test]
fn support_first_layer_gap_and_tree_branch_distance_match_cpp() {
    let mut s = SliceSettings::default();
    assert!((s.support_object_first_layer_gap_mm - 0.2).abs() < 1e-9);
    assert!((s.tree_branch_distance_mm - 5.0).abs() < 1e-9);
    assert!((s.support_xy_gap_mm(0) - 0.2).abs() < 1e-9);
    assert!((s.support_xy_gap_mm(1) - 0.35).abs() < 1e-9);
    s.support_object_first_layer_gap_mm = 1.5;
    s.support_xy_distance_mm = 0.8;
    assert!((s.support_xy_gap_mm(0) - 1.5).abs() < 1e-9);
    assert!((s.support_xy_gap_mm(3) - 0.8).abs() < 1e-9);
}

#[test]
fn tree_branch_diameter_angle_and_branch_angle_match_cpp() {
    let mut s = SliceSettings::default();
    assert!((s.tree_branch_diameter_angle_deg - 5.0).abs() < 1e-9);
    assert!((s.tree_branch_angle_deg - 45.0).abs() < 1e-9);
    let base = s.tree_branch_radius_mm(0.0);
    assert!((base - 1.0).abs() < 1e-9, "contact radius is half of 2 mm");
    s.tree_branch_diameter_angle_deg = 0.0;
    assert!((s.tree_branch_radius_mm(24.0) - 1.0).abs() < 1e-9);
    s.tree_branch_diameter_angle_deg = 5.0;
    let grown = s.tree_branch_radius_mm(24.0);
    assert!(
        grown > 2.5,
        "C++ tan(5°) should thicken trunks toward the plate, got {grown}"
    );
}

#[test]
fn sub_top_surface_pattern_match_cpp() {
    let s = SliceSettings::default();
    assert_eq!(s.sub_top_surface_pattern, crate::SurfacePattern::Monotonic);
    let baked = SliceSettings::bbl_0_20();
    assert_eq!(
        baked.sub_top_surface_pattern,
        crate::SurfacePattern::Monotonic
    );
}

#[test]
fn monotonic_travel_into_wall_match_cpp() {
    let s = SliceSettings::default();
    assert!(s.monotonic_travel_into_wall.abs() < 1e-9);
    let baked = SliceSettings::bbl_0_20();
    assert!(
        baked.monotonic_travel_into_wall.abs() < 1e-9,
        "do not bake H2C dual 45% into bbl_0_20"
    );
}

#[test]
fn support_interface_bottom_layers_and_spacing_match_cpp() {
    let mut s = SliceSettings::default();
    assert_eq!(s.support_interface_bottom_layers, 0);
    assert!((s.support_bottom_interface_spacing_mm - 0.5).abs() < 1e-9);
    assert_eq!(s.resolved_support_interface_bottom_layers(), 0);
    s.support_interface_bottom_layers = -1;
    assert_eq!(
        s.resolved_support_interface_bottom_layers(),
        s.support_interface_layers
    );
    s.support_interface_bottom_layers = 2;
    assert_eq!(s.resolved_support_interface_bottom_layers(), 2);
    let baked = SliceSettings::bbl_0_20();
    assert_eq!(baked.support_interface_bottom_layers, 0);
    assert!((baked.support_bottom_interface_spacing_mm - 0.5).abs() < 1e-9);
}

#[test]
fn support_z_gap_layers_match_cpp() {
    let mut s = SliceSettings::default();
    assert!((s.support_top_z_distance_mm - 0.2).abs() < 1e-9);
    assert!((s.support_bottom_z_distance_mm - 0.2).abs() < 1e-9);
    assert_eq!(s.support_top_gap_layers(), 1);
    assert_eq!(s.support_bottom_gap_layers(), 1);
    s.support_top_z_distance_mm = 0.0;
    assert_eq!(s.support_top_gap_layers(), 0);
    s.support_bottom_z_distance_mm = 0.0;
    assert_eq!(
        s.support_bottom_gap_layers(),
        0,
        "C++ copies top when bottom <= 0"
    );
    s.support_top_z_distance_mm = 0.4;
    assert_eq!(s.support_bottom_gap_layers(), 2);
    s.support_bottom_z_distance_mm = 0.6;
    assert_eq!(s.support_bottom_gap_layers(), 3);
    let baked = SliceSettings::bbl_0_20();
    assert!((baked.support_top_z_distance_mm - 0.2).abs() < 1e-9);
    assert!((baked.support_bottom_z_distance_mm - 0.2).abs() < 1e-9);
}

#[test]
fn bridging_flow_matches_cpp_thick_and_thin() {
    let mut s = SliceSettings {
        line_width_mm: 0.42,
        nozzle_diameter_mm: 0.4,
        bridge_flow: 1.0,
        ..SliceSettings::default()
    };
    let thin = crate::Flow::bridging_flow(&s, crate::FlowRole::SolidInfill, 0.2, false, false);
    assert!(!thin.bridge);
    assert!((thin.width_mm - 0.42).abs() < 1e-9);
    assert!((thin.mm3_per_mm() - 0.42 * 0.2).abs() < 1e-9);
    assert!((thin.spacing_mm() - 0.42).abs() < 1e-9);
    s.bridge_flow = 0.5;
    let thin_half = crate::Flow::bridging_flow(&s, crate::FlowRole::SolidInfill, 0.2, false, false);
    assert!((thin_half.mm3_per_mm() / thin.mm3_per_mm() - 0.5).abs() < 1e-9);
    s.bridge_flow = 1.0;
    let thick = crate::Flow::bridging_flow(&s, crate::FlowRole::SolidInfill, 0.2, false, true);
    assert!(thick.bridge);
    assert!((thick.width_mm - 0.4).abs() < 1e-9);
    let expected_mm3 = std::f64::consts::PI * 0.2 * 0.2;
    assert!((thick.mm3_per_mm() - expected_mm3).abs() < 1e-9);
    assert!((thick.spacing_mm() - (0.4 + crate::BRIDGE_EXTRA_SPACING_MM)).abs() < 1e-9);
    s.bridge_flow = 4.0;
    let thick_wide = crate::Flow::bridging_flow(&s, crate::FlowRole::SolidInfill, 0.2, false, true);
    assert!((thick_wide.width_mm - 0.8).abs() < 1e-9);
}

#[test]
fn flatten_standard_0_20_merges_inherits() {
    let Some(paths) = bbl_oracle_paths() else {
        return;
    };
    let flat = flatten_bbl_profile(&paths.process).unwrap();
    let obj = flat.as_object().unwrap();
    assert_eq!(
        value_text(obj.get("sparse_infill_density").unwrap()).as_deref(),
        Some("15%")
    );
    assert_eq!(
        value_text(obj.get("sparse_infill_pattern").unwrap()).as_deref(),
        Some("grid")
    );
    assert_eq!(
        value_text(obj.get("infill_wall_overlap").unwrap()).as_deref(),
        Some("15%")
    );
    assert_eq!(
        value_text(obj.get("top_shell_layers").unwrap()).as_deref(),
        Some("5")
    );
    assert_eq!(
        value_text(obj.get("skirt_loops").unwrap()).as_deref(),
        Some("0")
    );
    assert_eq!(
        value_text(obj.get("skirt_height").unwrap()).as_deref(),
        Some("1")
    );
    assert_eq!(
        value_text(obj.get("draft_shield").unwrap()).as_deref(),
        Some("disabled")
    );
    assert_eq!(
        value_text(obj.get("reduce_infill_retraction_mode").unwrap()).as_deref(),
        Some("Auto")
    );
    assert_eq!(
        value_text(obj.get("reduce_crossing_wall").unwrap()).as_deref(),
        Some("0")
    );
    assert_eq!(
        value_text(obj.get("max_travel_detour_distance").unwrap()).as_deref(),
        Some("0")
    );
    assert_eq!(
        value_text(obj.get("avoid_crossing_wall_includes_support").unwrap()).as_deref(),
        Some("0")
    );
    assert_eq!(
        value_text(obj.get("fuzzy_skin").unwrap()).as_deref(),
        Some("none")
    );
    assert_eq!(
        value_text(obj.get("fuzzy_skin_noise_type").unwrap()).as_deref(),
        Some("classic")
    );
    assert_eq!(
        value_text(obj.get("fuzzy_skin_mode").unwrap()).as_deref(),
        Some("displacement")
    );
    assert_eq!(
        value_text(obj.get("seam_slope_type").unwrap()).as_deref(),
        Some("none")
    );
    assert_eq!(
        value_text(obj.get("override_filament_scarf_seam_setting").unwrap()).as_deref(),
        Some("0")
    );
    assert_eq!(
        value_text(obj.get("seam_slope_start_height").unwrap()).as_deref(),
        Some("10%")
    );
    assert_eq!(
        value_text(obj.get("seam_slope_min_length").unwrap()).as_deref(),
        Some("10")
    );
    assert_eq!(
        value_text(obj.get("wall_infill_order").unwrap()).as_deref(),
        Some("inner wall/outer wall/infill")
    );
    assert_eq!(
        value_text(obj.get("brim_width").unwrap()).as_deref(),
        Some("5")
    );
    assert_eq!(
        value_text(obj.get("brim_object_gap").unwrap()).as_deref(),
        Some("0.1")
    );
    assert_eq!(
        value_text(obj.get("inner_wall_line_width").unwrap()).as_deref(),
        Some("0.45")
    );
    assert_eq!(
        value_text(obj.get("initial_layer_line_width").unwrap()).as_deref(),
        Some("0.5")
    );
    assert!(!obj.contains_key("inherits"));
    let s = load_bbl_process(&paths.process).unwrap();
    assert!((s.infill_density - 0.15).abs() < 1e-9);
    assert_eq!(s.infill_pattern, InfillPattern::Grid);
    assert!(
        (s.monotonic_travel_into_wall - 0.45).abs() < 1e-9,
        "H2C dual_common sets 45%"
    );
    assert!((s.minimum_sparse_infill_area_mm2 - 15.0).abs() < 1e-9);
    assert_eq!(s.top_shell_layers, 5);
    assert_eq!(s.skirt_loops, 0);
    assert_eq!(s.skirt_height, 1);
    assert_eq!(s.draft_shield, crate::DraftShield::Disabled);
    assert!(!s.ooze_prevention);
    assert_eq!(
        s.reduce_infill_retraction_mode,
        crate::ReduceInfillRetractionMode::Auto
    );
    assert!((s.default_acceleration_mm_s2 - 8000.0).abs() < 1.0);
    assert!((s.outer_wall_acceleration_mm_s2 - 5000.0).abs() < 1.0);
    assert!((s.initial_layer_acceleration_mm_s2 - 500.0).abs() < 1.0);
    assert!((s.travel_short_distance_acceleration_mm_s2 - 250.0).abs() < 1.0);
    assert!(s.enable_prime_tower);
    assert!((s.prime_tower_width_mm - 60.0).abs() < 1e-9);
    assert!((s.prime_tower_brim_width_mm + 1.0).abs() < 1e-9);
    assert!(!s.has_wipe_tower());
}

#[test]
fn generic_pla_sets_part_cooling() {
    let Some(paths) = bbl_oracle_paths() else {
        return;
    };
    let mut s = SliceSettings::default();
    overlay_bbl_profile(&mut s, &paths.filament).unwrap();
    assert_eq!(s.fan_min_speed, 100);
    assert_eq!(s.fan_max_speed, 100);
    assert_eq!(s.close_fan_the_first_x_layers, 1);
    assert!(s.reduce_fan_stop_start_freq);
    assert!((s.fan_cooling_layer_time_s - 100.0).abs() < 1e-9);
    assert!((s.slow_down_layer_time_s - 8.0).abs() < 1e-9);
    assert!((s.filament_density_g_cm3 - 1.24).abs() < 1e-9);
    assert_eq!(
        s.filament_metal_stickiness,
        crate::FilamentMetalStickiness::None
    );
    assert!((s.filament_max_volumetric_speed_mm3_s - 12.0).abs() < 1e-9);
    assert!((s.flow_ratio - 0.99).abs() < 1e-9);
    assert!(s.slow_down_for_layer_cooling);
    assert!((s.slow_down_min_speed_mm_s - 20.0).abs() < 1e-9);
    assert_eq!(s.overhang_fan_speed, 100);
    assert_eq!(
        s.overhang_fan_threshold,
        crate::OverhangFanThreshold::ThreeFour
    );
    assert_eq!(s.ironing_fan_speed, -1);
    assert_eq!(s.additional_cooling_fan_speed, 75);
    assert_eq!(s.close_additional_fan_first_x_layers, 1);
    assert_eq!(s.first_x_layer_fan_speed, 0);
    assert!((s.pre_start_fan_time_s - 2.0).abs() < 1e-9);
    assert!(!s.activate_air_filtration);
    assert_eq!(s.temperature_c, 220);
    assert_eq!(s.temperature_initial_layer_c, 220);
    assert_eq!(s.cool_plate.later_c, 35);
    assert_eq!(s.cool_plate.initial_c, 35);
    assert_eq!(s.hot_plate.later_c, 55);
    assert_eq!(s.textured_plate.later_c, 55);
    assert_eq!(s.eng_plate.later_c, 55);
    assert_eq!(s.bed_temperature_c, 35);
    assert_eq!(s.bed_temperature_initial_layer_c, 35);
    s.curr_bed_type = String::from("Textured PEI Plate");
    s.resolve_bed_temps_from_plate();
    assert_eq!(s.bed_temperature_c, 55);
    assert_eq!(s.bed_temperature_initial_layer_c, 55);
    s.curr_bed_type = String::from("High Temp Plate");
    s.resolve_bed_temps_from_plate();
    assert_eq!(s.bed_temperature_c, 55);
}

#[test]
fn h2c_machine_sets_retraction() {
    let Some(paths) = bbl_oracle_paths() else {
        return;
    };
    let mut s = SliceSettings::default();
    overlay_bbl_profile(&mut s, &paths.machine).unwrap();
    assert!((s.retraction_length_mm - 0.8).abs() < 1e-9);
    assert!((s.retraction_speed_mm_s - 30.0).abs() < 1e-9);
    assert!((s.deretraction_speed_mm_s - 30.0).abs() < 1e-9);
    assert!((s.retraction_minimum_travel_mm - 1.0).abs() < 1e-9);
    assert!(s.retract_when_changing_layer);
    assert!(s.wipe);
    assert!((s.wipe_distance_mm - 2.0).abs() < 1e-9);
    assert!(s.retract_before_wipe.abs() < 1e-9);
    assert!((s.z_hop_mm - 0.4).abs() < 1e-9);
    assert_eq!(s.z_hop_type, crate::ZHopType::Auto);
    assert!((s.retract_lift_below_mm - 319.0).abs() < 1e-9);
    assert!(s.auxiliary_fan);
    assert!(!s.support_air_filtration);
    assert!((s.retract_acceleration_mm_s2 - 5000.0).abs() < 1.0);
    assert_eq!(s.gcode_flavor, crate::GCodeFlavor::Marlin);
    assert!((s.machine_limits.acceleration_x_mm_s2 - 20000.0).abs() < 1.0);
    assert!((s.machine_limits.acceleration_y_mm_s2 - 20000.0).abs() < 1.0);
    assert!((s.machine_limits.acceleration_z_mm_s2 - 500.0).abs() < 1.0);
    assert!((s.machine_limits.acceleration_e_mm_s2 - 5000.0).abs() < 1.0);
    assert!((s.machine_limits.acceleration_extruding_mm_s2 - 20000.0).abs() < 1.0);
    assert!((s.machine_limits.speed_x_mm_s - 1000.0).abs() < 1.0);
    assert!((s.machine_limits.speed_y_mm_s - 1000.0).abs() < 1.0);
    assert!((s.machine_limits.speed_z_mm_s - 30.0).abs() < 1.0);
    assert!((s.machine_limits.speed_e_mm_s - 50.0).abs() < 1.0);
    assert!((s.e_jerk_mm_s - 2.5).abs() < 1e-9);
    assert_eq!(
            s.print_machine_envelope().as_deref(),
            Some(
                "M201 X20000 Y20000 Z500 E5000\nM203 X1000 Y1000 Z30 E50\nM204 P20000 R5000 T20000\nM205 X9.00 Y9.00 Z3.00 E2.50\n"
            )
        );
    assert!(s.layer_change_gcode.contains("M73 L{layer_num+1}"));
    assert!(s.layer_change_gcode.contains("M991 S0 P{layer_num}"));
    assert!(s
        .machine_end_gcode
        .contains(";===== machine: H2C end ====="));
    assert!(s
        .machine_start_gcode
        .contains(";===== machine: H2C ========================="));
    assert!(s
        .time_lapse_gcode
        .contains(";===== machine: H2C timelapse ====="));
    assert!(s.time_lapse_gcode.contains("SKIPTYPE: timelapse"));
    assert!((s.extruder_clearance_max_radius_mm - 96.0).abs() < 1e-9);
    assert!(s.printable_area.len() >= 4, "{:?}", s.printable_area);
    assert!(s.bed_size_mm() > 256.0, "H2C bed {}", s.bed_size_mm());
    assert_eq!(s.extruder_printable_areas.len(), 2);
    let (left_only, right_vis) = s.bed_shape().visible_only_rects();
    let left = left_only.expect("H2C left-only strip");
    assert!((left.w - 25.0).abs() < 1.0, "left-only {}", left.w);
    assert!(right_vis.is_none(), "H2C right-only band is ≤ 5 mm");
    assert!(s.farthest_point_timelapse);
    assert_eq!(s.timelapse_type, 0);
    assert!(!s.spiral_mode);
    assert!(!s.enable_wrapping_detection);
    assert!(s.wrapping_detection_gcode.contains("G39"));
    assert!(s.wrapping_detection_gcode.contains("layer_num == 3"));
    assert_eq!(s.filament_map, vec![1]);
    assert_eq!(s.physical_extruder_map, vec![1, 0]);
    assert_eq!(s.physical_extruder_id(0), 1);
    assert_eq!(s.nozzle_diameters_mm, vec![0.4, 0.4]);
    assert_eq!(s.nozzle_count(), 2);
    assert_eq!(s.first_filaments(), vec![-1, 0]);
    assert_eq!(s.first_non_support_filaments(), vec![-1, 0]);
    assert_eq!(s.first_non_support_hotends(), vec![-1, 0]);
    assert!(!s.scan_first_layer);
    assert_eq!(s.printer_structure, "corexy");
    assert_eq!(s.print_sequence, "by layer");
    assert!((s.printable_height_mm - 325.0).abs() < 1e-9);
    assert!(s
        .machine_end_gcode
        .contains("{if long_retraction_when_cut}"));
    assert!(s.long_retraction_when_cut);
    assert!((s.retraction_distance_when_cut - 14.0).abs() < 1e-9);
    assert!(s.bed_bbox_valid);
    assert!((s.bed_min_x).abs() < 1e-9);
    assert!((s.bed_max_x - 325.0).abs() < 1e-9);
    assert!((s.bed_max_y - 320.0).abs() < 1e-9);
    overlay_bbl_profile(&mut s, &paths.filament).unwrap();
    assert!(s.filament_end_gcode.contains("; filament end gcode"));
    assert!(s.filament_start_gcode.contains("; filament start gcode"));
    assert_eq!(s.filament_type, "PLA");
    assert_eq!(s.filament_vendor, "Generic");
    assert_eq!(s.temperature_vitrification_c, 45);
    assert_eq!(s.chamber_temperature_c, 0);
    assert!(s.long_retraction_when_cut);
    assert!(s.long_retraction_when_ec);
    assert!((s.retraction_distance_when_ec - 10.0).abs() < 1e-9);
    assert!((s.retraction_length_mm - 0.4).abs() < 1e-9);
    assert!((s.wipe_distance_mm - 1.0).abs() < 1e-9);
    assert_eq!(s.z_hop_type, crate::ZHopType::Spiral);
    assert_eq!(s.temperature_c, 220);
    assert_eq!(s.temperature_initial_layer_c, 220);
    assert_eq!(s.bed_temperature_c, 35);
    assert_eq!(s.bed_temperature_initial_layer_c, 35);
    assert!(s.farthest_point_timelapse_enabled());
    let baked = SliceSettings::bbl_0_20();
    assert!((baked.retraction_length_mm - 0.4).abs() < 1e-9);
    assert!(baked.wipe);
    assert_eq!(baked.z_hop_type, crate::ZHopType::Spiral);
    assert!(baked.layer_change_gcode.contains("M73 L{layer_num+1}"));
    assert!(baked.auxiliary_fan);
    assert!(baked.bed_bbox_valid);
    assert!((baked.bed_max_x - 325.0).abs() < 1e-9);
    assert_eq!(baked.additional_cooling_fan_speed, 75);
    assert!((baked.outer_wall_acceleration_mm_s2 - 5000.0).abs() < 1.0);
    assert!((baked.travel_short_distance_acceleration_mm_s2 - 250.0).abs() < 1.0);
    assert!((baked.retract_acceleration_mm_s2 - 5000.0).abs() < 1.0);
    assert!((baked.pre_start_fan_time_s - 2.0).abs() < 1e-9);
    assert!((baked.travel_speed_mm_s - 1000.0).abs() < 1e-9);
    assert!((baked.flow_ratio - 0.99).abs() < 1e-9);
}

#[test]
fn start_gcode_context_sets_cpp_export_keys() {
    let s = SliceSettings {
        during_print_exhaust_fan_speed: 70,
        activate_air_filtration: true,
        support_air_filtration: true,
        filament_max_volumetric_speed_mm3_s: 12.0,
        print_speed_mm_s: 200.0,
        ..SliceSettings::default()
    };
    let ctx = s.placeholder_custom_gcode_context(0, 1, 20.0, (0.0, 0.0), (20.0, 20.0));
    assert_eq!(
        crate::expand_placeholders("{first_layer_center_no_wipe_tower[1]}", &ctx),
        "10"
    );
    assert_eq!(
        crate::expand_placeholders("{during_print_exhaust_fan_speed_num}", &ctx),
        "178"
    );
    assert_eq!(
        crate::expand_placeholders(
            "{if activate_air_filtration && support_air_filtration}ON{else}OFF{endif}",
            &ctx
        ),
        "ON"
    );
    assert_eq!(
        crate::expand_placeholders("{print_sequence}", &ctx),
        "by layer"
    );
    assert_eq!(
        crate::expand_placeholders("{printer_structure}", &ctx),
        "undefine"
    );
    assert!((s.outer_wall_volumetric_speed() - 12.0).abs() < 1e-9);
    assert_eq!(
        crate::expand_placeholders("{first_non_support_filaments[0]}", &ctx),
        "0"
    );
    assert_eq!(
        crate::expand_placeholders(
            "{if (first_non_support_filaments[0] != -1)}yes{else}no{endif}",
            &ctx
        ),
        "yes"
    );
}

#[test]
fn h2c_first_non_support_filaments_skip_physical_slot_0() {
    let Some(paths) = bbl_oracle_paths() else {
        return;
    };
    let mut s = SliceSettings::default();
    overlay_bbl_profile(&mut s, &paths.machine).unwrap();
    let ctx = s.placeholder_custom_gcode_context(0, 1, 20.0, (0.0, 0.0), (20.0, 20.0));
    assert_eq!(
        crate::expand_placeholders("{first_non_support_filaments[0]}", &ctx),
        "-1"
    );
    assert_eq!(
        crate::expand_placeholders("{first_non_support_filaments[1]}", &ctx),
        "0"
    );
    assert_eq!(
        crate::expand_placeholders("{first_non_support_hotend[0]}", &ctx),
        "-1"
    );
    assert_eq!(
        crate::expand_placeholders(
            "{if (first_non_support_filaments[0] != -1)}yes{else}no{endif}",
            &ctx
        ),
        "no"
    );
}

#[test]
fn i3_disables_farthest_point_timelapse() {
    let mut s = SliceSettings {
        farthest_point_timelapse: true,
        timelapse_type: 0,
        printer_structure: String::from("corexy"),
        ..SliceSettings::default()
    };
    assert!(s.farthest_point_timelapse_enabled());
    s.printer_structure = String::from("i3");
    assert!(!s.farthest_point_timelapse_enabled());
    s.gcode_flavor = crate::GCodeFlavor::Klipper;
    assert!(s.print_machine_envelope().is_none());
}

#[test]
#[allow(clippy::field_reassign_with_default)]
fn project_settings_json_roundtrip() {
    let mut src = SliceSettings::default();
    src.layer_height_mm = 0.28;
    src.infill_density = 0.15;
    src.fill_multiline = 3;
    src.infill_combination = true;
    src.top_surface_density = 0.4;
    src.bottom_surface_density = 0.6;
    src.wall_loops = 3;
    src.alternate_extra_wall = true;
    src.enable_support = true;
    src.support_filament = 2;
    src.support_interface_filament = 3;
    src.support_on_build_plate_only = true;
    src.max_bridge_length_mm = 10.0;
    src.bridge_no_support = true;
    src.support_remove_small_overhang = false;
    src.support_critical_regions_only = true;
    src.support_interface_loop_pattern = true;
    src.support_base_pattern = crate::SupportBasePattern::Honeycomb;
    src.support_base_pattern_spacing_mm = 1.0;
    src.support_interface_pattern = crate::SupportInterfacePattern::Concentric;
    src.support_interface_spacing_mm = 0.0;
    src.support_interface_bottom_layers = 2;
    src.support_bottom_interface_spacing_mm = 0.2;
    src.support_top_z_distance_mm = 0.4;
    src.support_bottom_z_distance_mm = 0.6;
    src.support_angle_deg = 45.0;
    src.enable_support_ironing = true;
    src.support_ironing_direction_deg = 30.0;
    src.support_ironing_flow = 0.20;
    src.support_ironing_speed_mm_s = 40.0;
    src.support_expansion_mm = 2.0;
    src.tree_support_wall_count = 2;
    src.support_object_first_layer_gap_mm = 1.5;
    src.tree_branch_distance_mm = 3.0;
    src.tree_branch_diameter_angle_deg = 8.0;
    src.interface_shells = true;
    src.precise_outer_wall = true;
    src.symmetric_infill_y_axis = true;
    src.bridge_angle_deg = 90.0;
    src.brim_type = crate::BrimType::NoBrim;
    src.seam_placement_away_from_overhangs = true;
    src.internal_solid_infill_pattern = crate::SurfacePattern::Concentric;
    src.sub_top_surface_pattern = crate::SurfacePattern::Concentric;
    src.monotonic_travel_into_wall = 0.45;
    src.initial_layer_infill_line_width_mm = 0.8;
    src.top_solid_infill_flow_ratio = 0.9;
    src.initial_layer_flow_ratio = 1.1;
    src.print_flow_ratio = 1.2;
    src.thick_bridges = true;
    src.support_type = crate::SupportType::Tree;
    src.ironing_type = crate::IroningType::TopSurfaces;
    src.ironing_direction_deg = 0.0;
    src.temperature_c = 215;
    src.temperature_initial_layer_c = 230;
    src.cool_plate.later_c = 35;
    src.cool_plate.initial_c = 40;
    src.curr_bed_type = String::from("Cool Plate");
    src.enable_prime_tower = true;
    src.filament_count = 8;
    src.wipe_tower_x_mm = 15.0;
    src.wipe_tower_y_mm = 194.264;
    src.prime_tower_width_mm = 35.0;
    src.prime_tower_brim_width_mm = 3.0;
    src.prime_tower_max_speed_mm_s = 80.0;
    src.wipe_tower_no_sparse_layers = true;
    src.detect_thin_wall = true;
    src.fuzzy_skin_noise_type = crate::FuzzySkinNoiseType::Perlin;
    src.fuzzy_skin_mode = crate::FuzzySkinMode::Combined;
    src.fuzzy_skin_scale = 2.0;
    src.fuzzy_skin_octaves = 6;
    src.fuzzy_skin_persistence = 0.4;
    src.seam_slope_type = crate::SeamScarfType::External;
    src.override_filament_scarf_seam_setting = true;
    src.seam_slope_min_length_mm = 8.0;
    src.reduce_crossing_wall = true;
    src.max_travel_detour_distance = 50.0;
    src.max_travel_detour_is_percent = true;
    src.avoid_crossing_wall_includes_support = true;
    let json = crate::project_settings_json(&src).unwrap();
    assert!(json.contains("\"from\": \"project\""));
    let loaded = crate::settings_from_json(&json).unwrap();
    assert!((loaded.layer_height_mm - 0.28).abs() < 1e-9);
    assert!((loaded.infill_density - 0.15).abs() < 1e-9);
    assert_eq!(loaded.fill_multiline, 3);
    assert!(loaded.infill_combination);
    assert!((loaded.top_surface_density - 0.4).abs() < 1e-9);
    assert!((loaded.bottom_surface_density - 0.6).abs() < 1e-9);
    assert_eq!(loaded.wall_loops, 3);
    assert!(loaded.alternate_extra_wall);
    assert!(loaded.enable_support);
    assert_eq!(loaded.support_filament, 2);
    assert_eq!(loaded.support_interface_filament, 3);
    assert!(loaded.support_on_build_plate_only);
    assert!((loaded.max_bridge_length_mm - 10.0).abs() < 1e-9);
    assert!(loaded.bridge_no_support);
    assert!(!loaded.support_remove_small_overhang);
    assert!(loaded.support_critical_regions_only);
    assert!(loaded.support_interface_loop_pattern);
    assert_eq!(
        loaded.support_base_pattern,
        crate::SupportBasePattern::Honeycomb
    );
    assert!((loaded.support_base_pattern_spacing_mm - 1.0).abs() < 1e-9);
    assert_eq!(
        loaded.support_interface_pattern,
        crate::SupportInterfacePattern::Concentric
    );
    assert!(loaded.support_interface_spacing_mm.abs() < 1e-9);
    assert_eq!(loaded.support_interface_bottom_layers, 2);
    assert!((loaded.support_bottom_interface_spacing_mm - 0.2).abs() < 1e-9);
    assert!((loaded.support_top_z_distance_mm - 0.4).abs() < 1e-9);
    assert!((loaded.support_bottom_z_distance_mm - 0.6).abs() < 1e-9);
    assert!((loaded.support_angle_deg - 45.0).abs() < 1e-9);
    assert!(loaded.enable_support_ironing);
    assert!((loaded.support_ironing_direction_deg - 30.0).abs() < 1e-9);
    assert!((loaded.support_ironing_flow - 0.20).abs() < 1e-9);
    assert!((loaded.support_ironing_speed_mm_s - 40.0).abs() < 1e-9);
    assert!((loaded.support_expansion_mm - 2.0).abs() < 1e-9);
    assert_eq!(loaded.tree_support_wall_count, 2);
    assert!((loaded.support_object_first_layer_gap_mm - 1.5).abs() < 1e-9);
    assert!((loaded.tree_branch_distance_mm - 3.0).abs() < 1e-9);
    assert!((loaded.tree_branch_diameter_angle_deg - 8.0).abs() < 1e-9);
    assert!(loaded.interface_shells);
    assert!(loaded.precise_outer_wall);
    assert!(loaded.symmetric_infill_y_axis);
    assert!((loaded.bridge_angle_deg - 90.0).abs() < 1e-9);
    assert_eq!(loaded.brim_type, crate::BrimType::NoBrim);
    assert!(loaded.seam_placement_away_from_overhangs);
    assert_eq!(
        loaded.internal_solid_infill_pattern,
        crate::SurfacePattern::Concentric
    );
    assert_eq!(
        loaded.sub_top_surface_pattern,
        crate::SurfacePattern::Concentric
    );
    assert!((loaded.monotonic_travel_into_wall - 0.45).abs() < 1e-9);
    assert!((loaded.initial_layer_infill_line_width_mm - 0.8).abs() < 1e-9);
    assert!((loaded.top_solid_infill_flow_ratio - 0.9).abs() < 1e-9);
    assert!((loaded.initial_layer_flow_ratio - 1.1).abs() < 1e-9);
    assert!((loaded.print_flow_ratio - 1.2).abs() < 1e-9);
    assert!(loaded.thick_bridges);
    assert_eq!(loaded.support_type, crate::SupportType::Tree);
    assert_eq!(loaded.ironing_type, crate::IroningType::TopSurfaces);
    assert!(loaded.ironing_direction_deg.abs() < 1e-9);
    assert_eq!(loaded.temperature_c, 215);
    assert_eq!(loaded.temperature_initial_layer_c, 230);
    assert_eq!(loaded.cool_plate.later_c, 35);
    assert_eq!(loaded.cool_plate.initial_c, 40);
    assert_eq!(loaded.bed_temperature_c, 35);
    assert_eq!(loaded.bed_temperature_initial_layer_c, 40);
    assert!((loaded.default_acceleration_mm_s2 - 10000.0).abs() < 1e-9);
    assert!((loaded.filament_density_g_cm3 - 1.24).abs() < 1e-9);
    assert!(loaded.small_perimeter_speed_is_percent);
    assert!((loaded.small_perimeter_speed - 50.0).abs() < 1e-9);
    assert_eq!(loaded.fan_min_speed, 20);
    assert!(!loaded.reduce_fan_stop_start_freq);
    assert!(!loaded.slow_down_for_layer_cooling);
    assert!(!loaded.no_slow_down_for_cooling_on_outwalls);
    assert!((loaded.flow_ratio - 1.0).abs() < 1e-9);
    assert_eq!(loaded.enable_prime_tower, src.enable_prime_tower);
    assert!((loaded.wipe_tower_x_mm - src.wipe_tower_x_mm).abs() < 1e-9);
    assert!((loaded.prime_tower_width_mm - src.prime_tower_width_mm).abs() < 1e-9);
    assert!((loaded.prime_tower_max_speed_mm_s - 80.0).abs() < 1e-9);
    assert!(loaded.wipe_tower_no_sparse_layers);
    assert!(loaded.detect_thin_wall);
    assert_eq!(
        loaded.fuzzy_skin_noise_type,
        crate::FuzzySkinNoiseType::Perlin
    );
    assert_eq!(loaded.fuzzy_skin_mode, crate::FuzzySkinMode::Combined);
    assert!((loaded.fuzzy_skin_scale - 2.0).abs() < 1e-9);
    assert_eq!(loaded.fuzzy_skin_octaves, 6);
    assert!((loaded.fuzzy_skin_persistence - 0.4).abs() < 1e-9);
    assert_eq!(loaded.seam_slope_type, crate::SeamScarfType::External);
    assert!(loaded.override_filament_scarf_seam_setting);
    assert!((loaded.seam_slope_min_length_mm - 8.0).abs() < 1e-9);
    assert_eq!(
        loaded.effective_seam_slope_type(),
        crate::SeamScarfType::External
    );
    assert!(loaded.reduce_crossing_wall);
    assert!(loaded.max_travel_detour_is_percent);
    assert!((loaded.max_travel_detour_distance - 50.0).abs() < 1e-9);
    assert!(loaded.avoid_crossing_wall_includes_support);
    assert_eq!(loaded.filament_count, src.filament_count);
    assert!(!loaded.enable_arc_fitting);
    src.enable_arc_fitting = true;
    src.resolution_mm = 0.012;
    src.wall_sequence = crate::WallSequence::OuterInner;
    src.is_infill_first = true;
    src.skirt_height = 4;
    src.draft_shield = crate::DraftShield::Enabled;
    src.ooze_prevention = true;
    src.reduce_infill_retraction_mode = crate::ReduceInfillRetractionMode::Enabled;
    src.filament_metal_stickiness = crate::FilamentMetalStickiness::High;
    let json = crate::project_settings_json(&src).unwrap();
    let loaded = crate::settings_from_json(&json).unwrap();
    assert!(loaded.enable_arc_fitting);
    assert!((loaded.resolution_mm - 0.012).abs() < 1e-9);
    assert_eq!(loaded.wall_sequence, crate::WallSequence::OuterInner);
    assert!(loaded.is_infill_first);
    assert_eq!(loaded.skirt_height, 4);
    assert_eq!(loaded.draft_shield, crate::DraftShield::Enabled);
    assert!(loaded.ooze_prevention);
    assert_eq!(
        loaded.reduce_infill_retraction_mode,
        crate::ReduceInfillRetractionMode::Enabled
    );
    assert_eq!(
        loaded.filament_metal_stickiness,
        crate::FilamentMetalStickiness::High
    );
}

#[test]
fn config_block_gcode_emits_understood_keys() {
    let src = SliceSettings {
        wall_loops: 3,
        layer_height_mm: 0.2,
        machine_start_gcode: "{if 1}G28{endif}\nnext".into(),
        ..SliceSettings::default()
    };
    let block = crate::config_block_gcode(&src).unwrap();
    assert!(block.starts_with("; CONFIG_BLOCK_START\n"));
    assert!(block.contains("; CONFIG_BLOCK_END\n"));
    assert!(block.contains("; wall_loops = 3\n"));
    assert!(block.contains("; layer_height = 0.2\n"));
    assert!(
        block.contains("; machine_start_gcode = {if 1}G28{endif}\\nnext"),
        "{block}"
    );
    assert_eq!(
        block
            .lines()
            .filter(|l| l.starts_with("; machine_start_gcode = "))
            .count(),
        1
    );
    assert!(block.lines().all(|l| l.starts_with(';')));
    assert!(!block.contains("\n; version = "));
}

#[test]
fn region_overrides_skip_object_keys() {
    let mut s = SliceSettings::default();
    let mut pairs = BTreeMap::new();
    pairs.insert("sparse_infill_density".into(), "100%".into());
    pairs.insert("fill_multiline".into(), "4".into());
    pairs.insert("infill_combination".into(), "1".into());
    pairs.insert("wall_loops".into(), "6".into());
    pairs.insert("alternate_extra_wall".into(), "1".into());
    pairs.insert("extruder".into(), "3".into());
    pairs.insert("layer_height".into(), "0.08".into());
    pairs.insert("enable_support".into(), "1".into());
    pairs.insert("support_filament".into(), "2".into());
    pairs.insert("support_interface_filament".into(), "3".into());
    pairs.insert("support_on_build_plate_only".into(), "1".into());
    pairs.insert("max_bridge_length".into(), "10".into());
    pairs.insert("bridge_no_support".into(), "1".into());
    pairs.insert("support_remove_small_overhang".into(), "0".into());
    pairs.insert("support_critical_regions_only".into(), "1".into());
    pairs.insert("support_interface_loop_pattern".into(), "1".into());
    pairs.insert("support_base_pattern".into(), "honeycomb".into());
    pairs.insert("support_base_pattern_spacing".into(), "1".into());
    pairs.insert("support_interface_pattern".into(), "concentric".into());
    pairs.insert("support_interface_spacing".into(), "0".into());
    pairs.insert("support_interface_bottom_layers".into(), "2".into());
    pairs.insert("support_bottom_interface_spacing".into(), "0.2".into());
    pairs.insert("support_top_z_distance".into(), "0.4".into());
    pairs.insert("support_bottom_z_distance".into(), "0.6".into());
    pairs.insert("support_angle".into(), "45".into());
    pairs.insert("enable_support_ironing".into(), "1".into());
    pairs.insert("support_ironing_direction".into(), "30".into());
    pairs.insert("support_ironing_flow".into(), "20%".into());
    pairs.insert("support_ironing_speed".into(), "40".into());
    pairs.insert("support_expansion".into(), "2".into());
    pairs.insert("tree_support_wall_count".into(), "2".into());
    pairs.insert("support_object_first_layer_gap".into(), "1.5".into());
    pairs.insert("tree_support_branch_distance".into(), "3".into());
    pairs.insert("tree_support_branch_diameter_angle".into(), "8".into());
    pairs.insert("interface_shells".into(), "1".into());
    pairs.insert("precise_outer_wall".into(), "1".into());
    pairs.insert("symmetric_infill_y_axis".into(), "1".into());
    pairs.insert("bridge_angle".into(), "90".into());
    pairs.insert("brim_type".into(), "no_brim".into());
    pairs.insert("seam_placement_away_from_overhangs".into(), "1".into());
    pairs.insert("internal_solid_infill_pattern".into(), "concentric".into());
    pairs.insert("sub_top_surface_pattern".into(), "concentric".into());
    pairs.insert("monotonic_travel_into_wall".into(), "45.0".into());
    pairs.insert("initial_layer_infill_line_width".into(), "0.8".into());
    pairs.insert("top_solid_infill_flow_ratio".into(), "0.9".into());
    pairs.insert("initial_layer_flow_ratio".into(), "1.1".into());
    pairs.insert("print_flow_ratio".into(), "1.2".into());
    pairs.insert("thick_bridges".into(), "1".into());
    pairs.insert("ooze_prevention".into(), "1".into());
    pairs.insert("ironing_direction".into(), "0".into());
    pairs.insert("detect_thin_wall".into(), "1".into());
    pairs.insert("fuzzy_skin_noise_type".into(), "perlin".into());
    pairs.insert("fuzzy_skin_mode".into(), "combined".into());
    pairs.insert("fuzzy_skin_scale".into(), "2".into());
    pairs.insert("fuzzy_skin_octaves".into(), "6".into());
    pairs.insert("fuzzy_skin_persistence".into(), "0.4".into());
    pairs.insert("seam_slope_type".into(), "external".into());
    pairs.insert("override_filament_scarf_seam_setting".into(), "1".into());
    pairs.insert("seam_slope_min_length".into(), "8".into());
    pairs.insert("filament_scarf_seam_type".into(), "all".into());
    pairs.insert("wipe_tower_no_sparse_layers".into(), "1".into());
    pairs.insert("reduce_crossing_wall".into(), "1".into());
    pairs.insert("max_travel_detour_distance".into(), "50%".into());
    pairs.insert("avoid_crossing_wall_includes_support".into(), "1".into());
    apply_config_pairs(&mut s, &pairs, true);
    assert!((s.infill_density - 1.0).abs() < 1e-9);
    assert_eq!(s.fill_multiline, 4);
    assert!(s.infill_combination);
    assert_eq!(s.wall_loops, 6);
    assert!(s.alternate_extra_wall);
    assert_eq!(s.wall_filament, 3);
    assert_eq!(s.sparse_infill_filament, 3);
    assert_eq!(s.solid_infill_filament, 3);
    assert!((s.layer_height_mm - 0.2).abs() < 1e-9);
    assert!(!s.enable_support);
    assert_eq!(s.support_filament, 0);
    assert_eq!(s.support_interface_filament, 0);
    assert!(!s.support_on_build_plate_only);
    assert!(s.max_bridge_length_mm.abs() < 1e-9);
    assert!(!s.bridge_no_support);
    assert!(s.support_remove_small_overhang);
    assert!(!s.support_critical_regions_only);
    assert!(!s.support_interface_loop_pattern);
    assert_eq!(s.support_base_pattern, crate::SupportBasePattern::Default);
    assert!((s.support_base_pattern_spacing_mm - 2.5).abs() < 1e-9);
    assert_eq!(
        s.support_interface_pattern,
        crate::SupportInterfacePattern::Auto
    );
    assert!((s.support_interface_spacing_mm - 0.5).abs() < 1e-9);
    assert_eq!(s.support_interface_bottom_layers, 0);
    assert!((s.support_bottom_interface_spacing_mm - 0.5).abs() < 1e-9);
    assert!((s.support_top_z_distance_mm - 0.2).abs() < 1e-9);
    assert!((s.support_bottom_z_distance_mm - 0.2).abs() < 1e-9);
    assert!(s.support_angle_deg.abs() < 1e-9);
    assert!(!s.enable_support_ironing);
    assert!(s.support_ironing_direction_deg.abs() < 1e-9);
    assert!((s.support_ironing_flow - 0.10).abs() < 1e-9);
    assert!((s.support_ironing_speed_mm_s - 20.0).abs() < 1e-9);
    assert!(s.support_expansion_mm.abs() < 1e-9);
    assert_eq!(s.tree_support_wall_count, -1);
    assert!((s.support_object_first_layer_gap_mm - 0.2).abs() < 1e-9);
    assert!((s.tree_branch_distance_mm - 5.0).abs() < 1e-9);
    assert!((s.tree_branch_diameter_angle_deg - 5.0).abs() < 1e-9);
    assert!(!s.interface_shells);
    assert!(s.precise_outer_wall);
    assert!(s.symmetric_infill_y_axis);
    assert!((s.bridge_angle_deg - 90.0).abs() < 1e-9);
    assert_eq!(s.brim_type, crate::BrimType::AutoBrim);
    assert!(!s.seam_placement_away_from_overhangs);
    assert_eq!(
        s.internal_solid_infill_pattern,
        crate::SurfacePattern::Concentric
    );
    assert_eq!(s.sub_top_surface_pattern, crate::SurfacePattern::Concentric);
    assert!((s.monotonic_travel_into_wall - 0.45).abs() < 1e-9);
    assert!(s.initial_layer_infill_line_width_mm.abs() < 1e-9);
    assert!((s.top_solid_infill_flow_ratio - 0.9).abs() < 1e-9);
    assert!((s.initial_layer_flow_ratio - 1.1).abs() < 1e-9);
    assert!((s.print_flow_ratio - 1.2).abs() < 1e-9);
    assert!(!s.thick_bridges);
    assert!(!s.ooze_prevention);
    assert!(s.ironing_direction_deg.abs() < 1e-9);
    assert!(s.detect_thin_wall);
    assert_eq!(s.fuzzy_skin_noise_type, crate::FuzzySkinNoiseType::Perlin);
    assert_eq!(s.fuzzy_skin_mode, crate::FuzzySkinMode::Combined);
    assert!((s.fuzzy_skin_scale - 2.0).abs() < 1e-9);
    assert_eq!(s.fuzzy_skin_octaves, 6);
    assert!((s.fuzzy_skin_persistence - 0.4).abs() < 1e-9);
    assert_eq!(s.seam_slope_type, crate::SeamScarfType::External);
    assert!(s.override_filament_scarf_seam_setting);
    assert!((s.seam_slope_min_length_mm - 8.0).abs() < 1e-9);
    assert_eq!(s.filament_scarf_seam_type, crate::SeamScarfType::None);
    assert_eq!(
        s.effective_seam_slope_type(),
        crate::SeamScarfType::External
    );
    assert!(!s.wipe_tower_no_sparse_layers);
    assert!(!s.reduce_crossing_wall);
    assert!(s.max_travel_detour_distance.abs() < 1e-9);
    assert!(!s.avoid_crossing_wall_includes_support);
    apply_config_pairs(&mut s, &pairs, false);
    assert!((s.layer_height_mm - 0.08).abs() < 1e-9);
    assert!(s.enable_support);
    assert_eq!(s.support_filament, 2);
    assert_eq!(s.support_interface_filament, 3);
    assert!(s.support_on_build_plate_only);
    assert!((s.max_bridge_length_mm - 10.0).abs() < 1e-9);
    assert!(s.bridge_no_support);
    assert!(!s.support_remove_small_overhang);
    assert!(s.support_critical_regions_only);
    assert!(s.support_interface_loop_pattern);
    assert_eq!(s.support_base_pattern, crate::SupportBasePattern::Honeycomb);
    assert!((s.support_base_pattern_spacing_mm - 1.0).abs() < 1e-9);
    assert_eq!(
        s.support_interface_pattern,
        crate::SupportInterfacePattern::Concentric
    );
    assert!(s.support_interface_spacing_mm.abs() < 1e-9);
    assert_eq!(s.support_interface_bottom_layers, 2);
    assert!((s.support_bottom_interface_spacing_mm - 0.2).abs() < 1e-9);
    assert!((s.support_top_z_distance_mm - 0.4).abs() < 1e-9);
    assert!((s.support_bottom_z_distance_mm - 0.6).abs() < 1e-9);
    assert!((s.support_angle_deg - 45.0).abs() < 1e-9);
    assert!(s.enable_support_ironing);
    assert!((s.support_ironing_direction_deg - 30.0).abs() < 1e-9);
    assert!((s.support_ironing_flow - 0.20).abs() < 1e-9);
    assert!((s.support_ironing_speed_mm_s - 40.0).abs() < 1e-9);
    assert!((s.support_expansion_mm - 2.0).abs() < 1e-9);
    assert_eq!(s.tree_support_wall_count, 2);
    assert!((s.support_object_first_layer_gap_mm - 1.5).abs() < 1e-9);
    assert!((s.tree_branch_distance_mm - 3.0).abs() < 1e-9);
    assert!((s.tree_branch_diameter_angle_deg - 8.0).abs() < 1e-9);
    assert!(s.interface_shells);
    assert!(s.precise_outer_wall);
    assert!(s.symmetric_infill_y_axis);
    assert!((s.bridge_angle_deg - 90.0).abs() < 1e-9);
    assert_eq!(s.brim_type, crate::BrimType::NoBrim);
    assert!(s.seam_placement_away_from_overhangs);
    assert_eq!(
        s.internal_solid_infill_pattern,
        crate::SurfacePattern::Concentric
    );
    assert_eq!(s.sub_top_surface_pattern, crate::SurfacePattern::Concentric);
    assert!((s.initial_layer_infill_line_width_mm - 0.8).abs() < 1e-9);
    assert!(s.thick_bridges);
    assert!(s.ooze_prevention);
    assert!(s.detect_thin_wall);
    assert_eq!(s.fuzzy_skin_noise_type, crate::FuzzySkinNoiseType::Perlin);
    assert_eq!(s.fuzzy_skin_mode, crate::FuzzySkinMode::Combined);
    assert!((s.fuzzy_skin_scale - 2.0).abs() < 1e-9);
    assert_eq!(s.fuzzy_skin_octaves, 6);
    assert!((s.fuzzy_skin_persistence - 0.4).abs() < 1e-9);
    assert_eq!(s.seam_slope_type, crate::SeamScarfType::External);
    assert!(s.override_filament_scarf_seam_setting);
    assert!((s.seam_slope_min_length_mm - 8.0).abs() < 1e-9);
    assert_eq!(s.filament_scarf_seam_type, crate::SeamScarfType::All);
    assert!(s.wipe_tower_no_sparse_layers);
    assert!(s.reduce_crossing_wall);
    assert!(s.max_travel_detour_is_percent);
    assert!((s.max_travel_detour_distance - 50.0).abs() < 1e-9);
    assert!(s.avoid_crossing_wall_includes_support);
}

#[test]
fn has_wipe_tower_matches_cpp() {
    let mut s = SliceSettings {
        enable_prime_tower: true,
        ..SliceSettings::default()
    };
    assert!(!s.has_wipe_tower(), "one filament, traditional timelapse");
    s.filament_count = 8;
    assert!(s.has_wipe_tower());
    s.spiral_mode = true;
    assert!(!s.has_wipe_tower());
    s.spiral_mode = false;
    s.filament_count = 1;
    s.timelapse_type = 1;
    assert!(s.has_wipe_tower(), "smooth timelapse keeps the tower");
    s.enable_prime_tower = false;
    assert!(!s.has_wipe_tower());
}

#[test]
fn wipe_tower_skips_sparse_layers_matches_cpp() {
    let mut s = SliceSettings {
        wipe_tower_no_sparse_layers: true,
        ..SliceSettings::default()
    };
    assert!(s.wipe_tower_skips_sparse_layers());
    s.timelapse_type = 1;
    assert!(
        !s.wipe_tower_skips_sparse_layers(),
        "smooth timelapse keeps sparse layers"
    );
    s.timelapse_type = 0;
    s.enable_wrapping_detection = true;
    assert!(
        !s.wipe_tower_skips_sparse_layers(),
        "wrapping detection keeps sparse layers"
    );
}

#[test]
fn has_infinite_skirt_matches_cpp() {
    let mut s = SliceSettings::default();
    assert!(!s.has_infinite_skirt());
    s.draft_shield = crate::DraftShield::Enabled;
    assert!(s.has_infinite_skirt());
    s.skirt_loops = 0;
    assert!(!s.has_infinite_skirt(), "enabled shield still needs loops");
    s.draft_shield = crate::DraftShield::Disabled;
    s.skirt_loops = 2;
    s.ooze_prevention = true;
    assert!(
        !s.has_infinite_skirt(),
        "single extruder does not raise the skirt"
    );
    s.filament_count = 2;
    assert!(s.has_infinite_skirt());
    s.ooze_prevention = false;
    assert!(!s.has_infinite_skirt());
}

#[test]
fn wall_loops_for_layer_matches_cpp() {
    let mut s = SliceSettings {
        wall_loops: 2,
        ..SliceSettings::default()
    };
    assert_eq!(s.wall_loops_for_layer(0), 2);
    assert_eq!(s.wall_loops_for_layer(1), 2);
    s.alternate_extra_wall = true;
    assert_eq!(s.wall_loops_for_layer(0), 2);
    assert_eq!(s.wall_loops_for_layer(1), 3);
    assert_eq!(s.wall_loops_for_layer(2), 2);
    s.spiral_mode = true;
    assert_eq!(s.wall_loops_for_layer(1), 2);
}

#[test]
fn max_travel_detour_limit_matches_cpp() {
    let mut s = SliceSettings::default();
    assert!(
        s.max_travel_detour_limit_mm(10.0).is_infinite(),
        "0 disables the C++ cap"
    );
    s.max_travel_detour_distance = 5.0;
    assert!((s.max_travel_detour_limit_mm(10.0) - 5.0).abs() < 1e-9);
    s.max_travel_detour_is_percent = true;
    s.max_travel_detour_distance = 50.0;
    assert!((s.max_travel_detour_limit_mm(10.0) - 5.0).abs() < 1e-9);
}

#[test]
fn lists_bbl_profile_trees() {
    if bbl_resources_dir().is_none() {
        return;
    }
    let process = list_bbl_profiles(BblProfileKind::Process);
    let filament = list_bbl_profiles(BblProfileKind::Filament);
    let machine = list_bbl_profiles(BblProfileKind::Machine);
    assert!(
        !process.is_empty() && !filament.is_empty() && !machine.is_empty(),
        "process {} filament {} machine {}",
        process.len(),
        filament.len(),
        machine.len()
    );
    assert!(process.iter().any(|p| p.name.contains("0.20mm")));
}

#[test]
fn instantiated_filaments_drop_bases() {
    if bbl_resources_dir().is_none() {
        return;
    }
    let all = list_bbl_profiles(BblProfileKind::Filament);
    let inst = list_instantiated_bbl_profiles(BblProfileKind::Filament);
    assert!(
        inst.len() < all.len(),
        "instantiation filter should drop bases ({} vs {})",
        inst.len(),
        all.len()
    );
    assert!(
        inst.iter().any(|p| p.name == "Generic PLA"),
        "Generic PLA is instantiation true"
    );
    assert!(
        !inst.iter().any(|p| p.name == "Generic PLA @base"),
        "bases stay out of the picker"
    );
    assert!(
        !inst.iter().any(|p| p.name.starts_with("fdm_filament_")),
        "fdm_filament_* bases are not instantiated"
    );
    assert!(inst.iter().all(|p| json_instantiation_enabled(&p.path)));
}

#[test]
fn user_filament_json_roundtrip() {
    let dir = std::env::temp_dir().join(format!("bambu-rs-user-filament-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let value = serde_json::json!({
        "type": "filament",
        "name": "My PLA",
        "from": "User",
        "inherits": "Generic PLA",
        "instantiation": "true",
        "filament_colour": "#00FF00FF",
        "nozzle_temperature": ["210"]
    });
    let path = save_user_filament(&dir, "My PLA", &value).unwrap();
    assert!(path.is_file());
    let listed = list_filament_json_dir(&dir);
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].name, "My PLA");
    overlay_bbl_profile(&mut SliceSettings::default(), &path).unwrap();
    let mut loaded = SliceSettings::default();
    overlay_bbl_profile(&mut loaded, &path).unwrap();
    assert_eq!(loaded.filament_colour, "#00FF00FF");
    assert_eq!(loaded.temperature_c, 210);
    delete_user_filament(&dir, "My PLA").unwrap();
    assert!(list_filament_json_dir(&dir).is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn filament_colour_parse_and_default() {
    assert_eq!(normalize_filament_colour(""), "");
    assert_eq!(normalize_filament_colour("#fff"), "#FFFFFFFF");
    assert_eq!(normalize_filament_colour("00FF00"), "#00FF00FF");
    assert_eq!(normalize_filament_colour("#12345678"), "#12345678");
    assert_eq!(normalize_filament_colour("nope"), "#FFFFFFFF");
    let s = settings_from_json(r##"{"filament_colour":["#0f0"]}"##).unwrap();
    assert_eq!(s.filament_colour, "#00FF00FF");
    let empty = SliceSettings::default();
    assert!(empty.filament_colour.is_empty());
    let baked = project_settings_json(&empty).unwrap();
    assert!(
        !baked.contains("filament_colour"),
        "empty colour must not grow cube CONFIG_BLOCK"
    );
    let coloured = SliceSettings {
        filament_colour: String::from("#FF0000FF"),
        ..SliceSettings::default()
    };
    let with = project_settings_json(&coloured).unwrap();
    assert!(with.contains("filament_colour"));
}

#[test]
fn clone_filament_as_user_writes_from_user() {
    let Some(paths) = bbl_oracle_paths() else {
        return;
    };
    let dir = std::env::temp_dir().join(format!("bambu-rs-clone-filament-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let path = clone_filament_as_user(&paths.filament, &dir, "Kitchen PLA").unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    let v: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(v["from"], "User");
    assert_eq!(v["name"], "Kitchen PLA");
    assert_eq!(v["instantiation"], "true");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn tab_filament_keys_parse_and_skip_cube_emit() {
    let empty = SliceSettings::default();
    let baked = project_settings_json(&empty).unwrap();
    for key in [
        "filament_soluble",
        "enable_pressure_advance",
        "pressure_advance",
        "filament_notes",
        "filament_map_mode",
        "filament_id",
        "filament_flush_temp",
        "filament_ramming_volumetric_speed",
        "filament_ramming_travel_time",
        "filament_pre_cooling_temperature",
    ] {
        assert!(
            !baked.contains(key),
            "{key} must not grow default CONFIG_BLOCK"
        );
    }
    let s = settings_from_json(
        r#"{"filament_soluble":"1","enable_pressure_advance":"true","pressure_advance":"0.04","filament_notes":"kitchen","filament_id":"GFA00","filament_map_mode":"Manual","nozzle_temperature_range_low":"190","filament_ramming_volumetric_speed":"12","filament_ramming_travel_time":"0.4","filament_pre_cooling_temperature":"180"}"#,
    )
    .unwrap();
    assert!(s.filament_soluble);
    assert!(s.enable_pressure_advance);
    assert!((s.pressure_advance - 0.04).abs() < 1e-9);
    assert_eq!(s.filament_notes, "kitchen");
    assert_eq!(s.filament_id, "GFA00");
    assert_eq!(s.filament_map_mode, crate::FilamentMapMode::Manual);
    assert_eq!(s.nozzle_temperature_range_low, 190);
    assert!((s.filament_ramming_volumetric_speed - 12.0).abs() < 1e-9);
    assert!((s.filament_ramming_travel_time - 0.4).abs() < 1e-9);
    assert_eq!(s.filament_pre_cooling_temperature, 180);
    let with = project_settings_json(&s).unwrap();
    assert!(with.contains("pressure_advance"));
    assert!(with.contains("filament_map_mode"));
    assert!(with.contains("filament_ramming_volumetric_speed"));
}

#[test]
fn ams_tray_info_idx_resolves_bambu_pla_basic() {
    if bbl_resources_dir().is_none() {
        return;
    }
    let profiles = list_instantiated_bbl_profiles(BblProfileKind::Filament);
    let hit = resolve_ams_filament("GFA00", "PLA", &profiles).expect("GFA00");
    assert!(
        hit.name.contains("PLA Basic") || profile_filament_id(&hit.path) == "GFA00",
        "{}",
        hit.name
    );
    let generic = resolve_ams_filament("", "PLA", &profiles).expect("Generic PLA");
    assert!(generic.name.starts_with("Generic PLA"));
}

#[test]
fn discover_studio_presets_filters_bases_and_resolves_user_inheritance() {
    let dir = std::env::temp_dir().join(format!(
        "elysian_studio_presets_test_{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    let sys_fil = dir.join("system/BBL/filament");
    let usr_fil = dir.join("user/12345/filament");
    std::fs::create_dir_all(&sys_fil).unwrap();
    std::fs::create_dir_all(&usr_fil).unwrap();

    // Abstract base (`instantiation: "false"`) must be excluded from dropdown list
    // while still participating in `inherits`.
    std::fs::write(
        sys_fil.join("fdm_filament_common.json"),
        r#"{"name":"fdm_filament_common","type":"filament","instantiation":"false","nozzle_temperature":["215"]}"#,
    )
    .unwrap();
    std::fs::write(
        sys_fil.join("Generic PLA @BBL H2C 0.4 nozzle.json"),
        r#"{"name":"Generic PLA @BBL H2C 0.4 nozzle","type":"filament","instantiation":"true","inherits":"fdm_filament_common","filament_type":["PLA"]}"#,
    )
    .unwrap();
    // User preset omits `instantiation` and inherits from system directory.
    std::fs::write(
        usr_fil.join("My Custom PLA.json"),
        r#"{"name":"My Custom PLA","type":"filament","from":"User","inherits":"Generic PLA @BBL H2C 0.4 nozzle","pressure_advance":["0.032"],"enable_pressure_advance":["1"]}"#,
    )
    .unwrap();

    let discovered = discover_studio_presets_in(&dir);
    let names: Vec<&str> = discovered
        .filaments
        .iter()
        .map(|e| e.name.as_str())
        .collect();
    assert!(!names.contains(&"fdm_filament_common"));
    assert!(names.contains(&"Generic PLA @BBL H2C 0.4 nozzle"));
    assert!(names.contains(&"My Custom PLA"));

    let mut s = SliceSettings::default();
    overlay_bbl_profile(&mut s, usr_fil.join("My Custom PLA.json")).unwrap();
    assert_eq!(s.temperature_c, 215);
    assert_eq!(s.filament_type, "PLA");
    assert!(s.enable_pressure_advance);
    assert!((s.pressure_advance - 0.032).abs() < 1e-9);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn read_bambu_studio_bootstrap_parses_presets_colors_recents_and_theme() {
    let path = std::env::temp_dir().join(format!(
        "elysian_bs_bootstrap_test_{}.conf",
        std::process::id()
    ));
    std::fs::write(
        &path,
        r##"{
            "app": { "dark_color_mode": "1" },
            "presets": {
                "machine": "Bambu Lab H2C 0.4 nozzle",
                "process": "0.20mm Standard @BBL H2C",
                "filaments": ["Generic PLA @BBL H2C 0.4 nozzle", "Generic PETG @BBL H2C 0.4 nozzle"],
                "filament_colors": "#FFFFFF,#FF0000"
            },
            "recent_projects": {
                "002": "/tmp/second.3mf",
                "001": "/tmp/first.3mf"
            }
        }"##,
    )
    .unwrap();
    let boot = read_bambu_studio_bootstrap_from(&path).expect("bootstrap");
    assert_eq!(boot.machine.as_deref(), Some("Bambu Lab H2C 0.4 nozzle"));
    assert_eq!(boot.process.as_deref(), Some("0.20mm Standard @BBL H2C"));
    assert_eq!(boot.filaments.len(), 2);
    assert_eq!(boot.filament_colors, vec!["#FFFFFF", "#FF0000"]);
    assert_eq!(
        boot.recent_projects,
        vec![
            PathBuf::from("/tmp/first.3mf"),
            PathBuf::from("/tmp/second.3mf")
        ]
    );
    assert_eq!(boot.dark_mode, Some(true));
    let _ = std::fs::remove_file(&path);
}

#[test]
fn tool_command_initial_extruder_and_change_filament_gcode_parity() {
    // Single-nozzle AMS: all 8 filaments map to physical nozzle 1, yet logical
    // Bambu T commands must stay 0-based T0..T7!
    let mut s = SliceSettings {
        filament_map: vec![1; 8],
        ..SliceSettings::default()
    };
    for f in 1..=8 {
        assert_eq!(s.tool_command_for_filament(f), f - 1);
    }

    s.wall_filament = 1;
    let ctx = s.placeholder_custom_gcode_context(0, 10, 2.0, (0.0, 0.0), (20.0, 20.0));
    let expanded =
        crate::expand_placeholders("M620 S[initial_extruder]A\nT[initial_extruder]", &ctx);
    assert_eq!(expanded, "M620 S0A\nT0");
    assert!(!expanded.contains("[initial_extruder]"));

    let s2 = settings_from_json(r#"{"change_filament_gcode":"M620 S[next_extruder]A\nT[next_extruder]\nM621 S[next_extruder]A"}"#).unwrap();
    assert!(s2.change_filament_gcode.contains("M620 S[next_extruder]A"));
    let json = project_settings_json(&s2).unwrap();
    assert!(json.contains("change_filament_gcode"));

    if let Some(paths) = bbl_oracle_paths() {
        let mut h2c = SliceSettings::default();
        overlay_bbl_profile(&mut h2c, &paths.machine).unwrap();
        assert!(
            h2c.change_filament_gcode.contains("M620"),
            "H2C machine profile should load change_filament_gcode via include/inherits"
        );
    }

    // Ironing flow uses ironing_spacing_mm instead of full 0.42mm line width.
    let mut ir = SliceSettings::bbl_0_20();
    ir.ironing_spacing_mm = 0.15;
    ir.ironing_flow = 0.10;
    let flow_ir = crate::Flow::for_ironing(&ir, 0.20);
    let flow_full = crate::Flow::from_settings(&ir, 0.20 * 0.10);
    assert!(
        flow_ir.e_per_mm() < flow_full.e_per_mm() * 0.4,
        "ironing flow {:.5} should be ~0.35x full-width {:.5}",
        flow_ir.e_per_mm(),
        flow_full.e_per_mm()
    );
}

#[test]
fn printing_by_object_and_machine_toolchange_times_round_trip() {
    let raw = r#"{
        "printing_by_object_gcode": "; BETWEEN_OBJECTS_MARKER\nM400\n",
        "machine_load_filament_time": "15",
        "machine_unload_filament_time": "15",
        "machine_switch_extruder_time": "5",
        "machine_hotend_change_time": "3"
    }"#;
    let s = settings_from_json(raw).unwrap();
    assert_eq!(
        s.printing_by_object_gcode,
        "; BETWEEN_OBJECTS_MARKER\nM400\n"
    );
    assert!((s.machine_load_filament_time_s - 15.0).abs() < 1e-9);
    assert!((s.machine_unload_filament_time_s - 15.0).abs() < 1e-9);
    assert!((s.machine_switch_extruder_time_s - 5.0).abs() < 1e-9);
    assert!((s.machine_hotend_change_time_s - 3.0).abs() < 1e-9);

    let json = project_settings_json(&s).unwrap();
    let round = settings_from_json(&json).unwrap();
    assert_eq!(round.printing_by_object_gcode, s.printing_by_object_gcode);
    assert!((round.machine_load_filament_time_s - 15.0).abs() < 1e-9);
    assert!((round.machine_unload_filament_time_s - 15.0).abs() < 1e-9);
    assert!((round.machine_switch_extruder_time_s - 5.0).abs() < 1e-9);
    assert!((round.machine_hotend_change_time_s - 3.0).abs() < 1e-9);
}
