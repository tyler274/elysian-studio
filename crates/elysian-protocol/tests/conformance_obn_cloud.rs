//! Upstream Open Bamboo Networking (OBN) cloud, print-routing, minors, device-region,
//! filament-body, OSS signing, and HTTP header redaction conformance suite.
//!
//! Ports (hermetically, zero network access):
//! - `print_route_test.cpp`
//! - `minors_test.cpp` (7 cases)
//! - `device_region_test.cpp` (3 cases)
//! - `filament_body_test.cpp` (10 cases)
//! - `cloud_print_test.cpp` wire pins + `signing.rs` fail-closed guard
//! - `oss_sign_test.cpp` (7 cases)
//! - `http_redact_test.cpp` (6 cases)

use std::sync::atomic::{AtomicU64, Ordering};

use elysian_protocol::cloud_print::{
    ams_mapping2_from_json_strings, build_create_task_body, build_project_file_payload,
    cfg_bitmask, format_upload_info, is_error_stage_update, lan_step_allowed, md5_file_hex_upper,
    plan_print_routes, stops_fallback, AmsSlotPair, CloudPrintParams, CloudPrintRouteMode,
    CloudPrintStage, PrintRoute, PrintRouteEntry, ProjectInfo, ERR_CANCELED,
    ERR_PRINT_LP_FILE_OVER_SIZE, ERR_PRINT_SP_FILE_NOT_EXIST, ERR_PRINT_SP_FILE_OVER_SIZE,
    ERR_PRINT_WR_FILE_NOT_EXIST, ERR_PRINT_WR_FILE_OVER_SIZE, ERR_SIGNED_ERROR,
};
use elysian_protocol::oss_sign::{
    aliyun_oss_put_headers, aws_sigv4_put_headers, aws_sigv4_signing_key, base64_encode, hex_lower,
    hmac_sha1, hmac_sha256, is_aliyun_oss, parse_oss_config, sha256_hex, OssCredentials,
};
use elysian_protocol::{
    ams_sync_body, ams_sync_valid, build_device_region_body, build_minors_decisions_query,
    filament_v2_soft_match_pending_query_path, maybe_sign_ex, minors_scene_codes_valid,
    parse_minors_decisions, redact_secret_headers, slot_mappings_sync_body, slot_mappings_valid,
    soft_match_pending_action_body, AmsSyncItem, AmsSyncParams, CloudApi, CloudApiError,
    DeviceRegionParams, MinorDecision, SlicerCredentials, SlotMappingItem, SlotMappingsSyncParams,
};
use serde_json::{json, Value};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

fn unique_temp_file(tag: &str) -> std::path::PathBuf {
    let n = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!(
        "elysian_obn_cloud_{tag}_{}_{n}",
        std::process::id()
    ))
}

// ===========================================================================
// 1. print_route_test.cpp
// ===========================================================================

#[test]
fn print_route_comments_gate_lan_step() {
    assert!(lan_step_allowed(""));
    for c in [
        "no_ip",
        "low_version",
        "no_sdcard",
        "no_password",
        "upload_failed",
        "failed(-1)",
    ] {
        assert!(!lan_step_allowed(c), "comment {c:?} must disallow LAN step");
    }
}

#[test]
fn print_route_start_print_first_attempt() {
    use CloudPrintRouteMode as M;
    use PrintRoute as R;
    assert_eq!(
        plan_print_routes(M::CloudOnly, PrintRouteEntry::StartPrint, true),
        vec![R::LanRecord, R::Cloud]
    );
    assert_eq!(
        plan_print_routes(M::TryLanFirst, PrintRouteEntry::StartPrint, true),
        vec![R::Local, R::Cloud]
    );
    assert_eq!(
        plan_print_routes(M::LanOnly, PrintRouteEntry::StartPrint, true),
        vec![R::Local]
    );
    assert_eq!(
        plan_print_routes(M::CloudForMakerWorldOnly, PrintRouteEntry::StartPrint, true),
        vec![R::Local]
    );
}

#[test]
fn print_route_start_print_no_lan_step() {
    use CloudPrintRouteMode as M;
    use PrintRoute as R;
    for c in [
        "no_ip",
        "low_version",
        "no_sdcard",
        "no_password",
        "upload_failed",
        "failed(-1)",
    ] {
        let allowed = lan_step_allowed(c);
        assert_eq!(
            plan_print_routes(M::CloudOnly, PrintRouteEntry::StartPrint, allowed),
            vec![R::Cloud]
        );
        assert_eq!(
            plan_print_routes(M::TryLanFirst, PrintRouteEntry::StartPrint, allowed),
            vec![R::Cloud]
        );
        assert!(plan_print_routes(M::LanOnly, PrintRouteEntry::StartPrint, allowed).is_empty());
        assert!(plan_print_routes(
            M::CloudForMakerWorldOnly,
            PrintRouteEntry::StartPrint,
            allowed
        )
        .is_empty());
    }
}

#[test]
fn print_route_with_record_always_single_lan_attempt() {
    use CloudPrintRouteMode as M;
    use PrintRoute as R;
    for c in ["", "no_sdcard", "low_version"] {
        let allowed = lan_step_allowed(c);
        assert_eq!(
            plan_print_routes(M::CloudOnly, PrintRouteEntry::WithRecord, allowed),
            vec![R::LanRecord]
        );
        assert_eq!(
            plan_print_routes(M::TryLanFirst, PrintRouteEntry::WithRecord, allowed),
            vec![R::Local]
        );
        assert_eq!(
            plan_print_routes(M::LanOnly, PrintRouteEntry::WithRecord, allowed),
            vec![R::Local]
        );
        assert_eq!(
            plan_print_routes(
                M::CloudForMakerWorldOnly,
                PrintRouteEntry::WithRecord,
                allowed
            ),
            vec![R::Local]
        );
    }
}

#[test]
fn print_route_stops_fallback_and_error_stage_update() {
    for code in [
        ERR_CANCELED,
        ERR_SIGNED_ERROR,
        ERR_PRINT_WR_FILE_NOT_EXIST,
        ERR_PRINT_SP_FILE_NOT_EXIST,
        ERR_PRINT_WR_FILE_OVER_SIZE,
        ERR_PRINT_SP_FILE_OVER_SIZE,
        ERR_PRINT_LP_FILE_OVER_SIZE,
    ] {
        assert!(stops_fallback(code), "code {code} must stop fallback");
    }
    for code in [-4001, -4004, -4010, -1003] {
        assert!(!stops_fallback(code), "code {code} must allow fallback");
    }

    assert!(is_error_stage_update(CloudPrintStage::Error, 0));
    assert!(is_error_stage_update(CloudPrintStage::Upload, -1));
    assert!(is_error_stage_update(CloudPrintStage::Upload, 101));
    assert!(!is_error_stage_update(CloudPrintStage::Upload, 50));
    assert!(!is_error_stage_update(CloudPrintStage::Finished, 0));
}

// ===========================================================================
// 2. minors_test.cpp (all 7 cases)
// ===========================================================================

const LOGIN_SCENES: &[&str] = &[
    "REMOTE_CONTROL_PRINTER",
    "JOIN_USER_EXPERIENCE_PROGRAM",
    "ACCESS_MAKER_WORLD",
    "ACCESS_MAKER_LAB",
    "ACCESS_MAKER_SUPPLY",
];

fn minors_entry(scene: &str, decision: &str, fl_enable: bool, fl_decision: &str) -> String {
    format!(
        r#"{{"sceneCode":"{scene}","familyLinkEnable":{},"familyLinkDecision":"{fl_decision}","decision":{decision}}}"#,
        if fl_enable { "true" } else { "false" }
    )
}

#[test]
fn minors_query_encoding_preserves_slash() {
    assert_eq!(
        build_minors_decisions_query(LOGIN_SCENES),
        "?sceneCodes=REMOTE_CONTROL_PRINTER&sceneCodes=JOIN_USER_EXPERIENCE_PROGRAM\
         &sceneCodes=ACCESS_MAKER_WORLD&sceneCodes=ACCESS_MAKER_LAB\
         &sceneCodes=ACCESS_MAKER_SUPPLY"
    );
    assert_eq!(
        build_minors_decisions_query(&["A B&c=d/\u{00E9}"]),
        "?sceneCodes=A%20B%26c%3Dd/%C3%A9"
    );
}

#[test]
fn minors_scene_validation() {
    assert!(!minors_scene_codes_valid(&[]));
    assert!(!minors_scene_codes_valid(&[
        "ACCESS_MAKER_WORLD",
        "ACCESS_MAKER_WORLD"
    ]));
    assert!(minors_scene_codes_valid(&["FOO_BAR", "ACCESS_MAKER_WORLD"]));
    assert!(minors_scene_codes_valid(&["access_maker_lab"]));
    assert!(minors_scene_codes_valid(LOGIN_SCENES));
}

#[test]
fn minors_parse_live_response_reorders_to_request_order() {
    let body = format!(
        r#"{{"decisions":[{},{},{},{},{}]}}"#,
        minors_entry("ACCESS_MAKER_LAB", r#""ALLOW""#, false, ""),
        minors_entry("ACCESS_MAKER_SUPPLY", r#""ALLOW""#, false, ""),
        minors_entry("ACCESS_MAKER_WORLD", r#""ALLOW""#, false, ""),
        minors_entry(
            "JOIN_USER_EXPERIENCE_PROGRAM",
            r#""ALLOW""#,
            true,
            "NO_CONFIG"
        ),
        minors_entry("REMOTE_CONTROL_PRINTER", r#""ALLOW""#, false, ""),
    );
    let out = parse_minors_decisions(&body, LOGIN_SCENES).unwrap();
    assert_eq!(out.len(), LOGIN_SCENES.len());
    for (i, &scene) in LOGIN_SCENES.iter().enumerate() {
        assert_eq!(out[i].scene_code, scene);
        assert_eq!(out[i].decision, MinorDecision::Allow);
    }
    assert!(out[1].family_link_enable);
    assert_eq!(out[1].family_link_decision, "NO_CONFIG");
    assert!(!out[0].family_link_enable);
    assert_eq!(out[0].family_link_decision, "");
}

#[test]
fn minors_parse_decision_values() {
    let scenes = ["S_DENY", "S_NEEDIDV", "S_FL_NOCFG"];
    let body = format!(
        r#"{{"decisions":[{},{},{}]}}"#,
        minors_entry("S_DENY", r#""DENY""#, true, "DENY"),
        minors_entry("S_NEEDIDV", r#""NEED_IDV""#, false, ""),
        minors_entry("S_FL_NOCFG", r#""DENY""#, true, "no_config"),
    );
    let out = parse_minors_decisions(&body, &scenes).unwrap();
    assert_eq!(out.len(), 3);
    assert_eq!(out[0].decision, MinorDecision::Deny);
    assert_eq!(out[0].family_link_decision, "DENY");
    assert_eq!(out[1].decision, MinorDecision::NeedIdv);
    assert_eq!(out[2].decision, MinorDecision::Deny);
    assert_eq!(out[2].family_link_decision, "no_config");
}

#[test]
fn minors_parse_rejects_all_13_malformed_shapes() {
    let one = ["S"];
    let wrap = |entries: &str| format!(r#"{{"decisions":[{entries}]}}"#);

    assert!(
        parse_minors_decisions(&wrap(&minors_entry("S", r#""deny""#, false, "")), &one).is_err()
    );
    assert!(parse_minors_decisions(&wrap(&minors_entry("S", "1", false, "")), &one).is_err());
    assert!(
        parse_minors_decisions(&wrap(&minors_entry("S", r#""WHATEVER""#, false, "")), &one)
            .is_err()
    );
    assert!(parse_minors_decisions(
        &wrap(r#"{"sceneCode":"S","familyLinkEnable":false,"familyLinkDecision":""}"#),
        &one
    )
    .is_err());
    assert!(
        parse_minors_decisions(&wrap(r#"{"sceneCode":"S","decision":"ALLOW"}"#), &one).is_err()
    );
    assert!(parse_minors_decisions(
        &wrap(
            r#"{"sceneCode":"S","familyLinkEnable":null,"familyLinkDecision":null,"decision":"ALLOW"}"#
        ),
        &one
    )
    .is_err());
    assert!(parse_minors_decisions(
        &wrap(
            r#"{"sceneCode":"S","familyLinkEnable":"true","familyLinkDecision":"","decision":"ALLOW"}"#
        ),
        &one
    )
    .is_err());
    assert!(parse_minors_decisions(
        &wrap(&format!(
            "{},{}",
            minors_entry("S", r#""ALLOW""#, false, ""),
            minors_entry("S", r#""ALLOW""#, false, "")
        )),
        &one
    )
    .is_err());
    assert!(parse_minors_decisions(
        &wrap(&format!(
            "{},{}",
            minors_entry("S", r#""ALLOW""#, false, ""),
            minors_entry("S_EXTRA", r#""DENY""#, false, "")
        )),
        &one
    )
    .is_err());
    assert!(parse_minors_decisions(
        &wrap(&minors_entry("S", r#""ALLOW""#, false, "")),
        &["S_ABSENT", "S"]
    )
    .is_err());
    assert!(parse_minors_decisions(r#"{"decisions":{}}"#, &one).is_err());
    assert!(parse_minors_decisions("{}", &one).is_err());
    assert!(parse_minors_decisions("not json", &one).is_err());

    assert!(
        parse_minors_decisions(&wrap(&minors_entry("S", r#""ALLOW""#, false, "")), &one).is_ok()
    );
}

#[test]
fn minors_local_short_circuits_logged_out_and_duplicate_scenes() {
    let api_logged_out = CloudApi::new("global", "", "");
    let err_minors = api_logged_out
        .get_minors_decisions(LOGIN_SCENES)
        .unwrap_err();
    match err_minors {
        CloudApiError::Message(m) => assert!(m.contains("-61"), "expected -61, got {m}"),
        other => panic!("expected local -61 Message error, got {other:?}"),
    }

    let err_child = api_logged_out.get_child_registration_key().unwrap_err();
    match err_child {
        CloudApiError::Message(m) => assert!(m.contains("-62"), "expected -62, got {m}"),
        other => panic!("expected local -62 Message error, got {other:?}"),
    }

    // Logged in, but empty or duplicate scenes must fail locally with -61 without touching socket.
    let api_authed = CloudApi::new("global", "synthetic-token", "");
    let err_empty = api_authed.get_minors_decisions(&[]).unwrap_err();
    assert!(err_empty.to_string().contains("-61"));
    let err_dup = api_authed
        .get_minors_decisions(&["ACCESS_MAKER_WORLD", "ACCESS_MAKER_WORLD"])
        .unwrap_err();
    assert!(err_dup.to_string().contains("-61"));
}

// ===========================================================================
// 3. device_region_test.cpp (all cases)
// ===========================================================================

#[test]
fn device_region_body_matches_stock_capture() {
    let explicit = DeviceRegionParams {
        client_type: "slicer".to_string(),
        ..Default::default()
    };
    assert_eq!(
        build_device_region_body(&explicit).to_string(),
        r#"{"ClientType":"slicer"}"#
    );

    let empty = DeviceRegionParams::default();
    assert_eq!(
        build_device_region_body(&empty).to_string(),
        r#"{"ClientType":"slicer"}"#
    );

    // DeviceId, country, XClientCountry are dropped; ClientType goes out raw inside JSON.
    let extra = DeviceRegionParams {
        device_id: "11111111-2222-3333-4444-555555555555".to_string(),
        client_type: "sli cer+A&b".to_string(),
        country: "DE".to_string(),
        x_client_country: "FR".to_string(),
    };
    assert_eq!(
        build_device_region_body(&extra).to_string(),
        r#"{"ClientType":"sli cer+A&b"}"#
    );
}

// ===========================================================================
// 4. filament_body_test.cpp (all 10 cases)
// ===========================================================================

fn make_slot_item() -> SlotMappingItem {
    SlotMappingItem {
        ams_sn: "19C06A610109584".to_string(),
        slot_id: "1".to_string(),
        spool_id: 6498430,
        rfid: "C0150FF4913D492495F86923A61F8195".to_string(),
        ams_id: 0,
        ams_type: 3,
    }
}

#[test]
fn filament_body_slot_mappings_bind_unbind_batch_and_validation() {
    // Capture C1: bind
    let p_bind = SlotMappingsSyncParams {
        dev_id: "22E8BJ610801473".to_string(),
        mappings: vec![make_slot_item()],
    };
    assert_eq!(
        slot_mappings_sync_body(&p_bind).to_string(),
        r#"{"devId":"22E8BJ610801473","mappings":[{"amsId":0,"amsSn":"19C06A610109584","amsType":3,"rfid":"C0150FF4913D492495F86923A61F8195","slotId":"1","spoolId":6498430}]}"#
    );

    // Capture C2: unbind nulls
    let mut unbind = make_slot_item();
    unbind.spool_id = 0;
    unbind.rfid.clear();
    unbind.ams_id = 0;
    unbind.ams_type = 0;
    let p_unbind = SlotMappingsSyncParams {
        dev_id: "22E8BJ610801473".to_string(),
        mappings: vec![unbind],
    };
    assert_eq!(
        slot_mappings_sync_body(&p_unbind).to_string(),
        r#"{"devId":"22E8BJ610801473","mappings":[{"amsId":0,"amsSn":"19C06A610109584","amsType":0,"rfid":null,"slotId":"1","spoolId":null}]}"#
    );

    // Capture C3c: batch
    let mut b1 = make_slot_item();
    b1.slot_id = "0".to_string();
    b1.spool_id = 10004295;
    b1.rfid.clear();
    let mut b2 = make_slot_item();
    b2.slot_id = "2".to_string();
    b2.spool_id = 0;
    b2.rfid.clear();
    let p_batch = SlotMappingsSyncParams {
        dev_id: "22E8BJ610801473".to_string(),
        mappings: vec![b1, b2],
    };
    assert_eq!(
        slot_mappings_sync_body(&p_batch).to_string(),
        r#"{"devId":"22E8BJ610801473","mappings":[{"amsId":0,"amsSn":"19C06A610109584","amsType":3,"rfid":null,"slotId":"0","spoolId":10004295},{"amsId":0,"amsSn":"19C06A610109584","amsType":3,"rfid":null,"slotId":"2","spoolId":null}]}"#
    );

    // Capture C3a/C3b: empty devId / empty mappings still serialize and pass local validation
    let empty_mappings = SlotMappingsSyncParams {
        dev_id: "22E8BJ610801473".to_string(),
        mappings: Vec::new(),
    };
    assert_eq!(
        slot_mappings_sync_body(&empty_mappings).to_string(),
        r#"{"devId":"22E8BJ610801473","mappings":[]}"#
    );
    assert!(slot_mappings_valid(&empty_mappings));

    let empty_dev = SlotMappingsSyncParams {
        dev_id: String::new(),
        mappings: vec![make_slot_item()],
    };
    assert_eq!(
        slot_mappings_sync_body(&empty_dev).to_string(),
        r#"{"devId":"","mappings":[{"amsId":0,"amsSn":"19C06A610109584","amsType":3,"rfid":"C0150FF4913D492495F86923A61F8195","slotId":"1","spoolId":6498430}]}"#
    );
    assert!(slot_mappings_valid(&empty_dev));

    // Bisected stock 5 validation rejects
    let check = |mutate: fn(&mut SlotMappingItem)| {
        let mut it = make_slot_item();
        mutate(&mut it);
        slot_mappings_valid(&SlotMappingsSyncParams {
            dev_id: "22E8BJ610801473".to_string(),
            mappings: vec![it],
        })
    };
    assert!(check(|_| {}));
    assert!(!check(|i| i.ams_sn.clear()));
    assert!(!check(|i| i.slot_id.clear()));
    assert!(!check(|i| i.ams_id = -1));
    assert!(!check(|i| i.ams_type = -1));
    assert!(!check(|i| i.spool_id = -1));
    assert!(check(|i| {
        i.spool_id = 0;
        i.ams_type = 0;
    }));
}

#[test]
fn filament_body_ams_sync_keeps_empty_strings_and_zero_ints() {
    let p = AmsSyncParams {
        dev_id: "22E8BJ610801473".to_string(),
        items: vec![AmsSyncItem {
            ams_sn: "19C06A610109584".to_string(),
            slot_id: "1".to_string(),
            ams_id: 0,
            ams_type: 3,
            ..Default::default()
        }],
    };
    assert!(ams_sync_valid(&p));
    assert_eq!(
        ams_sync_body(&p).to_string(),
        r#"{"devId":"22E8BJ610801473","items":[{"RFID":"","amsId":0,"amsSn":"19C06A610109584","amsType":3,"color":"","colorType":0,"colors":[],"createNew":false,"filamentId":"","filamentName":"","filamentType":"","filamentVendor":"","isSupport":false,"netWeight":0,"note":"","slotId":"1","totalNetWeight":0,"trayIdName":""}]}"#
    );

    // Local rejection of empty devId or empty items (and CloudApi::sync_ams_filaments short-circuit)
    let bad_dev = AmsSyncParams {
        dev_id: String::new(),
        items: p.items.clone(),
    };
    let bad_items = AmsSyncParams {
        dev_id: "22E8BJ610801473".to_string(),
        items: Vec::new(),
    };
    assert!(!ams_sync_valid(&bad_dev));
    assert!(!ams_sync_valid(&bad_items));

    let api = CloudApi::new("global", "synthetic-token", "");
    assert!(api
        .sync_ams_filaments(&bad_dev)
        .unwrap_err()
        .to_string()
        .contains("-32"));
    assert!(api
        .sync_ams_filaments(&bad_items)
        .unwrap_err()
        .to_string()
        .contains("-32"));
}

#[test]
fn filament_body_soft_match_query_and_action_bodies() {
    // Capture S1: both keys present in devId-then-amsSn order
    assert_eq!(
        filament_v2_soft_match_pending_query_path("22E8BJ610801473", "OBNPROBEAMSSN"),
        "/v1/design-user-service/my/filament/v2/soft-match/pending?devId=22E8BJ610801473&amsSn=OBNPROBEAMSSN"
    );
    // Capture S2: empty values dropped
    assert_eq!(
        filament_v2_soft_match_pending_query_path("", ""),
        "/v1/design-user-service/my/filament/v2/soft-match/pending"
    );
    // Capture S3: amsSn-only with RFC3986 encoding
    assert_eq!(
        filament_v2_soft_match_pending_query_path("", "A B+C&d"),
        "/v1/design-user-service/my/filament/v2/soft-match/pending?amsSn=A%20B%2BC%26d"
    );

    // Action bodies keep all 3 keys including literal targetSpoolId: 0
    assert_eq!(
        soft_match_pending_action_body("accept", 999000001, 999000002).to_string(),
        r#"{"action":"accept","spoolId":999000001,"targetSpoolId":999000002}"#
    );
    assert_eq!(
        soft_match_pending_action_body("link_other", 999000001, 999000002).to_string(),
        r#"{"action":"link_other","spoolId":999000001,"targetSpoolId":999000002}"#
    );
    assert_eq!(
        soft_match_pending_action_body("create_new", 999000001, 999000002).to_string(),
        r#"{"action":"create_new","spoolId":999000001,"targetSpoolId":999000002}"#
    );
    assert_eq!(
        soft_match_pending_action_body("accept", 999000001, 0).to_string(),
        r#"{"action":"accept","spoolId":999000001,"targetSpoolId":0}"#
    );
}

// ===========================================================================
// 5. cloud_print_test.cpp wire pins + signing fail-closed
// ===========================================================================

#[test]
fn cloud_print_ams_mapping2_conversions_and_external_sentinel() {
    // Issue #48: -1 maps to External {amsId: 255, slotId: 0}, NOT {255, 255}.
    assert_eq!(AmsSlotPair::from_linear_index(-1), AmsSlotPair::EXTERNAL);
    assert_ne!(AmsSlotPair::AUTO, AmsSlotPair::EXTERNAL);

    let out = Value::Array(ams_mapping2_from_json_strings("[-1]", "")).to_string();
    assert_eq!(out, r#"[{"amsId":255,"slotId":0}]"#);

    let flat = ams_mapping2_from_json_strings("[0,1,4,-1]", "");
    assert_eq!(flat.len(), 4);
    assert_eq!(flat[0], json!({"amsId": 0, "slotId": 0}));
    assert_eq!(flat[1], json!({"amsId": 0, "slotId": 1}));
    assert_eq!(flat[2], json!({"amsId": 1, "slotId": 0}));
    assert_eq!(flat[3], json!({"amsId": 255, "slotId": 0}));

    // snake_case -> camelCase
    let snake = ams_mapping2_from_json_strings(
        "[-1]",
        r#"[{"ams_id":0,"slot_id":2},{"ams_id":1,"slot_id":0}]"#,
    );
    let snake_str = Value::Array(snake.clone()).to_string();
    assert!(!snake_str.contains("ams_id"));
    assert!(!snake_str.contains("slot_id"));
    assert_eq!(snake[0], json!({"amsId": 0, "slotId": 2}));
    assert_eq!(snake[1], json!({"amsId": 1, "slotId": 0}));

    // camelCase passthrough
    let camel = ams_mapping2_from_json_strings("[-1]", r#"[{"amsId":2,"slotId":3}]"#);
    assert_eq!(camel, vec![json!({"amsId": 2, "slotId": 3})]);

    // empty "[]" falls back to flat ams_mapping
    let fallback = ams_mapping2_from_json_strings("[0]", "[]");
    assert_eq!(fallback, vec![json!({"amsId": 0, "slotId": 0})]);
}

#[test]
fn cloud_print_task_body_and_lan_project_file_field_routing() {
    let info = ProjectInfo {
        project_id: "proj1".to_string(),
        model_id: "model1".to_string(),
        profile_id: "42".to_string(),
        upload_url: String::new(),
        upload_ticket: String::new(),
    };

    // Minimal body: optional keys omitted when unset; plate_index=0 clamps to 1; sequence_id=20001.
    let minimal_params = CloudPrintParams {
        dev_id: "DEV001".to_string(),
        task_name: "fallback_task".to_string(),
        plate_index: 0,
        use_ams: true, // alone does NOT synthesize amsMapping/amsMapping2
        extrude_cali_manual_mode: Some(-1),
        ..Default::default()
    };
    let min_body = build_create_task_body(&minimal_params, &info);
    assert_eq!(min_body["mode"], "cloud_file");
    assert_eq!(min_body["plateIndex"], 1);
    assert_eq!(min_body["title"], "fallback_task");
    assert_eq!(min_body["bedType"], "auto");
    assert_eq!(min_body["sequence_id"], "20001");
    assert_eq!(min_body["profileId"], 42);
    assert_eq!(min_body["useAms"], true);
    assert!(min_body.get("amsMapping").is_none());
    assert!(min_body.get("amsMapping2").is_none());
    assert!(min_body.get("nozzleMapping").is_none());
    assert!(min_body.get("designId").is_none());
    assert!(min_body.get("extrudeCaliManualMode").is_none());
    assert!(min_body.get("plateId").is_none());
    assert!(min_body.get("svcContext").is_none());

    // Maximal body: slicer_uid goes ONLY to project_file; queue_plate_id + svc_context go ONLY to /my/task.
    let max_params = CloudPrintParams {
        dev_id: "DEV001".to_string(),
        project_name: "MyProject".to_string(),
        task_name: "fallback".to_string(),
        plate_index: 3,
        bed_type: "pei".to_string(),
        use_lan_channel: true,
        use_ams: false,
        ams_mapping: vec![3, -1],
        nozzle_mapping: vec![7, 9],
        stl_design_id: 333444,
        extrude_cali_manual_mode: Some(1),
        ext_change_assist: true,
        timelapse_use_internal: true,
        slicer_uid: "OBNUIDAAAA1111".to_string(),
        svc_context: "OBNSVCCCC3333".to_string(),
        queue_plate_id: Some(9_988_776_655),
        ..Default::default()
    };
    let max_body = build_create_task_body(&max_params, &info);
    let max_str = max_body.to_string();
    assert_eq!(max_body["mode"], "lan_file");
    assert_eq!(max_body["title"], "MyProject");
    assert_eq!(max_body["bedType"], "pei");
    assert_eq!(max_body["cfg"], cfg_bitmask(true, true));
    assert_eq!(max_body["cfg"], "5");
    assert_eq!(max_body["amsMapping"], json!([3, -1]));
    assert_eq!(
        max_body["amsMapping2"],
        json!([{"amsId": 0, "slotId": 3}, {"amsId": 255, "slotId": 0}])
    );
    assert_eq!(max_body["nozzleMapping"], json!([7, 9]));
    assert_eq!(max_body["designId"], 333444);
    assert_eq!(max_body["extrudeCaliManualMode"], 1);
    assert_eq!(max_body["plateId"], 9_988_776_655u64);
    assert_eq!(max_body["svcContext"], "OBNSVCCCC3333");
    assert!(!max_str.contains("OBNUIDAAAA1111"));
    assert!(!max_str.contains("slicerUid"));

    // LAN project_file carries slicer_uid, omits svc_context and queue_plate_id.
    let pf_raw = build_project_file_payload(20001, &max_params, "slot.3mf", "ftp://slot.3mf", "");
    assert!(pf_raw.contains("OBNUIDAAAA1111"));
    assert!(!pf_raw.contains("OBNSVCCCC3333"));
    assert!(!pf_raw.contains("9988776655"));

    // project_file emits ams_mapping: [] even when use_ams=true and mapping is empty.
    let pf_empty_ams: Value = serde_json::from_str(&build_project_file_payload(
        20002,
        &minimal_params,
        "slot.3mf",
        "",
        "md5val",
    ))
    .unwrap();
    assert_eq!(pf_empty_ams["print"]["use_ams"], true);
    assert_eq!(pf_empty_ams["print"]["ams_mapping"], json!([]));
    assert!(pf_empty_ams["print"].get("url").is_none());
    assert_eq!(pf_empty_ams["print"]["md5"], "md5val");
}

#[test]
fn cloud_print_format_upload_info_and_md5_file_hex_upper() {
    assert_eq!(format_upload_info(0, 1_195_684), "0.0K/1.1M");
    assert_eq!(format_upload_info(1_195_684, 1_195_684), "1.1M/1.1M");
    assert_eq!(format_upload_info(0, 241_613), "0.0K/0.2M");
    assert_eq!(format_upload_info(241_613, 241_613), "0.2M/0.2M");
    assert_eq!(format_upload_info(104_857, 1_195_684), "0.1M/1.1M");

    let path = unique_temp_file("md5");
    std::fs::write(&path, b"hello").unwrap();
    assert_eq!(
        md5_file_hex_upper(&path),
        "5D41402ABC4B2A76B9719D911017C592"
    );
    std::fs::write(&path, b"").unwrap();
    assert_eq!(
        md5_file_hex_upper(&path),
        "D41D8CD98F00B204E9800998ECF8427E"
    );
    let _ = std::fs::remove_file(&path);
    assert!(md5_file_hex_upper(&path).is_empty());
}

#[test]
fn signing_fails_closed_when_secured_without_device_cert() {
    let key_pem = include_str!("fixtures/test_slicer_key.pem");
    let cert_pem = include_str!("fixtures/test_slicer_cert.pem");
    let creds = SlicerCredentials {
        cert_pem: Some(cert_pem.to_string()),
        key_pem: Some(key_pem.to_string()),
        crl_pem: None,
        ..Default::default()
    };

    // A command with `url`/`param` (`project_file`) on a secured printer MUST fail closed
    // when device_cert_pem is missing instead of emitting cleartext rejected with 84033545.
    let project_file = r#"{"print":{"command":"project_file","param":"Metadata/plate_1.gcode","url":"ftp://job.gcode.3mf","sequence_id":"1"}}"#;
    let err = maybe_sign_ex(project_file, &creds, None, true).unwrap_err();
    assert!(
        err.to_string().contains("device certificate"),
        "expected fail-closed device cert error, got: {err}"
    );

    // Commands without encrypted fields (`pause`) still sign cleanly without device cert.
    let pause_cmd = r#"{"print":{"command":"pause","sequence_id":"2"}}"#;
    let signed_pause = maybe_sign_ex(pause_cmd, &creds, None, true).unwrap();
    assert!(signed_pause.contains("\"sign_string\""));

    // Providing a device cert allows secured encryption + signing to succeed.
    let signed_pf = maybe_sign_ex(project_file, &creds, Some(cert_pem), true).unwrap();
    assert!(signed_pf.contains("\"url_enc\""));
    assert!(!signed_pf.contains("\"url\":"));
    assert!(signed_pf.contains("\"sign_string\""));
}

// ===========================================================================
// 6. oss_sign_test.cpp (all 7 cases)
// ===========================================================================

#[test]
fn oss_sign_sha256_hmac_sigv4_key_and_base64() {
    // FIPS 180-2 SHA-256
    assert_eq!(
        sha256_hex(b""),
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
    assert_eq!(
        sha256_hex(b"abc"),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );

    // RFC 4231 test case 2 (HMAC-SHA256) and RFC 2202 test case 2 (HMAC-SHA1)
    assert_eq!(
        hex_lower(&hmac_sha256(b"Jefe", b"what do ya want for nothing?")),
        "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
    );
    assert_eq!(
        hex_lower(&hmac_sha1(b"Jefe", b"what do ya want for nothing?")),
        "effcdf6ae5eb2fa2d27416d5f184df9c259a7c79"
    );

    // AWS SigV4 signing key example
    let key = aws_sigv4_signing_key(
        "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY",
        "20120215",
        "us-east-1",
        "iam",
    );
    assert_eq!(
        hex_lower(&key),
        "f4780e2d9f65fa895f9c67b32ce1baf0b0d8a43505a000a1a9e090d414db404d"
    );

    // Base64
    assert_eq!(base64_encode(b""), "");
    assert_eq!(base64_encode(b"f"), "Zg==");
    assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
}

#[test]
fn oss_sign_parse_config_and_put_headers() {
    let json = r#"{
        "endpoint": "https://bucket.s3.us-east-1.amazonaws.com",
        "accessKeyId": "AKIDEXAMPLE",
        "accessKeySecret": "SECRET",
        "securityToken": "TOKEN",
        "expiration": "2026-01-01T00:00:00Z",
        "bucketName": "bucket",
        "cdnUrl": "https://cdn.example.com"
    }"#;
    let c = parse_oss_config(json);
    assert!(c.ok);
    assert_eq!(c.endpoint, "https://bucket.s3.us-east-1.amazonaws.com");
    assert_eq!(c.access_key_id, "AKIDEXAMPLE");
    assert_eq!(c.access_key_secret, "SECRET");
    assert_eq!(c.security_token, "TOKEN");
    assert_eq!(c.bucket, "bucket");
    assert_eq!(c.cdn_url, "https://cdn.example.com");
    assert!(!is_aliyun_oss(&c));

    assert!(!parse_oss_config("{}").ok);

    let ali = parse_oss_config(
        r#"{"endpoint":"https://b.oss-cn-hangzhou.aliyuncs.com","accessKeyId":"A","accessKeySecret":"S"}"#,
    );
    assert!(ali.ok);
    assert!(is_aliyun_oss(&ali));

    // AWS SigV4 PUT headers
    let sigv4_creds = OssCredentials {
        access_key_id: "AKIDEXAMPLE".to_string(),
        access_key_secret: "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY".to_string(),
        security_token: "TOKEN".to_string(),
        region: "us-east-1".to_string(),
        ok: true,
        ..Default::default()
    };
    let h = aws_sigv4_put_headers(
        &sigv4_creds,
        "bucket.s3.us-east-1.amazonaws.com",
        "/rating/1/2/pic.jpg",
        "image/jpeg",
        b"hello",
        "20260712T000000Z",
        "20260712",
    );
    let auth = h.get("Authorization").unwrap();
    assert!(auth
        .starts_with("AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20260712/us-east-1/s3/aws4_request"));
    assert!(
        auth.contains("SignedHeaders=host;x-amz-content-sha256;x-amz-date;x-amz-security-token")
    );
    assert!(auth.contains("Signature="));
    assert_eq!(h["x-amz-content-sha256"], sha256_hex(b"hello"));
    assert_eq!(h["x-amz-date"], "20260712T000000Z");
    assert_eq!(h["x-amz-security-token"], "TOKEN");
    assert_eq!(h["Content-Type"], "image/jpeg");

    // Determinism & payload sensitivity
    let h2 = aws_sigv4_put_headers(
        &sigv4_creds,
        "bucket.s3.us-east-1.amazonaws.com",
        "/rating/1/2/pic.jpg",
        "image/jpeg",
        b"hello",
        "20260712T000000Z",
        "20260712",
    );
    assert_eq!(h2["Authorization"], *auth);
    let h3 = aws_sigv4_put_headers(
        &sigv4_creds,
        "bucket.s3.us-east-1.amazonaws.com",
        "/rating/1/2/pic.jpg",
        "image/jpeg",
        b"other",
        "20260712T000000Z",
        "20260712",
    );
    assert_ne!(h3["Authorization"], *auth);

    // Aliyun OSS V1 PUT headers
    let ali_creds = OssCredentials {
        endpoint: "https://b.oss-cn-hangzhou.aliyuncs.com".to_string(),
        access_key_id: "AKID".to_string(),
        access_key_secret: "SECRET".to_string(),
        security_token: "STS".to_string(),
        bucket: "b".to_string(),
        ok: true,
        ..Default::default()
    };
    let ah = aliyun_oss_put_headers(
        &ali_creds,
        "/b/rating/1/2/pic.jpg",
        "image/jpeg",
        "Sun, 12 Jul 2026 00:00:00 GMT",
    );
    assert!(ah["Authorization"].starts_with("OSS AKID:"));
    assert_eq!(ah["Date"], "Sun, 12 Jul 2026 00:00:00 GMT");
    assert_eq!(ah["Content-Type"], "image/jpeg");
    assert_eq!(ah["x-oss-security-token"], "STS");
}

// ===========================================================================
// 7. http_redact_test.cpp (all 6 cases)
// ===========================================================================

#[test]
fn http_redact_secret_headers_matches_obn() {
    assert_eq!(
        redact_secret_headers(
            "GET /v1/user-service/my/profile HTTP/2\r\n\
             Host: api.bambulab.com\r\n\
             Authorization: Bearer eyJhbGciOi.secret.token\r\n\
             Accept: application/json\r\n\
             \r\n"
        ),
        "GET /v1/user-service/my/profile HTTP/2\r\n\
         Host: api.bambulab.com\r\n\
         Authorization: Bearer <redacted 23 bytes>\r\n\
         Accept: application/json\r\n\
         \r\n"
    );

    assert_eq!(
        redact_secret_headers("authorization: AWS4-HMAC-SHA256 Credential=AKIA/x, Signature=abc"),
        "authorization: AWS4-HMAC-SHA256 <redacted 32 bytes>"
    );

    assert_eq!(
        redact_secret_headers(
            "x-amz-security-token: FQoGZXIvYXdzEJr\n\
             X-OSS-Security-Token: CAIS8gF1q6Ft5B2y\n\
             Cookie: token=abc; other=1\n\
             Set-Cookie: sid=xyz; HttpOnly\n\
             x-bbl-device-security-sign: c2lnbmF0dXJl\n"
        ),
        "x-amz-security-token: <redacted 15 bytes>\n\
         X-OSS-Security-Token: <redacted 16 bytes>\n\
         Cookie: <redacted 18 bytes>\n\
         Set-Cookie: <redacted 17 bytes>\n\
         x-bbl-device-security-sign: <redacted 12 bytes>\n"
    );

    let benign = "Content-Type: application/json\r\n\
                  X-BBL-Client-Name: OrcaSlicer\r\n\
                  X-Authorization-Hint: none\r\n\
                  HTTP/2 200\r\n";
    assert_eq!(redact_secret_headers(benign), benign);

    assert_eq!(redact_secret_headers(""), "");
    assert_eq!(redact_secret_headers("Authorization:"), "Authorization:");
    assert_eq!(
        redact_secret_headers("Authorization: Bearer"),
        "Authorization: <redacted 6 bytes>"
    );
}
