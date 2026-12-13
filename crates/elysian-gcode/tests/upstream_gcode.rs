//! Upstream Bambu Studio G-code conformance suite.
//!
//! Ports:
//! - `tests/fff_print/test_gcode.cpp`
//! - `tests/fff_print/test_gcodewriter.cpp`
//! - `tests/fff_print/test_gcodewriter_travel.cpp`
//! - `tests/fff_print/test_flow.cpp`
//! - `tests/fff_print/test_printgcode.cpp`
//!
//! Also covers the hardened `parse_gcode` / `validate_gcode` oracle.

use elysian_config::{Flow, FlowRole, SliceSettings};
use elysian_gcode::{
    format_fixed_point, parse_gcode, validate_gcode, write_gcode,
    write_gcode_for_objects_with_options, write_gcode_with_options, GCodeWriter, GcodeOptions,
};
use elysian_geom::TriangleMesh;
use elysian_slicer::slice_mesh;

/// Build a bridge/table mesh with two legs supporting a 20 mm spanning top deck.
fn make_bridge_table() -> TriangleMesh {
    TriangleMesh::bridge_beam(4.0, 4.0, 12.0, 2.0)
}

fn make_box(sx: f32, sy: f32, sz: f32, ox: f32, oy: f32) -> TriangleMesh {
    let mut m = TriangleMesh::box_mm(sx, sy, sz);
    for v in &mut m.vertices {
        v.x += ox;
        v.y += oy;
    }
    m
}

// ---------------------------------------------------------------------------
// test_gcode.cpp: GCode::set_origin / XY translation
// ---------------------------------------------------------------------------

#[test]
fn gcode_origin_set_and_translate() {
    let settings = SliceSettings::default();
    let mut writer = GCodeWriter::new(&settings);
    assert_eq!(writer.origin(), (0.0, 0.0));

    writer.set_origin((10.0, 0.0));
    assert_eq!(writer.origin(), (10.0, 0.0));

    let cur = writer.origin();
    writer.set_origin((cur.0 + 5.0, cur.1 + 5.0));
    assert_eq!(writer.origin(), (15.0, 5.0));

    writer.translate_origin((-3.0, 2.5));
    assert_eq!(writer.origin(), (12.0, 7.5));
}

#[test]
fn gcode_origin_translates_emitted_xy_coordinates() {
    let mesh = TriangleMesh::cube(10.0);
    let settings = SliceSettings {
        layer_height_mm: 0.4,
        first_layer_height_mm: 0.4,
        ..SliceSettings::default()
    };
    let sliced = slice_mesh(&mesh, &settings).expect("slice");
    let base = write_gcode(&settings, &sliced).expect("base gcode");
    let shifted = write_gcode_with_options(
        &settings,
        &sliced,
        &GcodeOptions {
            origin_xy: (10.0, 5.0),
            ..Default::default()
        },
    )
    .expect("shifted gcode");

    let min_xy = |gcode: &str| -> (f64, f64) {
        let mut min_x = f64::INFINITY;
        let mut min_y = f64::INFINITY;
        for line in gcode.lines() {
            let cmd = line.split(';').next().unwrap_or("").trim();
            if !(cmd.starts_with("G1 ") || cmd.starts_with("G0 ")) {
                continue;
            }
            for tok in cmd.split_whitespace().skip(1) {
                if let Some(v) = tok.strip_prefix('X').and_then(|s| s.parse::<f64>().ok()) {
                    min_x = min_x.min(v);
                }
                if let Some(v) = tok.strip_prefix('Y').and_then(|s| s.parse::<f64>().ok()) {
                    min_y = min_y.min(v);
                }
            }
        }
        (min_x, min_y)
    };

    let (bx, by) = min_xy(&base);
    let (sx, sy) = min_xy(&shifted);
    assert!(
        ((sx - bx) - 10.0).abs() < 1e-2,
        "expected X shift +10.0, got base={bx} shifted={sx}"
    );
    assert!(
        ((sy - by) - 5.0).abs() < 1e-2,
        "expected Y shift +5.0, got base={by} shifted={sy}"
    );
    validate_gcode(&shifted).assert_valid();
}

// ---------------------------------------------------------------------------
// test_gcodewriter.cpp: lift/unlift precision & set_speed fixed-point format
// ---------------------------------------------------------------------------

#[test]
fn gcodewriter_lift_not_ignored_after_unlift_at_normal_z_values() {
    let settings = SliceSettings {
        z_hop_mm: 1.5,
        retract_lift_above_mm: 0.0,
        retract_lift_below_mm: 0.0,
        travel_speed_mm_s: 130.0,
        travel_speed_z_mm_s: 0.0,
        ..SliceSettings::default()
    };

    for trouble_z in [203.0_f64, 500003.0_f64, 10.3_f64] {
        let mut writer = GCodeWriter::new(&settings);
        writer.set_extruders(&[0]);
        let _ = writer.set_extruder(0);

        let _ = writer.travel_to_z(trouble_z);
        assert!(
            !writer.lift().is_empty(),
            "first lift() at Z={trouble_z} must emit G-code"
        );
        assert!(
            writer.travel_to_z(trouble_z + settings.z_hop_mm).is_empty(),
            "travel_to_z(Z + retract_lift) at Z={trouble_z} should emit no move"
        );
        assert!(
            writer.unlift().is_empty(),
            "unlift() at Z={trouble_z} should emit no move because Z already matches"
        );
        assert!(
            !writer.lift().is_empty(),
            "lift() after unlift() at Z={trouble_z} must not be ignored"
        );
    }
}

#[test]
fn gcodewriter_set_speed_fixed_point_output() {
    let settings = SliceSettings::default();
    let mut writer = GCodeWriter::new(&settings);

    assert_eq!(writer.set_speed(99999.123), "G1 F99999.123\n");
    assert_eq!(writer.set_speed(1.0), "G1 F1\n");
    assert_eq!(writer.set_speed(203.200022), "G1 F203.2\n");
    assert_eq!(writer.set_speed(203.200522), "G1 F203.201\n");
    assert_eq!(format_fixed_point(-0.00001, 3), "0");
}

// ---------------------------------------------------------------------------
// test_gcodewriter_travel.cpp: travel before initial tool selection
// ---------------------------------------------------------------------------

#[test]
fn gcodewriter_travel_before_initial_tool_uses_default_process_speed() {
    let settings = SliceSettings {
        travel_speed_mm_s: 150.0,
        travel_speed_z_mm_s: 0.0,
        ..SliceSettings::default()
    };
    let mut writer = GCodeWriter::new(&settings);
    writer.set_extruders(&[0, 1]);

    assert_eq!(writer.current_extruder(), None);
    let xy = writer.travel_to_xy((10.0, 20.0));
    assert!(
        xy.contains("F9000"),
        "expected F9000 in pre-tool XY travel, got: {xy:?}"
    );
    let z = writer.travel_to_z(0.2);
    assert!(
        z.contains("F9000"),
        "expected F9000 in pre-tool Z travel, got: {z:?}"
    );
}

// ---------------------------------------------------------------------------
// test_flow.cpp: L0 vs upper-layer E/mm & bridge flow ratios (0.5 / 1.0 / 2.0)
// ---------------------------------------------------------------------------

fn collect_e_per_mm_by_layer_and_feature(gcode: &str) -> Vec<(usize, String, f64)> {
    let mut out = Vec::new();
    let mut layer_idx = 0usize;
    let mut seen_layer = false;
    let mut feature = String::new();
    let mut x = 0.0_f64;
    let mut y = 0.0_f64;
    let mut e = 0.0_f64;
    let mut rel_e = false;

    for line in gcode.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("; CHANGE_LAYER") {
            if seen_layer {
                layer_idx += 1;
            }
            seen_layer = true;
            continue;
        }
        if let Some(f) = trimmed.strip_prefix("; FEATURE:") {
            feature = f.trim().to_string();
            continue;
        }
        let cmd = trimmed.split(';').next().unwrap_or("").trim();
        if cmd.starts_with("M82") {
            rel_e = false;
            continue;
        }
        if cmd.starts_with("M83") {
            rel_e = true;
            continue;
        }
        if cmd.starts_with("G92") {
            for tok in cmd.split_whitespace().skip(1) {
                if let Some(v) = tok.strip_prefix('E').and_then(|s| s.parse::<f64>().ok()) {
                    e = v;
                }
            }
            continue;
        }
        if !(cmd.starts_with("G1 ") || cmd.starts_with("G0 ")) {
            continue;
        }
        let mut nx = x;
        let mut ny = y;
        let mut new_e: Option<f64> = None;
        for tok in cmd.split_whitespace().skip(1) {
            if let Some(v) = tok.strip_prefix('X').and_then(|s| s.parse::<f64>().ok()) {
                nx = v;
            } else if let Some(v) = tok.strip_prefix('Y').and_then(|s| s.parse::<f64>().ok()) {
                ny = v;
            } else if let Some(v) = tok.strip_prefix('E').and_then(|s| s.parse::<f64>().ok()) {
                new_e = Some(v);
            }
        }
        let dist = ((nx - x).powi(2) + (ny - y).powi(2)).sqrt();
        if let Some(ev) = new_e {
            let de = if rel_e {
                ev
            } else {
                let d = ev - e;
                e = ev;
                d
            };
            if de > 1e-6 && dist > 1e-3 && !trimmed.contains(";_WIPE") {
                out.push((layer_idx, feature.clone(), de / dist));
            }
        }
        x = nx;
        y = ny;
    }
    out
}

#[test]
fn flow_first_layer_width_applies_to_layer_zero_not_upper_layers() {
    let mesh = TriangleMesh::cube(20.0);
    let settings = SliceSettings {
        layer_height_mm: 0.2,
        first_layer_height_mm: 0.3,
        initial_layer_line_width_mm: 1.2,
        line_width_mm: 0.42,
        outer_wall_line_width_mm: 0.42,
        inner_wall_line_width_mm: 0.45,
        sparse_infill_line_width_mm: 0.45,
        internal_solid_infill_line_width_mm: 0.42,
        top_surface_line_width_mm: 0.42,
        wall_loops: 3,
        bottom_shell_layers: 1,
        infill_density: 0.40,
        skirt_loops: 1,
        brim_width_mm: 2.0,
        enable_arc_fitting: false,
        ..SliceSettings::default()
    };
    let sliced = slice_mesh(&mesh, &settings).expect("slice");
    let gcode = write_gcode(&settings, &sliced).expect("gcode");
    let samples = collect_e_per_mm_by_layer_and_feature(&gcode);

    let l0: Vec<f64> = samples
        .iter()
        .filter(|(l, _, _)| *l == 0)
        .map(|(_, _, r)| *r)
        .collect();
    let upper: Vec<f64> = samples
        .iter()
        .filter(|(l, f, _)| *l >= 2 && f == "Outer wall")
        .map(|(_, _, r)| *r)
        .collect();
    assert!(!l0.is_empty(), "layer 0 must have extrusion moves");
    assert!(!upper.is_empty(), "upper layers must have outer-wall moves");

    let expected_l0 = Flow::for_role(&settings, FlowRole::ExternalPerimeter, 0.3, true).e_per_mm()
        * settings.gcode_path_flow_factor(FlowRole::ExternalPerimeter, true);
    let expected_upper = Flow::for_role(&settings, FlowRole::ExternalPerimeter, 0.2, false)
        .e_per_mm()
        * settings.gcode_path_flow_factor(FlowRole::ExternalPerimeter, false);

    let l0_avg = l0.iter().sum::<f64>() / l0.len() as f64;
    let upper_avg = upper.iter().sum::<f64>() / upper.len() as f64;

    assert!(
        (l0_avg - expected_l0).abs() / expected_l0 < 0.05,
        "L0 E/mm should match 1.2mm first-layer width: got {l0_avg:.5} expected {expected_l0:.5}"
    );
    assert!(
        (upper_avg - expected_upper).abs() / expected_upper < 0.05,
        "upper outer wall E/mm should NOT use first-layer width: got {upper_avg:.5} expected {expected_upper:.5}"
    );
    assert!(
        l0_avg > upper_avg * 2.5,
        "L0 E/mm ({l0_avg:.5}) should be dramatically higher than upper ({upper_avg:.5})"
    );
}

#[test]
fn flow_bridge_ratios_scale_gcode_extrusion() {
    let mesh = make_bridge_table();
    let avg_for = |ratio: f64| -> f64 {
        let settings = SliceSettings {
            layer_height_mm: 0.2,
            first_layer_height_mm: 0.2,
            bridge_flow: ratio,
            thick_bridges: false,
            enable_support: false,
            enable_arc_fitting: false,
            ..SliceSettings::default()
        };
        let sliced = slice_mesh(&mesh, &settings).expect("slice bridge table");
        let gcode = write_gcode(&settings, &sliced).expect("write gcode");
        let samples: Vec<f64> = collect_e_per_mm_by_layer_and_feature(&gcode)
            .into_iter()
            .filter(|(_, feat, _)| feat == "Bridge")
            .map(|(_, _, r)| r)
            .collect();
        assert!(
            !samples.is_empty(),
            "bridge_flow={ratio} should emit `; FEATURE: Bridge` moves"
        );
        samples.iter().sum::<f64>() / samples.len() as f64
    };

    let e05 = avg_for(0.5);
    let e10 = avg_for(1.0);
    let e20 = avg_for(2.0);
    assert!(
        (e05 / e10 - 0.5).abs() < 0.05,
        "bridge_flow=0.5 should halve E/mm vs 1.0: e05={e05:.5} e10={e10:.5}"
    );
    assert!(
        (e20 / e10 - 2.0).abs() < 0.05,
        "bridge_flow=2.0 should double E/mm vs 1.0: e20={e20:.5} e10={e10:.5}"
    );
}

// ---------------------------------------------------------------------------
// test_printgcode.cpp: PrintGCode basic, complete_objects, start/end_gcode
// ---------------------------------------------------------------------------

#[test]
fn printgcode_basic_cube_headers_z_and_no_leaked_cooling_markers() {
    let mesh = TriangleMesh::cube(20.0);
    let settings = SliceSettings {
        layer_height_mm: 0.2,
        first_layer_height_mm: 0.2,
        skirt_loops: 1,
        infill_density: 0.2,
        ..SliceSettings::default()
    };
    let sliced = slice_mesh(&mesh, &settings).expect("slice");
    let gcode = write_gcode(&settings, &sliced).expect("gcode");

    assert!(!gcode.is_empty());
    assert!(gcode.contains("G21"), "G-code preamble must emit G21");
    assert!(gcode.contains("; CONFIG_BLOCK_START"));
    assert!(gcode.contains("; layer_height = "));
    assert!(
        !gcode.contains(";_EXTRUDE_SET_SPEED"),
        "cooling markers must be consumed before final output"
    );
    assert!(
        !gcode.contains(";_EXTERNAL_PERIMETER"),
        "external perimeter cooling markers must be consumed before final output"
    );

    let report = parse_gcode(&gcode);
    report.validation.assert_valid();
    assert_eq!(report.unexpanded_placeholders, 0);
    assert!(report.features.contains("Outer wall"));
    assert!(report.features.contains("Sparse infill"));
    assert!(report.features.contains("Skirt"));
    assert!(
        (report.z_max - 20.0).abs() < 0.05,
        "final Z height should be 20mm, got {}",
        report.z_max
    );
}

#[test]
fn printgcode_complete_objects_shorter_first_z_reset_and_between_objects() {
    let tall = make_box(12.0, 12.0, 20.0, 0.0, 0.0);
    let short = make_box(12.0, 12.0, 10.0, 30.0, 0.0);
    let settings = SliceSettings {
        first_layer_height_mm: 0.3,
        layer_height_mm: 0.2,
        enable_support: false,
        raft_layers: 0,
        print_sequence: String::from("by object"),
        skirt_loops: 1,
        layer_change_gcode: String::from(";Layer:[layer_num] ([layer_z] mm)"),
        ..SliceSettings::default()
    };

    let sliced_tall = slice_mesh(&tall, &settings).expect("slice tall");
    let sliced_short = slice_mesh(&short, &settings).expect("slice short");
    let short_layers = sliced_short.layers.len();
    let total_layers = short_layers + sliced_tall.layers.len();

    // Pass tall BEFORE short to verify shorter-first sorting!
    let gcode = write_gcode_for_objects_with_options(
        &settings,
        &[sliced_tall, sliced_short],
        &GcodeOptions {
            between_objects_gcode: Some("; between-object-gcode"),
            ..Default::default()
        },
    )
    .expect("by-object gcode");

    assert!(
        gcode.contains("; between-object-gcode"),
        "between_objects_gcode must be emitted"
    );
    validate_gcode(&gcode).assert_valid();

    let report = parse_gcode(&gcode);
    assert!(
        (report.z_max - 20.0).abs() <= 0.15,
        "max Z should reach ~20.0mm (19.9 or 20.1), got {}",
        report.z_max
    );

    // Track Z sequence across `; CHANGE_LAYER` blocks to confirm:
    // 1. First object climbs to ~10.1mm (shorter printed first!), NOT 20.1mm.
    // 2. Z resets back to ~0.3mm when switching to the second object.
    // 3. Second object climbs to ~20.1mm.
    let mut layer_zs = Vec::new();
    for line in gcode.lines() {
        if let Some(rest) = line.trim().strip_prefix("; Z_HEIGHT:") {
            if let Ok(z) = rest.trim().parse::<f64>() {
                layer_zs.push(z);
            }
        }
    }
    assert_eq!(layer_zs.len(), total_layers);
    let first_obj_max = layer_zs[..short_layers]
        .iter()
        .copied()
        .fold(0.0_f64, f64::max);
    let second_obj_start = layer_zs[short_layers];
    let second_obj_max = layer_zs[short_layers..]
        .iter()
        .copied()
        .fold(0.0_f64, f64::max);

    assert!(
        (first_obj_max - 10.0).abs() <= 0.25,
        "shorter 10mm object must be printed first, got first_obj_max={first_obj_max}"
    );
    assert!(
        (second_obj_start - 0.3).abs() < 0.05,
        "Z height must reset to first_layer_height (0.3) on object switch, got {second_obj_start}"
    );
    assert!(
        (second_obj_max - 20.0).abs() <= 0.25,
        "taller 20mm object must print second, got second_obj_max={second_obj_max}"
    );

    // Check global `layer_num` and per-object `layer_z` in `layer_change_gcode`.
    let short_last_marker = format!(";Layer:{} ", short_layers - 1);
    let tall_last_marker = format!(";Layer:{} ", total_layers - 1);
    assert!(
        gcode.contains(&short_last_marker),
        "expected first object last layer marker `{short_last_marker}`"
    );
    assert!(
        gcode.contains(&tall_last_marker),
        "expected second object last layer marker `{tall_last_marker}`"
    );
}

#[test]
fn printgcode_support_and_raft_emitted() {
    let mesh = make_bridge_table();
    let settings = SliceSettings {
        layer_height_mm: 0.2,
        first_layer_height_mm: 0.2,
        enable_support: true,
        raft_layers: 3,
        ..SliceSettings::default()
    };
    let sliced = slice_mesh(&mesh, &settings).expect("slice with support + raft");
    let gcode = write_gcode(&settings, &sliced).expect("gcode");
    let report = parse_gcode(&gcode);
    report.validation.assert_valid();
    assert_eq!(report.unexpanded_placeholders, 0);
    assert!(
        report.features.contains("Support"),
        "expected Support feature in {:?}",
        report.features
    );
    assert!(
        report.z_max > 6.4,
        "3 raft layers should lift 6mm bridge table above 6.4mm, got {}",
        report.z_max
    );
}

#[test]
fn printgcode_end_gcode_expands_layer_num_and_layer_z() {
    let mesh = TriangleMesh::cube(20.0);
    let settings = SliceSettings {
        layer_height_mm: 0.1,
        first_layer_height_mm: 0.1,
        machine_end_gcode: String::from("; Layer_num [layer_num]\n; Layer_z [layer_z]"),
        ..SliceSettings::default()
    };
    let sliced = slice_mesh(&mesh, &settings).expect("slice");
    let gcode = write_gcode(&settings, &sliced).expect("gcode");
    assert!(
        gcode.contains("; Layer_num 199"),
        "expected `; Layer_num 199` in end_gcode"
    );
    assert!(
        gcode.contains("; Layer_z 20"),
        "expected `; Layer_z 20` in end_gcode"
    );
    let report = parse_gcode(&gcode);
    assert_eq!(report.unexpanded_placeholders, 0);
}

#[test]
fn printgcode_start_gcode_expands_current_extruder() {
    let mesh = TriangleMesh::cube(10.0);
    // Default (first extruder -> 0).
    let settings_0 = SliceSettings {
        layer_height_mm: 0.4,
        first_layer_height_mm: 0.4,
        machine_start_gcode: String::from("; Extruder [current_extruder]"),
        ..SliceSettings::default()
    };
    let g0 = write_gcode(&settings_0, &slice_mesh(&mesh, &settings_0).unwrap()).unwrap();
    assert!(
        g0.contains("; Extruder 0"),
        "expected `; Extruder 0` in start_gcode"
    );

    // All features assigned to extruder 2 (0-based index 1).
    let settings_1 = SliceSettings {
        layer_height_mm: 0.4,
        first_layer_height_mm: 0.4,
        filament_count: 4,
        machine_start_gcode: String::from("; Extruder [current_extruder]"),
        wall_filament: 2,
        sparse_infill_filament: 2,
        solid_infill_filament: 2,
        support_filament: 2,
        support_interface_filament: 2,
        ..SliceSettings::default()
    };
    let g1 = write_gcode(&settings_1, &slice_mesh(&mesh, &settings_1).unwrap()).unwrap();
    assert!(
        g1.contains("; Extruder 1"),
        "expected `; Extruder 1` when all features use extruder 2"
    );
}

#[test]
fn printgcode_cooling_disables_fan_first_layers() {
    let mesh = TriangleMesh::cube(10.0);
    let settings = SliceSettings {
        layer_height_mm: 0.4,
        first_layer_height_mm: 0.4,
        close_fan_the_first_x_layers: 5,
        fan_min_speed: 100,
        fan_max_speed: 100,
        ..SliceSettings::default()
    };
    let gcode = write_gcode(&settings, &slice_mesh(&mesh, &settings).unwrap()).unwrap();
    let report = parse_gcode(&gcode);
    assert!(
        gcode.contains("M106 S0") || report.m107_count > 0,
        "fan-off command must be emitted when close_fan_the_first_x_layers=5"
    );
    assert!(report.m106_count > 0);
}

// ---------------------------------------------------------------------------
// Hardened parse_gcode / validate_gcode oracle tests
// ---------------------------------------------------------------------------

#[test]
fn oracle_catches_any_unexpanded_placeholder_and_ignores_comments() {
    let gcode = "\
; HEADER_BLOCK_START
; [comment_placeholder_ignored] {also_ignored}
; EXECUTABLE_BLOCK_START
G90
M620.15 P[filament_pre_cooling_temperature_nc[next_filament_id]]
SYNC T{ceil(flush_length / 125) * 5}
G1 X10 Y10 E1.0 F1200 ; comment [ignored] {ignored}
M104 S[unknown_temp]
; EXECUTABLE_BLOCK_END
";
    let report = parse_gcode(gcode);
    assert_eq!(
        report.unexpanded_placeholders, 3,
        "must detect all 3 leaked executable placeholders, got {:?}",
        report.unexpanded_placeholder_lines
    );
    assert_eq!(report.unexpanded_placeholder_lines.len(), 3);
}

#[test]
fn oracle_tracks_m82_m83_g92_extruded_mm_weights_retracts_zhops_and_layer_kinds() {
    let m82_gcode = "\
; filament used [g] : 12.50, 7.25
; filament used [mm] : 4100.0, 2400.0
; EXECUTABLE_BLOCK_START
M82
G92 E0
; CHANGE_LAYER
; Z_HEIGHT: 0.2
G1 Z0.2 F600
; FEATURE: Outer wall
M106 S0
G1 X10 Y0 E2.0 F1200
G1 E1.2 F1800 ; retract
G1 Z0.6 F600 ; normal lift Z
G1 X20 Y0 F9000
G1 Z0.2 F600 ; restore layer Z
G1 E2.0 F1800 ; unretract
G1 X30 Y0 E5.0 F1200
; CHANGE_LAYER
; Z_HEIGHT: 0.45
G1 Z0.45 F600
; FEATURE: Support
G1 X10 Y10 E7.0 F1200
G92 E0
G1 X20 Y10 E3.0 F1200
M107
; EXECUTABLE_BLOCK_END
";
    let m83_gcode = "\
; EXECUTABLE_BLOCK_START
M83
; CHANGE_LAYER
; Z_HEIGHT: 0.2
G1 Z0.2 F600
; FEATURE: Outer wall
G1 X10 Y0 E2.0 F1200
G1 E-0.8 F1800
G1 E0.8 F1800
G1 X30 Y0 E3.0 F1200
; CHANGE_LAYER
; Z_HEIGHT: 0.45
G1 Z0.45 F600
; FEATURE: Support
G1 X10 Y10 E2.0 F1200
G1 X20 Y10 E3.0 F1200
; EXECUTABLE_BLOCK_END
";
    let r82 = parse_gcode(m82_gcode);
    let r83 = parse_gcode(m83_gcode);

    r82.validation.assert_valid();
    r83.validation.assert_valid();
    assert_eq!(r82.unexpanded_placeholders, 0);
    // 2.0 + 0.8 (unretract) + 3.0 + 2.0 + 3.0 = 10.8 mm
    assert!(
        (r82.total_extruded_mm - 10.8).abs() < 1e-6,
        "M82 total_extruded_mm={}",
        r82.total_extruded_mm
    );
    assert!(
        (r82.total_extruded_mm - r83.total_extruded_mm).abs() < 1e-6,
        "M82 ({}) and M83 ({}) must yield identical total_extruded_mm",
        r82.total_extruded_mm,
        r83.total_extruded_mm
    );
    assert_eq!(r82.filament_weights_g, vec![12.5, 7.25]);
    assert_eq!(r82.filament_lengths_mm, vec![4100.0, 2400.0]);
    assert!((r82.filament_g.unwrap() - 19.75).abs() < 1e-6);
    assert_eq!(r82.retraction_count, 1);
    assert_eq!(r82.z_hop_count, 1);
    assert_eq!(r82.m106_count, 1);
    assert_eq!(r82.m107_count, 1);
    assert_eq!(r82.object_layer_count, 1);
    assert_eq!(r82.support_only_layer_count, 1);
}

#[test]
fn validator_catches_syntax_and_safety_violations() {
    let bad = "\
; EXECUTABLE_BLOCK_START
M82 M83
G1 XNaN Y10.0 F1200
G1 X10.0 Yinf F0
; WIPE_START
; WIPE_START
; WIPE_END
M620 S0A
M621 S0A
M621 S1A
M83
G1 E1.0 F600
M82
G1 X5 Y5 E2.0 F1200
; EXECUTABLE_BLOCK_END
";
    let v = validate_gcode(bad);
    assert!(!v.is_valid());
    assert!(
        v.non_finite_coords.len() >= 2,
        "expected NaN and inf catches: {:?}",
        v.non_finite_coords
    );
    assert_eq!(v.non_positive_feedrates.len(), 1);
    assert!(
        v.unbalanced_wipes.len() >= 2,
        "expected nested + unclosed wipe: {:?}",
        v.unbalanced_wipes
    );
    assert_eq!(v.unbalanced_m620.len(), 1);
    assert!(
        v.e_mode_inconsistencies.len() >= 2,
        "expected M82+M83 same line and missing G92 E after M82: {:?}",
        v.e_mode_inconsistencies
    );

    // Valid H2C sequence with M620 M / M620 O1 / M620 S0A..M621 S0A must pass.
    let valid_h2c = "\
; EXECUTABLE_BLOCK_START
M620 M
M620 N
M620 O1
M620 S0A H0
M83
G1 E5.0 F300
M621 S0A
M82
G92 E0
G1 X10.0 Y10.0 E1.0 F1200
; WIPE_START
G1 X9.0 Y10.0 E0.5 F1200 ;_WIPE
; WIPE_END
M620 S65535
M621 S65535
; EXECUTABLE_BLOCK_END
";
    let r = parse_gcode(valid_h2c);
    r.validation.assert_valid();
    assert_eq!(r.m620_count, 2);
    assert_eq!(r.m621_count, 2);
    assert_eq!(r.wipe_count, 1);
    assert_eq!(r.wipe_end_count, 1);
}
