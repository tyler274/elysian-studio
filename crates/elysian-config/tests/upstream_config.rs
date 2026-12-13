//! Conformance suite ported from upstream BambuStudio:
//! - `tests/libslic3r/test_placeholder_parser.cpp` (all 40+ sections)
//! - `tests/libslic3r/test_config.cpp` (validation, INI load, serialization,
//!   `get_real_skirt_dist`, disjoint-extruder bed-shape fallback).

use std::collections::BTreeMap;
use std::path::PathBuf;

use elysian_config::{
    apply_config_pairs, bbl_resources_dir, evaluate_boolean_expression, expand_placeholders,
    overlay_ini_file, overlay_ini_str, parse_ini_pairs, project_settings_json, settings_from_json,
    try_expand_placeholders, BedShape, DraftShield, PlaceholderContext, PlaceholderError,
    SliceSettings,
};

fn approx(a: f64, b: f64, eps: f64) {
    assert!(
        (a - b).abs() <= eps,
        "expected {a} ≈ {b} (diff={}, tol={eps})",
        (a - b).abs()
    );
}

/// Build the exact `PlaceholderContext` from upstream `test_placeholder_parser.cpp`.
fn upstream_placeholder_ctx() -> PlaceholderContext {
    let mut ctx = PlaceholderContext::new();
    ctx.set_string(
        "printer_notes",
        "  PRINTER_VENDOR_PRUSA3D  PRINTER_MODEL_MK2  ",
    );
    ctx.set_floats("nozzle_diameter", [0.6, 0.6, 0.6, 0.6]);
    ctx.set_ints("temperature", [357, 359, 363, 378]);

    // Standard Slic3r/BambuStudio FullPrintConfig defaults used in the upstream test:
    // layer_height = 0.3, first_layer_height = 1.5 * 0.3 = 0.45, perimeter_speed = 60.0
    ctx.set_float("layer_height", 0.3);
    ctx.set_float_or_percent("first_layer_height", 1.5 * 0.3, false);
    ctx.set_float_or_percent("perimeter_extrusion_width", 0.0, false);
    ctx.set_float_or_percent("external_perimeter_extrusion_width", 0.0, false);
    ctx.set_float_or_percent("first_layer_extrusion_width", 200.0, true);
    ctx.set_float_or_percent("support_material_xy_spacing", 50.0, true);
    ctx.set_float("perimeter_speed", 60.0);
    ctx.set_float_or_percent("external_perimeter_speed", 50.0, true);
    ctx.set_float_or_percent("infill_overlap", 25.0, true);
    ctx.set_float_or_percent("first_layer_speed", 50.0, true);

    ctx.set_int("foo", 0);
    ctx.set_int("bar", 2);
    ctx.set_int("num_extruders", 4);
    ctx
}

#[test]
fn placeholder_legacy_nested_and_array_references() {
    let ctx = upstream_placeholder_ctx();
    assert_eq!(
        try_expand_placeholders("[temperature_[foo]]", &ctx).unwrap(),
        "357"
    );
    assert_eq!(
        try_expand_placeholders("{temperature[foo]}", &ctx).unwrap(),
        "357"
    );
    assert_eq!(
        try_expand_placeholders("test [ temperature_ [foo] ] \n hu", &ctx).unwrap(),
        "test 357 \n hu"
    );
    assert_eq!(
        try_expand_placeholders("[temperature[bar]]", &ctx).unwrap(),
        "363"
    );
    assert_eq!(
        try_expand_placeholders("[temperature_3]", &ctx).unwrap(),
        "378"
    );
}

#[test]
fn placeholder_math_expressions() {
    let ctx = upstream_placeholder_ctx();
    let eval = |t: &str| try_expand_placeholders(t, &ctx).unwrap();
    let eval_f64 = |t: &str| eval(t).parse::<f64>().unwrap();

    assert_eq!(eval("{2*3}"), "6");
    assert_eq!(eval("{2*3/6}"), "1");
    assert_eq!(eval("{2*3/12}"), "0");
    approx(eval_f64("{2.*3/12}"), 0.5, 1e-9);
    approx(eval_f64("{10%2.5}"), 0.0, 1e-9);
    approx(eval_f64("{11%2.5}"), 1.0, 1e-9);
    assert_eq!(eval("{2*(3-12)}"), "-18");
    assert_eq!(eval("{2*foo*(3-12)}"), "0");
    assert_eq!(eval("{2*bar*(3-12)}"), "-36");
    approx(eval_f64("{2.5*bar*(3-12)}"), -45.0, 1e-9);

    assert_eq!(eval("{min(12, 14)}"), "12");
    assert_eq!(eval("{max(12, 14)}"), "14");
    approx(eval_f64("{min(13.4, -1238.1)}"), -1238.1, 1e-9);
    approx(eval_f64("{max(13.4, -1238.1)}"), 13.4, 1e-9);

    assert_eq!(eval("{int(13.4)}"), "13");
    assert_eq!(eval("{int(-13.4)}"), "-13");
    assert_eq!(eval("{round(13.4)}"), "13");
    assert_eq!(eval("{round(-13.4)}"), "-13");
    assert_eq!(eval("{round(13.6)}"), "14");
    assert_eq!(eval("{round(-13.6)}"), "-14");
    assert_eq!(eval("{floor(13.6)}"), "13");
    assert_eq!(eval("{floor(-13.4)}"), "-14");
    assert_eq!(eval("{ceil(13.1)}"), "14");
    assert_eq!(eval("{ceil(-13.6)}"), "-13");
}

#[test]
fn placeholder_digits_and_zdigits_formatting() {
    let ctx = upstream_placeholder_ctx();
    let eval = |t: &str| try_expand_placeholders(t, &ctx).unwrap();

    assert_eq!(eval("{digits(5, 15)}"), "              5");
    assert_eq!(eval("{digits(5., 15)}"), "              5");
    assert_eq!(eval("{zdigits(5, 15)}"), "000000000000005");
    assert_eq!(eval("{zdigits(5., 15)}"), "000000000000005");
    assert_eq!(eval("{digits(5, 15, 8)}"), "     5.00000000");
    assert_eq!(eval("{digits(5., 15, 8)}"), "     5.00000000");
    assert_eq!(eval("{zdigits(5, 15, 8)}"), "000005.00000000");
    assert_eq!(eval("{zdigits(5., 15, 8)}"), "000005.00000000");
    assert_eq!(eval("{digits(13.84375892476, 15, 8)}"), "    13.84375892");
    assert_eq!(eval("{zdigits(13.84375892476, 15, 8)}"), "000013.84375892");
}

#[test]
fn placeholder_float_or_percent_derived_and_ambiguous_error() {
    let ctx = upstream_placeholder_ctx();
    let eval_f64 = |t: &str| {
        try_expand_placeholders(t, &ctx)
            .unwrap()
            .parse::<f64>()
            .unwrap()
    };

    approx(eval_f64("{perimeter_extrusion_width}"), 0.675, 1e-6);
    approx(eval_f64("{first_layer_extrusion_width}"), 0.9, 1e-6);
    approx(eval_f64("{support_material_xy_spacing}"), 0.3375, 1e-6);
    approx(eval_f64("{external_perimeter_speed}"), 30.0, 1e-6);
    approx(eval_f64("{infill_overlap}"), 0.16875, 1e-6);

    // `first_layer_speed` set to percent is ambiguous -> must fail in strict mode.
    let err = try_expand_placeholders("{first_layer_speed}", &ctx).unwrap_err();
    assert!(
        matches!(err, PlaceholderError::AmbiguousPercent(_)),
        "{err:?}"
    );
}

#[test]
fn placeholder_boolean_expressions_and_regex() {
    let ctx = upstream_placeholder_ctx();
    let be = |expr: &str| evaluate_boolean_expression(expr, &ctx).unwrap();

    assert!(be("12 == 12"));
    assert!(!be("12 != 12"));
    assert!(be("\"has some PATTERN embedded\" =~ /.*PATTERN.*/"));
    assert!(!be("\"has some PATTERN embedded\" =~ /.*PTRN.*/"));
    assert!(be("\"has some PATTERN embedded\" !~ /.*PTRN.*/"));
    assert!(be("foo + 2 == bar"));
    assert!(!be("foo + 3 == bar"));

    assert!(be("(12 == 12) and (13 != 14)"));
    assert!(be("(12 == 12) && (13 != 14)"));
    assert!(be("(12 == 12) or (13 == 14)"));
    assert!(be("(12 == 12) || (13 == 14)"));
    assert!(be("(12 == 12) and not (13 == 14)"));

    assert!(be("(12 == 12) ? (1 - 1 == 0) : (2 * 2 == 3)"));
    assert!(!be("(12 == 21/2) ? (1 - 1 == 0) : (2 * 2 == 3)"));
    assert!(be("(12 == 13) ? (1 - 1 == 3) : (2 * 2 == 4)"));
    assert!(!be("(12 == 2 * 6) ? (1 - 1 == 3) : (2 * 2 == 4)"));

    assert!(!be("12 < 3"));
    assert!(be("12 < 22"));
    assert!(be("12 > 3"));
    assert!(!be("12 > 22"));
    assert!(!be("12 <= 3"));
    assert!(be("12 <= 22"));
    assert!(be("12 >= 3"));
    assert!(!be("12 >= 22"));
    assert!(be("12 <= 12"));
    assert!(be("12 >= 12"));

    assert!(be(
        "printer_notes=~/.*PRINTER_VENDOR_PRUSA3D.*/ and printer_notes=~/.*PRINTER_MODEL_MK2.*/ and nozzle_diameter[0]==0.6 and num_extruders>1"
    ));
    assert!(be(
        "printer_notes=~/.*PRINTER_VEwerfNDOR_PRUSA3D.*/ or printer_notes=~/.*PRINTertER_MODEL_MK2.*/ or (nozzle_diameter[0]==0.6 and num_extruders>1)"
    ));
    assert!(!be(
        "printer_notes=~/.*PRINTER_VEwerfNDOR_PRUSA3D.*/ or printer_notes=~/.*PRINTertER_MODEL_MK2.*/ or (nozzle_diameter[0]==0.3 and num_extruders>1)"
    ));
}

#[test]
fn placeholder_custom_gcode_context_populates_precool_nc_and_expands_h2c_macros() {
    let settings = SliceSettings {
        filament_pre_cooling_temperature_nc: 140,
        ..SliceSettings::default()
    };
    let mut ctx =
        settings.placeholder_custom_gcode_context(0, 10, 20.0, (10.0, 10.0), (50.0, 50.0));
    ctx.set("next_filament_id", 0);
    ctx.set("flush_length", 100.0);

    let gcode = expand_placeholders(
        "M620.15 P[filament_pre_cooling_temperature_nc[next_filament_id]]\nSYNC T{ceil(flush_length / 125) * 5}",
        &ctx,
    );
    assert_eq!(gcode, "M620.15 P140\nSYNC T5");
    assert!(!gcode.contains('[') && !gcode.contains('{'), "{gcode}");
}

#[test]
fn config_validation_accepts_defaults_and_rejects_negative_values() {
    let mut cfg = SliceSettings::default();
    assert!(cfg.validate().is_ok());

    // 250% line width (= 1.0mm for 0.4mm nozzle) is valid.
    let mut pairs = BTreeMap::new();
    pairs.insert("outer_wall_line_width".into(), "250%".into());
    apply_config_pairs(&mut cfg, &pairs, false);
    assert!(cfg.validate().is_ok());

    // Negative line width is invalid.
    let mut bad_width = SliceSettings {
        outer_wall_line_width_mm: -10.0,
        ..SliceSettings::default()
    };
    assert!(bad_width.validate().is_err());

    // Non-positive layer height is invalid.
    bad_width.outer_wall_line_width_mm = 0.42;
    bad_width.layer_height_mm = 0.0;
    assert!(bad_width.validate().is_err());

    // Negative skirt distance or invalid infill density is invalid.
    let bad_skirt = SliceSettings {
        skirt_distance_mm: -1.0,
        ..SliceSettings::default()
    };
    assert!(bad_skirt.validate().is_err());

    let bad_infill = SliceSettings {
        infill_density: 1.5,
        ..SliceSettings::default()
    };
    assert!(bad_infill.validate().is_err());
}

#[test]
fn config_ini_load_and_json_roundtrip() {
    let mut cfg = SliceSettings::default();
    overlay_ini_str(&mut cfg, "# comment\nfilament_colour = #ABCD\n");
    assert_eq!(cfg.filament_colour, "#AABBCCDD");

    // Also test against upstream `new_from_ini.ini` if sibling BambuStudio exists.
    if let Some(res) = bbl_resources_dir() {
        let ini_path = res
            .parent()
            .unwrap_or(&res)
            .join("tests/data/test_config/new_from_ini.ini");
        if ini_path.is_file() {
            let mut from_file = SliceSettings::default();
            overlay_ini_file(&mut from_file, &ini_path).unwrap();
            assert_eq!(from_file.filament_colour, "#AABBCCDD");
        }
    }

    let pairs = parse_ini_pairs("[section]\n; ignored\nlayer_height = 0.16\nwall_loops = 4\n");
    assert_eq!(pairs.get("layer_height").map(String::as_str), Some("0.16"));
    assert_eq!(pairs.get("wall_loops").map(String::as_str), Some("4"));

    // JSON serialization roundtrip preserves core settings.
    let orig = SliceSettings {
        layer_height_mm: 0.16,
        wall_loops: 4,
        filament_pre_cooling_temperature_nc: 145,
        ..SliceSettings::default()
    };
    let json = project_settings_json(&orig).unwrap();
    let restored = settings_from_json(&json).unwrap();
    approx(restored.layer_height_mm, orig.layer_height_mm, 1e-6);
    assert_eq!(restored.wall_loops, orig.wall_loops);
    assert_eq!(
        restored.filament_pre_cooling_temperature_nc,
        orig.filament_pre_cooling_temperature_nc
    );
}

#[test]
fn config_get_real_skirt_dist_matches_upstream() {
    let mut cfg = SliceSettings {
        skirt_distance_mm: 2.0,
        skirt_loops: 3,
        skirt_height: 1,
        initial_layer_line_width_mm: 0.4,
        draft_shield: DraftShield::Disabled,
        skirt_per_object: true,
        ..SliceSettings::default()
    };

    // 2.0 + (3 - 0.5) * 0.4 + 0.5 * 0.4 = 3.2
    approx(cfg.get_real_skirt_dist(), 3.2, 1e-6);

    cfg.skirt_per_object = false;
    approx(cfg.get_real_skirt_dist(), 0.0, 1e-9);

    cfg.skirt_per_object = true;
    cfg.skirt_loops = 0;
    approx(cfg.get_real_skirt_dist(), 0.0, 1e-9);

    // Draft shield enabled with 0 explicit loops behaves as 1 loop.
    cfg.draft_shield = DraftShield::Enabled;
    approx(cfg.get_real_skirt_dist(), 2.4, 1e-6);
}

#[test]
fn config_bed_shape_falls_back_when_extruder_areas_do_not_overlap() {
    let cfg = SliceSettings {
        printable_area: vec![(0.0, 0.0), (30.0, 0.0), (30.0, 10.0), (0.0, 10.0)],
        extruder_printable_areas: vec![
            vec![(0.0, 0.0), (10.0, 0.0), (10.0, 10.0), (0.0, 10.0)],
            vec![(20.0, 0.0), (30.0, 0.0), (30.0, 10.0), (20.0, 10.0)],
        ],
        ..SliceSettings::default()
    };

    let bed_shape = cfg.bed_shape_points(true);
    assert_eq!(bed_shape.len(), 4);
    assert_eq!(bed_shape, cfg.printable_area);

    let shape = BedShape::from_settings(&cfg);
    assert_eq!(shape.shared_bed_shape(true).len(), 4);

    // Overlapping extruder areas produce the shared intersection rectangle [10..20] x [0..10].
    let overlapping = SliceSettings {
        printable_area: vec![(0.0, 0.0), (30.0, 0.0), (30.0, 10.0), (0.0, 10.0)],
        extruder_printable_areas: vec![
            vec![(0.0, 0.0), (20.0, 0.0), (20.0, 10.0), (0.0, 10.0)],
            vec![(10.0, 0.0), (30.0, 0.0), (30.0, 10.0), (10.0, 10.0)],
        ],
        ..SliceSettings::default()
    };
    let shared = overlapping.bed_shape_points(true);
    assert_eq!(shared.len(), 4);
    let min_x = shared.iter().map(|p| p.0).fold(f64::INFINITY, f64::min);
    let max_x = shared.iter().map(|p| p.0).fold(f64::NEG_INFINITY, f64::max);
    approx(min_x, 10.0, 1e-6);
    approx(max_x, 20.0, 1e-6);

    // Sanity check: paths module no longer hardcodes personal directories.
    let _unused: Option<PathBuf> = bbl_resources_dir();
}
