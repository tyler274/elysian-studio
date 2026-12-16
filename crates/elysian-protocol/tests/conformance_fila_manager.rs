//! Upstream BambuStudio `tests/fila_manager/fila_manager_tests_main.cpp` conformance suite.
//!
//! Ports all 16 Catch2 `TEST_CASE`s covering:
//! - Smoke round-trip of default `FilamentSpool`
//! - STUDIO-17977 `colors` / `color_type` serialization, legacy fallback, and forward-compat
//! - STUDIO-18340 display-identity freeze during AMS sync & all-zero RFID placeholder guard
//! - STUDIO-17977 Task 10 `ColorType` swagger <-> Studio (`FilamentColorType`) / AMS bridge
//! - STUDIO-18355 PUT & PULL color/colors cloud synchronization invariants

use elysian_protocol::{
    ams_to_swagger_color_type, filament_color_type_to_swagger, is_valid_tag_uid, parse_spools_file,
    spool_from_cloud_json, spool_to_cloud_json, spool_update_patch_to_cloud_json,
    swagger_to_filament_color_type, AmsColorType, FilamentColorType, FilamentSpool,
    FilamentSpoolStore, Inventory,
};
use serde_json::json;

fn make_seed_spool(sid: &str, tag: &str) -> FilamentSpool {
    FilamentSpool {
        spool_id: sid.to_string(),
        tag_uid: tag.to_string(),
        filament_id: "GFB99".to_string(),
        color_code: "#00AE42".to_string(),
        color_name: "Bambu Green".to_string(),
        material_type: "PLA".to_string(),
        brand: "Bambu Lab".to_string(),
        series: "PLA Basic".to_string(),
        diameter: 1.75,
        initial_weight: 1000.0,
        remain_percent: 100,
        status: "active".to_string(),
        ..Default::default()
    }
}

// ---------------------------------------------------------------------------
// 1. Smoke: default-constructed round-trip
// ---------------------------------------------------------------------------

#[test]
fn filament_spool_default_constructed_round_trip() {
    let s = FilamentSpool::default();
    let j = s.to_json_value();
    let s2 = FilamentSpool::from_json_value(&j).unwrap();

    assert_eq!(s2.spool_id, s.spool_id);
    assert_eq!(s2.color_code, s.color_code);
    assert!((s2.diameter - s.diameter).abs() < 1e-6);
    assert_eq!(s2.remain_percent, s.remain_percent);
    assert_eq!(s2.status, s.status);
    assert_eq!(s2.color_type, 2);
    assert!(s2.colors.is_empty());
}

// ---------------------------------------------------------------------------
// 2-5. STUDIO-17977 colors / color_type JSON round-trip + invariant
// ---------------------------------------------------------------------------

#[test]
fn filament_spool_from_json_missing_colors_falls_back_to_single() {
    let j = json!({
        "spool_id": "S1",
        "color_code": "#00AE42"
    });
    let s = FilamentSpool::from_json_value(&j).unwrap();
    assert_eq!(s.color_code, "#00AE42");
    assert!(s.colors.is_empty());
    assert_eq!(s.color_type, 2); // CTYPE_SINGLE
}

#[test]
fn filament_spool_from_json_gradient() {
    let j = json!({
        "spool_id": "S2",
        "color_code": "#0066FF",
        "colors": ["#0066FF", "#00AA88"],
        "color_type": 0
    });
    let s = FilamentSpool::from_json_value(&j).unwrap();
    assert_eq!(s.colors, vec!["#0066FF", "#00AA88"]);
    assert_eq!(s.color_type, 0);
    // Invariant: when colors is non-empty, color_code must equal colors[0]
    assert_eq!(s.color_code, "#0066FF");
}

#[test]
fn filament_spool_to_json_round_trip_preserves_colors_and_color_type() {
    let s = FilamentSpool {
        spool_id: "S3".to_string(),
        color_code: "#0066FF".to_string(),
        colors: vec![
            "#0066FF".to_string(),
            "#00AA88".to_string(),
            "#88FF00".to_string(),
        ],
        color_type: 1, // multicolor
        ..Default::default()
    };
    let j = s.to_json_value();
    let s2 = FilamentSpool::from_json_value(&j).unwrap();
    assert_eq!(s2.colors, s.colors);
    assert_eq!(s2.color_type, 1);
    assert_eq!(s2.color_code, "#0066FF");
}

#[test]
fn filament_spool_to_json_single_color_emits_empty_colors_and_color_type_2() {
    let s = FilamentSpool {
        spool_id: "S4".to_string(),
        color_code: "#00AE42".to_string(),
        ..Default::default()
    };
    let j = s.to_json_value();
    assert!(j.get("colors").is_some());
    assert!(j["colors"].is_array());
    assert!(j["colors"].as_array().unwrap().is_empty());
    assert_eq!(j["color_type"], 2);
}

// ---------------------------------------------------------------------------
// 6-9. STUDIO-18340: AMS sync weight updates keep display fields frozen + RFID guard
// ---------------------------------------------------------------------------

#[test]
fn store_update_spool_if_changed_keeps_display_fields_frozen() {
    let mut store = FilamentSpoolStore::new();
    let mut seed = make_seed_spool("S1", "RFID_1");
    seed.spool_id = store.add_spool(seed.clone());

    let mut sp = store.get_spool(&seed.spool_id).unwrap().clone();
    sp.colors = vec!["#0066FF".to_string(), "#00AA88".to_string()];
    sp.color_type = 0; // gradient
    sp.net_weight = 800.0;
    sp.remain_percent = 80;

    assert!(store.update_spool_if_changed(&sp));

    let after = store.get_spool(&seed.spool_id).unwrap();
    assert!((after.net_weight - 800.0).abs() < 1e-6);
    assert_eq!(after.remain_percent, 80);
    assert!(after.colors.is_empty());
    assert_eq!(after.color_type, 2);
    assert_eq!(after.color_code, "#00AE42");

    // Also verify the Inventory mirror (`upsert_flat_sync`) preserves display fields.
    let mut inv = Inventory::default();
    let inv_id = inv.upsert_flat(&seed);
    let mut sync_sp = seed.clone();
    sync_sp.spool_id = inv_id.clone();
    sync_sp.colors = vec!["#0066FF".to_string(), "#00AA88".to_string()];
    sync_sp.color_type = 0;
    sync_sp.net_weight = 800.0;
    sync_sp.remain_percent = 80;

    let (_, changed) = inv.upsert_flat_sync(&sync_sp);
    assert!(changed);
    let sp_after = inv.spool(&inv_id).unwrap();
    let flat_after = inv.flatten(sp_after);
    assert!((flat_after.net_weight - 800.0).abs() < 1e-6);
    assert_eq!(flat_after.remain_percent, 80);
    assert!(flat_after.colors.is_empty());
    assert_eq!(flat_after.color_type, 2);
    assert_eq!(flat_after.color_code, "#00AE42");
}

#[test]
fn store_update_spool_if_changed_colors_alone_do_not_trigger_write() {
    let mut store = FilamentSpoolStore::new();
    let mut seed = make_seed_spool("S2", "RFID_2");
    seed.spool_id = store.add_spool(seed.clone());

    let mut sp = store.get_spool(&seed.spool_id).unwrap().clone();
    sp.color_type = 1; // multicolor
    sp.colors = vec!["#FF0000".to_string(), "#00FF00".to_string()];

    assert!(!store.update_spool_if_changed(&sp));
    assert_eq!(store.get_spool(&seed.spool_id).unwrap().color_type, 2);

    // Inventory mirror agrees.
    let mut inv = Inventory::default();
    let inv_id = inv.upsert_flat(&seed);
    sp.spool_id = inv_id;
    let (_, changed) = inv.upsert_flat_sync(&sp);
    assert!(!changed);
}

#[test]
fn store_update_spool_if_changed_no_sync_field_changed_no_write() {
    let mut store = FilamentSpoolStore::new();
    let mut seed = make_seed_spool("S3", "RFID_3");
    seed.spool_id = store.add_spool(seed.clone());

    let sp = store.get_spool(&seed.spool_id).unwrap().clone();
    assert!(!store.update_spool_if_changed(&sp));
}

#[test]
fn store_find_by_tag_uid_all_zero_placeholder_not_real_rfid() {
    let mut store = FilamentSpoolStore::new();
    let mut zero = make_seed_spool("S4", "0000000000000000");
    zero.spool_id = store.add_spool(zero.clone());
    let mut real = make_seed_spool("S5", "D5191A1000000100");
    real.spool_id = store.add_spool(real.clone());

    assert!(!is_valid_tag_uid(""));
    assert!(!is_valid_tag_uid("0000000000000000"));
    assert!(is_valid_tag_uid("D5191A1000000100"));
    assert!(store.find_by_tag_uid("0000000000000000").is_none());
    let found = store
        .find_by_tag_uid("D5191A1000000100")
        .expect("real RFID should resolve");
    assert_eq!(found.spool_id, real.spool_id);
}

// ---------------------------------------------------------------------------
// 10-11. STUDIO-17977 Task 7: legacy spools.json & forward-compat unknown fields
// ---------------------------------------------------------------------------

#[test]
fn filament_spool_legacy_spools_json_non_destructive() {
    let legacy = json!({
        "spool_id": "LEGACY1",
        "color_code": "#00AE42",
        "color_name": "Bambu Green",
        "material_type": "PLA"
    });
    let s = FilamentSpool::from_json_value(&legacy).unwrap();
    assert_eq!(s.color_code, "#00AE42");
    assert!(s.colors.is_empty());
    assert_eq!(s.color_type, 2);

    let j2 = s.to_json_value();
    if let Some(cols) = j2.get("colors") {
        assert!(cols.as_array().unwrap().is_empty());
    }
    assert_eq!(
        j2.get("color_type").and_then(|v| v.as_i64()).unwrap_or(2),
        2
    );
}

#[test]
fn filament_spool_forward_compat_unknown_future_fields_ignored() {
    let future = json!({
        "spool_id": "S1",
        "color_code": "#00AE42",
        "colors": ["#0066FF", "#00AA88"],
        "color_type": 0,
        "color_decoration": "metallic-flake",
        "nozzle_match": ["0.4", "0.2"]
    });
    let s = FilamentSpool::from_json_value(&future).unwrap();
    assert_eq!(s.colors, vec!["#0066FF", "#00AA88"]);
    assert_eq!(s.color_type, 0);
    // Invariant also snaps color_code to colors[0]
    assert_eq!(s.color_code, "#0066FF");
}

// ---------------------------------------------------------------------------
// 12. STUDIO-17977 Task 10: ColorType bridge (swagger <-> FilamentColorType / AMS)
// ---------------------------------------------------------------------------

#[test]
fn color_type_swagger_filament_and_ams_round_trip() {
    // swagger: 0=gradient, 1=multicolor, 2=single
    // FilamentColorType: Single=0, Multi=1, Gradient=2
    assert_eq!(
        swagger_to_filament_color_type(0),
        FilamentColorType::Gradient
    );
    assert_eq!(swagger_to_filament_color_type(1), FilamentColorType::Multi);
    assert_eq!(swagger_to_filament_color_type(2), FilamentColorType::Single);
    assert_eq!(
        swagger_to_filament_color_type(99),
        FilamentColorType::Single
    ); // defensive

    assert_eq!(
        filament_color_type_to_swagger(FilamentColorType::Gradient),
        0
    );
    assert_eq!(filament_color_type_to_swagger(FilamentColorType::Multi), 1);
    assert_eq!(filament_color_type_to_swagger(FilamentColorType::Single), 2);

    assert_eq!(ams_to_swagger_color_type(AmsColorType::Gradient), 0);
    assert_eq!(ams_to_swagger_color_type(AmsColorType::Multi), 1);
    assert_eq!(ams_to_swagger_color_type(AmsColorType::Single), 2);
}

// ---------------------------------------------------------------------------
// 13-16. STUDIO-18355 (PUT): color / colors patch & full-spool upload invariants
// ---------------------------------------------------------------------------

#[test]
fn studio_18355_put_empty_colors_paired_with_new_color_collapses_to_single_element() {
    let patch = json!({
        "color_code": "#0000FF",
        "colors": []
    });
    let body = spool_update_patch_to_cloud_json(&patch);
    assert_eq!(body["color"], "#0000FF");
    let cols = body["colors"].as_array().unwrap();
    assert_eq!(cols.len(), 1);
    assert_eq!(cols[0], "#0000FF");

    // Full spool serializer enforces the same PUT invariant.
    let spool = FilamentSpool {
        color_code: "#0000FF".to_string(),
        colors: Vec::new(),
        color_type: 2,
        ..Default::default()
    };
    let full = spool_to_cloud_json(&spool);
    assert_eq!(full["color"], "#0000FF");
    assert_eq!(full["colors"], json!(["#0000FF"]));
}

#[test]
fn studio_18355_put_single_element_colors_disagreeing_with_color_is_realigned() {
    let patch = json!({
        "color_code": "#0000FF",
        "colors": ["#FF0000"]
    });
    let body = spool_update_patch_to_cloud_json(&patch);
    let cols = body["colors"].as_array().unwrap();
    assert_eq!(cols.len(), 1);
    assert_eq!(cols[0], "#0000FF");

    let spool = FilamentSpool {
        color_code: "#0000FF".to_string(),
        colors: vec!["#FF0000".to_string()],
        color_type: 2,
        ..Default::default()
    };
    let full = spool_to_cloud_json(&spool);
    assert_eq!(full["colors"], json!(["#0000FF"]));
}

#[test]
fn studio_18355_put_multi_element_colors_left_untouched() {
    let patch = json!({
        "color_code": "#0066FF",
        "colors": ["#0066FF", "#00AA88"]
    });
    let body = spool_update_patch_to_cloud_json(&patch);
    let cols = body["colors"].as_array().unwrap();
    assert_eq!(cols.len(), 2);
    assert_eq!(cols[0], "#0066FF");
    assert_eq!(cols[1], "#00AA88");

    let spool = FilamentSpool {
        color_code: "#0066FF".to_string(),
        colors: vec!["#0066FF".to_string(), "#00AA88".to_string()],
        color_type: 0,
        ..Default::default()
    };
    let full = spool_to_cloud_json(&spool);
    assert_eq!(full["colors"], json!(["#0066FF", "#00AA88"]));
}

#[test]
fn studio_18355_put_patch_without_color_code_does_not_synthesise_colors() {
    let patch = json!({
        "material_type": "PLA",
        "note": "spare spool"
    });
    let body = spool_update_patch_to_cloud_json(&patch);
    assert!(body.get("color").is_none());
    assert!(body.get("colors").is_none());
    assert_eq!(body["filamentType"], "PLA");
    assert_eq!(body["note"], "spare spool");
}

// ---------------------------------------------------------------------------
// 17-18. STUDIO-18355 (PULL): cloud_json_to_spool & spools.json invariant
// ---------------------------------------------------------------------------

#[test]
fn studio_18355_pull_snaps_color_code_to_colors_first_when_disagreeing() {
    let cloud_resp = json!({
        "id": "S-18355",
        "color": "#0000FF",
        "colors": ["#FF0000"],
        "colorType": 2
    });
    let s = spool_from_cloud_json(&cloud_resp).unwrap();
    assert_eq!(s.color_code, "#FF0000");
    assert_eq!(s.colors, vec!["#FF0000"]);
    assert_eq!(s.color_code, s.colors[0]);

    // Also verify file parser enforces the same invariant on disk loads.
    let raw = serde_json::to_string(&json!({
        "version": 1,
        "spools": [{
            "spool_id": "S-18355",
            "color_code": "#0000FF",
            "colors": ["#FF0000"],
            "color_type": 2
        }]
    }))
    .unwrap();
    let parsed = parse_spools_file(&raw).unwrap();
    assert_eq!(parsed.len(), 1);
    assert_eq!(parsed[0].color_code, "#FF0000");
    assert_eq!(parsed[0].colors, vec!["#FF0000"]);
}

#[test]
fn studio_18355_pull_empty_colors_keeps_top_level_color_intact() {
    let cloud_resp = json!({
        "id": "S-18355",
        "color": "#0000FF",
        "colors": [],
        "colorType": 2
    });
    let s = spool_from_cloud_json(&cloud_resp).unwrap();
    assert_eq!(s.color_code, "#0000FF");
    assert!(s.colors.is_empty());
}
