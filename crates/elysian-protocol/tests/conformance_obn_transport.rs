//! Upstream Open Bamboo Networking (OBN) transport, HMS filter, remote naming, print URLs,
//! 3MF metadata/title/cover matching, auth persistence, cert store, FTPS parser, SSDP parser,
//! and pure-Rust Agora AES-256-GCM2 / RDT conformance suite.
//!
//! Ports (hermetically, zero network access):
//! - `hms_filter_test.cpp` (all 9 cases)
//! - `remote_name_test.cpp`
//! - `print_url_test.cpp`
//! - `model_metadata_test.cpp`, `model_title_test.cpp`, `cover_cache_test.cpp`
//! - `auth_persist_test.cpp` (all 7 cases incl. Unix 0600 perms)
//! - `cert_store_test.cpp` (all 6 cases)
//! - `ftps_parse_test.cpp` (all 9 functions + 15 PASV checks)
//! - `ssdp_listener_test.cpp` (all 12 synthetic SSDP fixtures)
//! - Pure-Rust Agora AES-256-GCM2 + RDT ctrl hello tests

use std::io::{Cursor, Write};
use std::sync::atomic::{AtomicU64, Ordering};

use elysian_protocol::cloud_print::{
    build_brtc_emmc_url, build_file_url, build_ftp_remote_path, build_ftp_url,
    choose_lan_upload_transport, dest_name_for_send_gcode, pick_remote_name, LanUploadTransport,
};
use elysian_protocol::{
    agora_rdt_ctrl_hello, agora_rdt_hello, decrypt_gcm2_packet, derive_gcm2_key, encode_rdt_frame,
    encrypt_gcm2_packet, encryption_salt, makerworld_design_id_from_3mf, match_model_by_title,
    model_title_from_3dmodel, parse_ls_line, parse_pasv_reply, parse_ssdp, plates_from_slice_info,
    read_3mf_entry, strip_mqtt_verify_hms_json, to_device_info_json, try_filter_hms_code,
    xml_metadata_value, AuthSession, AuthStore, CoverFileCandidate, DeviceCertCache,
    EncryptionConfig, ENCRYPTION_AES_256_GCM2, HMS_CODE_MQTT_VERIFY_FAILED, RDT_MTYPE_CTRL,
    RDT_MTYPE_VIDEO,
};
use serde_json::Value;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

fn unique_temp_dir(tag: &str) -> std::path::PathBuf {
    let n = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "elysian_obn_transport_{tag}_{}_{n}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn make_zip_bytes(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut cur = Cursor::new(Vec::new());
    {
        let mut zw = zip::ZipWriter::new(&mut cur);
        let opts = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        for (name, data) in entries {
            zw.start_file(*name, opts).unwrap();
            zw.write_all(data).unwrap();
        }
        zw.finish().unwrap();
    }
    cur.into_inner()
}

// ===========================================================================
// 1. hms_filter_test.cpp (all 9 cases)
// ===========================================================================

fn hms_len(json: &str) -> usize {
    let v: Value = serde_json::from_str(json).unwrap();
    v["hms"].as_array().unwrap().len()
}

#[test]
fn hms_filter_all_9_cases() {
    // 1. Strips the matching code, keeps every other entry and field.
    let s1 = r#"{"print":{"command":"push_status"},"hms":[{"code":65543,"msg":"MQTT verification failure"},{"code":12345,"msg":"keep"}]}"#;
    let out1 = strip_mqtt_verify_hms_json(s1);
    assert!(!out1.contains("65543"));
    assert!(out1.contains("12345"));
    assert!(out1.contains("push_status"));
    assert_eq!(hms_len(&out1), 1);

    // 2. Non-object entries survive; only objects are code-matched.
    let out2 = try_filter_hms_code(
        r#"{"hms":[42,{"code":65543}]}"#,
        HMS_CODE_MQTT_VERIFY_FAILED,
    );
    let v2: Value = serde_json::from_str(&out2).unwrap();
    assert_eq!(v2["hms"].as_array().unwrap().len(), 1);
    assert_eq!(v2["hms"][0], 42);

    // 3. No-op when the frame carries no matching code.
    let s3 = r#"{"hms":[{"code":12345}]}"#;
    assert_eq!(strip_mqtt_verify_hms_json(s3), s3);

    // 4. No-op when the frame has no hms key at all.
    let s4 = r#"{"print":{"code":65543}}"#;
    assert_eq!(strip_mqtt_verify_hms_json(s4), s4);

    // 5. No-op on an unterminated array — never rewrites blindly.
    let s5 = r#"{"hms":[{"code":65543"#;
    assert_eq!(strip_mqtt_verify_hms_json(s5), s5);

    // 6. Removing the last entry leaves an empty array, still valid JSON.
    let out6 = strip_mqtt_verify_hms_json(r#"{"hms":[{"code":65543}]}"#);
    assert_eq!(hms_len(&out6), 0);

    // 7. A nested array must not truncate the span or the trailing field.
    let out7 = strip_mqtt_verify_hms_json(r#"{"hms":[[],{"code":65543}],"tail":1}"#);
    let v7: Value = serde_json::from_str(&out7).unwrap();
    assert_eq!(v7["hms"].as_array().unwrap().len(), 1);
    assert!(v7["hms"][0].is_array());
    assert_eq!(v7["tail"], 1);

    // 8. A ']' inside a string is not the end of the array.
    let out8 = strip_mqtt_verify_hms_json(
        r#"{"hms":[{"code":65543,"note":"a]b"},{"code":9,"note":"keep]"}],"after":1}"#,
    );
    let v8: Value = serde_json::from_str(&out8).unwrap();
    assert_eq!(v8["hms"].as_array().unwrap().len(), 1);
    assert_eq!(v8["hms"][0]["code"], 9);
    assert_eq!(v8["hms"][0]["note"], "keep]");
    assert_eq!(v8["after"], 1);

    // 9. A string value "hms" before the real key is not the array.
    let out9 = strip_mqtt_verify_hms_json(r#"{"note":"hms","hms":[{"code":65543}],"after":1}"#);
    let v9: Value = serde_json::from_str(&out9).unwrap();
    assert_eq!(v9["hms"].as_array().unwrap().len(), 0);
    assert_eq!(v9["note"], "hms");
    assert_eq!(v9["after"], 1);
}

// ===========================================================================
// 2. remote_name_test.cpp & print_url_test.cpp
// ===========================================================================

#[test]
fn remote_name_and_print_url_helpers() {
    // dest_name_for_send_gcode
    assert_eq!(dest_name_for_send_gcode("verify_job"), "verify_job");
    assert_eq!(dest_name_for_send_gcode("obn_probe_bare"), "obn_probe_bare");
    assert_eq!(
        dest_name_for_send_gcode("obn_probe_bare.gcode.3mf"),
        "obn_probe_bare.gcode.3mf"
    );
    assert_eq!(dest_name_for_send_gcode(""), "");
    assert_eq!(dest_name_for_send_gcode("foo/bar"), "foo_bar");

    // pick_remote_name
    assert_eq!(
        pick_remote_name("my-print", "", "/tmp/plate.gcode.3mf"),
        "my-print.gcode.3mf"
    );
    assert_eq!(
        pick_remote_name("", "task-only", "/tmp/plate.gcode.3mf"),
        "task-only.gcode.3mf"
    );
    assert_eq!(
        pick_remote_name("foo.gcode.3mf", "", "/tmp/plate.gcode.3mf"),
        "foo.gcode.3mf"
    );
    assert_eq!(
        pick_remote_name("", "", "/path/to/export.gcode.3mf"),
        "export.gcode.3mf"
    );
    assert_eq!(pick_remote_name("", "", ""), "print.gcode.3mf");

    // build_ftp_remote_path
    assert_eq!(build_ftp_remote_path("", "job.gcode.3mf"), "/job.gcode.3mf");
    assert_eq!(
        build_ftp_remote_path("cache", "job.gcode.3mf"),
        "/cache/job.gcode.3mf"
    );
    assert_eq!(
        build_ftp_remote_path("/cache/", "job.gcode.3mf"),
        "/cache/job.gcode.3mf"
    );

    // print_url_test.cpp
    assert_eq!(
        build_brtc_emmc_url("foo.gcode.3mf"),
        "brtc://emmc/foo.gcode.3mf"
    );
    assert_eq!(
        build_brtc_emmc_url("/foo.gcode.3mf"),
        "brtc://emmc/foo.gcode.3mf"
    );
    assert_eq!(
        build_file_url("/media/usb0/foo.gcode.3mf"),
        "file:///media/usb0/foo.gcode.3mf"
    );
    assert_eq!(
        build_file_url("media/usb0/foo.gcode.3mf"),
        "file:///media/usb0/foo.gcode.3mf"
    );
    assert_eq!(build_ftp_url("/foo.gcode.3mf"), "ftp://foo.gcode.3mf");
    assert_eq!(build_ftp_url("foo.gcode.3mf"), "ftp://foo.gcode.3mf");

    assert_eq!(
        choose_lan_upload_transport(true, false, None),
        LanUploadTransport::Brtc6000
    );
    assert_eq!(
        choose_lan_upload_transport(false, false, None),
        LanUploadTransport::Ftps990
    );
}

// ===========================================================================
// 3. model_metadata_test.cpp + model_title_test.cpp + cover_cache_test.cpp
// ===========================================================================

fn studio_model_xml(extra: &str) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <model unit=\"millimeter\" xml:lang=\"en-US\" xmlns=\"http://schemas.microsoft.com/3dmanufacturing/core/2015/02\">\n\
          <metadata name=\"Application\">BambuStudio-02.08.04.57</metadata>\n\
          <metadata name=\"BambuStudio:3mfVersion\">1</metadata>\n\
          {extra}\n\
          <resources/>\n <build/>\n</model>\n"
    )
}

#[test]
fn model_metadata_and_makerworld_design_id() {
    let xml = studio_model_xml(
        "<!-- <metadata name=\"DesignModelId\">commented</metadata> -->\n\
         <metadata name=\"Designer\"></metadata>\n\
         <metadata name=\"Copyright\"/>\n\
         <metadata name=\"Description\">a &amp; b &#x263A;</metadata>\n\
         <metadata name=\"DesignModelId\">USeb7cfca8b03a55</metadata>",
    );
    assert_eq!(
        xml_metadata_value(&xml, "DesignModelId"),
        "USeb7cfca8b03a55"
    );
    assert_eq!(
        xml_metadata_value(&xml, "Application"),
        "BambuStudio-02.08.04.57"
    );
    assert_eq!(xml_metadata_value(&xml, "Description"), "a & b \u{263A}");
    assert!(xml_metadata_value(&xml, "Designer").is_empty());
    assert!(xml_metadata_value(&xml, "Copyright").is_empty());
    assert!(xml_metadata_value(&xml, "DesignProfileId").is_empty());
    assert!(xml_metadata_value(
        &studio_model_xml("<!-- <metadata name=\"DesignModelId\">x</metadata> -->"),
        "DesignModelId"
    )
    .is_empty());
    assert!(xml_metadata_value("", "Title").is_empty());

    let dir = unique_temp_dir("model_meta");
    let mw_path = dir.join("makerworld.gcode.3mf");
    let mw_xml = studio_model_xml(
        "<metadata name=\"DesignModelId\">USeb7cfca8b03a55</metadata>\n\
         <metadata name=\"DesignProfileId\">1058875782</metadata>",
    );
    let mw_bytes = make_zip_bytes(&[
        ("Metadata/plate_1.png", &[b'p'; 64]),
        ("3D/3dmodel.model", mw_xml.as_bytes()),
        ("Metadata/slice_info.config", b"<config/>"),
    ]);
    std::fs::write(&mw_path, &mw_bytes).unwrap();
    assert_eq!(
        makerworld_design_id_from_3mf(&mw_path).unwrap(),
        "USeb7cfca8b03a55"
    );
    assert_eq!(
        read_3mf_entry(&mw_bytes, "Metadata/slice_info.config")
            .unwrap()
            .unwrap(),
        b"<config/>"
    );
    assert!(read_3mf_entry(&mw_bytes, "Metadata/missing.bin")
        .unwrap()
        .is_none());

    // Local project without DesignModelId -> Ok("")
    let local_path = dir.join("local.gcode.3mf");
    let local_xml = studio_model_xml("<metadata name=\"DesignerUserId\">3575315859</metadata>");
    std::fs::write(
        &local_path,
        make_zip_bytes(&[("3D/3dmodel.model", local_xml.as_bytes())]),
    )
    .unwrap();
    assert_eq!(makerworld_design_id_from_3mf(&local_path).unwrap(), "");

    // Unreadable cases: missing 3D/3dmodel.model, non-zip, missing file -> Err
    let no_model = dir.join("no-model.3mf");
    std::fs::write(
        &no_model,
        make_zip_bytes(&[("Metadata/plate_1.png", b"png")]),
    )
    .unwrap();
    assert!(makerworld_design_id_from_3mf(&no_model).is_err());

    let not_zip = dir.join("not-a-zip.3mf");
    std::fs::write(&not_zip, b"G28\nG1 X0\n").unwrap();
    assert!(makerworld_design_id_from_3mf(&not_zip).is_err());
    assert!(makerworld_design_id_from_3mf(&dir.join("missing.3mf")).is_err());

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn model_title_entities_attributes_comments_and_matching() {
    let title_of = |el: &str| model_title_from_3dmodel(&studio_model_xml(el));

    assert_eq!(
        title_of("<metadata name=\"Title\">Shelf bracket</metadata>"),
        "Shelf bracket"
    );
    assert_eq!(
        title_of(
            "<metadata name=\"Title\">Nuts &amp; bolts &lt;M3&gt; &quot;v2&quot; &apos;x&apos;</metadata>"
        ),
        "Nuts & bolts <M3> \"v2\" 'x'"
    );
    assert_eq!(
        title_of("<metadata name=\"Title\">&#20013;&#x6587; &#xe9;</metadata>"),
        "\u{4E2D}\u{6587} \u{00E9}"
    );
    // Invalid / unknown entities kept verbatim
    assert_eq!(
        title_of("<metadata name=\"Title\">A &nbsp; B &#0; C &#xd800; D & E</metadata>"),
        "A &nbsp; B &#0; C &#xd800; D & E"
    );
    // CDATA literal
    assert_eq!(
        title_of("<metadata name=\"Title\"><![CDATA[a &amp; <b>]]> c</metadata>"),
        "a &amp; <b> c"
    );
    // Attribute shapes & look-alikes
    assert_eq!(
        title_of("<metadata type=\"xs:string\" name='Title'>Quoted</metadata>"),
        "Quoted"
    );
    assert_eq!(
        title_of("<metadata name = \"Title\">Spaced</metadata>"),
        "Spaced"
    );
    assert_eq!(
        title_of("<metadata note=\"a>b\" name=\"Title\">After gt</metadata>"),
        "After gt"
    );
    assert!(title_of("<metadata name=\"SubTitle\">no</metadata>").is_empty());
    assert!(title_of("<metadata xname=\"Title\">no</metadata>").is_empty());
    assert!(title_of("<metadata type=\"x name='Title'\">no</metadata>").is_empty());
    assert_eq!(
        model_title_from_3dmodel(
            "<metadatagroup name=\"Title\">no</metadatagroup><metadata name=\"Title\">yes</metadata>"
        ),
        "yes"
    );
    // Comments & CDATA outside Title skipped
    assert_eq!(
        model_title_from_3dmodel(
            "<model><!-- <metadata name=\"Title\">Wrong</metadata> --><metadata name=\"Title\">Actual</metadata></model>"
        ),
        "Actual"
    );
    assert_eq!(
        model_title_from_3dmodel(
            "<model><![CDATA[<metadata name=\"Title\">Wrong</metadata>]]><metadata name=\"Title\">Actual</metadata></model>"
        ),
        "Actual"
    );
    assert_eq!(
        title_of("<metadata name=\"Title\">Act<!-- x -->ual</metadata>"),
        "Actual"
    );
    // Empty / missing / truncated
    assert!(title_of("<metadata name=\"Title\"></metadata>").is_empty());
    assert!(title_of("<metadata name=\"Title\"/>").is_empty());
    assert!(model_title_from_3dmodel("").is_empty());
    assert!(model_title_from_3dmodel("<metadata name=\"Title\">cut off").is_empty());
    assert!(model_title_from_3dmodel("<metadata name=\"Title\"").is_empty());
    assert!(model_title_from_3dmodel("<!-- <metadata name=\"Title\">x").is_empty());

    // plates_from_slice_info
    let slice_xml = r#"<config><plate><metadata key="index" value="1"/></plate><plate><metadata key="index" value="3"/></plate></config>"#;
    assert_eq!(plates_from_slice_info(slice_xml), vec![1, 3]);

    // match_model_by_title: newest-first, dedup across storages, plate match
    let candidates = vec![
        CoverFileCandidate {
            storage: "sdcard".to_string(),
            path: "/old.gcode.3mf".to_string(),
            mtime: 100,
        },
        CoverFileCandidate {
            storage: "internal".to_string(),
            path: "/new.gcode.3mf".to_string(),
            mtime: 200,
        },
        CoverFileCandidate {
            storage: "sdcard".to_string(),
            path: "/new.gcode.3mf".to_string(),
            mtime: 150,
        },
    ];
    let mut visited = Vec::new();
    let hit = match_model_by_title(
        &candidates,
        "Benchy",
        2,
        |path, storage| {
            visited.push((storage.to_string(), path.to_string()));
            match path {
                "/new.gcode.3mf" | "/old.gcode.3mf" => Some("Benchy".to_string()),
                _ => None,
            }
        },
        |path| match path {
            "/new.gcode.3mf" => vec![1], // lacks plate 2
            "/old.gcode.3mf" => vec![1, 2],
            _ => Vec::new(),
        },
    )
    .unwrap();
    assert_eq!(hit.path, "/old.gcode.3mf");
    // /new.gcode.3mf must only be read once (deduped across storages)
    assert_eq!(
        visited
            .iter()
            .filter(|(_, p)| p == "/new.gcode.3mf")
            .count(),
        1
    );
}

// ===========================================================================
// 4. auth_persist_test.cpp (all 7 cases incl. Unix 0600 perms)
// ===========================================================================

#[test]
fn auth_persist_firmware_beta_legacy_clear_and_private_perms() {
    // Default is false
    assert!(!AuthSession::default().firmware_beta_open);

    let dir = unique_temp_dir("auth");

    // Persist true
    let p_true = dir.join("beta_true.json");
    {
        let mut store = AuthStore::new(&p_true);
        store
            .set(AuthSession {
                access_token: "tok".to_string(),
                user_id: "123".to_string(),
                firmware_beta_open: true,
                ..Default::default()
            })
            .unwrap();
    }
    {
        let mut store = AuthStore::new(&p_true);
        store.load().unwrap();
        let s = store.snapshot();
        assert!(s.firmware_beta_open);
        assert_eq!(s.access_token, "tok");
        assert_eq!(s.user_id, "123");
    }

    // Persist false
    let p_false = dir.join("beta_false.json");
    {
        let mut store = AuthStore::new(&p_false);
        store
            .set(AuthSession {
                access_token: "tok2".to_string(),
                user_id: "456".to_string(),
                firmware_beta_open: false,
                ..Default::default()
            })
            .unwrap();
    }
    {
        let mut store = AuthStore::new(&p_false);
        store.load().unwrap();
        assert!(!store.snapshot().firmware_beta_open);
    }

    // update_firmware_beta toggles without disturbing other fields
    let p_upd = dir.join("update_beta.json");
    {
        let mut store = AuthStore::new(&p_upd);
        store
            .set(AuthSession {
                access_token: "tok3".to_string(),
                user_id: "789".to_string(),
                firmware_beta_open: false,
                ..Default::default()
            })
            .unwrap();
        store.update_firmware_beta(true).unwrap();
        assert!(store.snapshot().firmware_beta_open);
        assert_eq!(store.snapshot().access_token, "tok3");
        store.update_firmware_beta(false).unwrap();
        assert!(!store.snapshot().firmware_beta_open);
    }
    {
        let mut store2 = AuthStore::new(&p_upd);
        store2.load().unwrap();
        assert!(!store2.snapshot().firmware_beta_open);
        assert_eq!(store2.snapshot().access_token, "tok3");
    }

    // Legacy JSON without firmware_beta_open loads with false
    let p_legacy = dir.join("legacy.json");
    std::fs::write(
        &p_legacy,
        r#"{
          "region": "GLOBAL",
          "account": "user@example.com",
          "access_token": "legacytok",
          "refresh_token": "",
          "expires_at": "2099-01-01T00:00:00Z",
          "user_id": "999",
          "user_name": "Test User",
          "nick_name": "",
          "avatar": ""
        }"#,
    )
    .unwrap();
    {
        let mut store = AuthStore::new(&p_legacy);
        store.load().unwrap();
        let s = store.snapshot();
        assert_eq!(s.access_token, "legacytok");
        assert_eq!(s.user_id, "999");
        assert!(!s.firmware_beta_open);
    }

    // clear() resets beta and token
    let p_clear = dir.join("clear.json");
    {
        let mut store = AuthStore::new(&p_clear);
        store
            .set(AuthSession {
                access_token: "tok4".to_string(),
                user_id: "111".to_string(),
                firmware_beta_open: true,
                ..Default::default()
            })
            .unwrap();
        store.clear().unwrap();
        assert!(!store.snapshot().firmware_beta_open);
        assert!(store.snapshot().access_token.is_empty());
    }

    // Unix 0600 permissions even when a stale world-readable .tmp exists
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let p_priv = dir.join("perms.json");
        let p_tmp = dir.join("perms.json.tmp");
        std::fs::write(&p_tmp, b"stale").unwrap();
        std::fs::set_permissions(&p_tmp, std::fs::Permissions::from_mode(0o644)).unwrap();

        let mut store = AuthStore::new(&p_priv);
        store
            .set(AuthSession {
                access_token: "secret".to_string(),
                user_id: "1".to_string(),
                ..Default::default()
            })
            .unwrap();
        let mode = std::fs::metadata(&p_priv).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        assert!(!p_tmp.exists());
    }

    let _ = std::fs::remove_dir_all(&dir);
}

// ===========================================================================
// 5. cert_store_test.cpp (all 6 cases)
// ===========================================================================

fn der_tlv(tag: u8, content: &[u8]) -> Vec<u8> {
    let mut out = vec![tag];
    let len = content.len();
    if len < 0x80 {
        out.push(len as u8);
    } else if len <= 0xFF {
        out.push(0x81);
        out.push(len as u8);
    } else {
        out.push(0x82);
        out.push((len >> 8) as u8);
        out.push((len & 0xFF) as u8);
    }
    out.extend_from_slice(content);
    out
}

/// Build a minimal syntactically valid X.509v3 PEM wrapping an RSA public key SPKI
/// (for hermetic cert-store unit testing without OpenSSL CLI).
fn make_test_x509_pem(spki_der: &[u8], cn: &str) -> String {
    use base64::Engine;
    // version [0] EXPLICIT INTEGER 2 (v3)
    let version = der_tlv(0xA0, &der_tlv(0x02, &[0x02]));
    // serialNumber INTEGER 1
    let serial = der_tlv(0x02, &[0x01]);
    // sha256WithRSAEncryption AlgorithmIdentifier
    let sig_alg = der_tlv(
        0x30,
        &[
            0x06, 0x09, 0x2A, 0x86, 0x48, 0x86, 0xF7, 0x0D, 0x01, 0x01, 0x0B, 0x05, 0x00,
        ],
    );
    // RDNSequence { SET { SEQUENCE { OID CN, UTF8String cn } } }
    let mut atv = vec![0x06, 0x03, 0x55, 0x04, 0x03];
    atv.extend_from_slice(&der_tlv(0x0C, cn.as_bytes()));
    let name = der_tlv(0x30, &der_tlv(0x31, &der_tlv(0x30, &atv)));
    // Validity: 20260101000000Z .. 20350101000000Z
    let mut val = der_tlv(0x17, b"260101000000Z");
    val.extend_from_slice(&der_tlv(0x17, b"350101000000Z"));
    let validity = der_tlv(0x30, &val);

    let mut tbs_body = Vec::new();
    tbs_body.extend_from_slice(&version);
    tbs_body.extend_from_slice(&serial);
    tbs_body.extend_from_slice(&sig_alg);
    tbs_body.extend_from_slice(&name);
    tbs_body.extend_from_slice(&validity);
    tbs_body.extend_from_slice(&name);
    tbs_body.extend_from_slice(spki_der);
    let tbs = der_tlv(0x30, &tbs_body);

    // Dummy 16-byte signature BIT STRING (x509-parser only extracts SPKI)
    let mut sig_bits = vec![0x00];
    sig_bits.extend_from_slice(&[0xAA; 16]);
    let sig = der_tlv(0x03, &sig_bits);

    let mut cert_body = Vec::new();
    cert_body.extend_from_slice(&tbs);
    cert_body.extend_from_slice(&sig_alg);
    cert_body.extend_from_slice(&sig);
    let cert_der = der_tlv(0x30, &cert_body);

    let b64 = base64::engine::general_purpose::STANDARD.encode(&cert_der);
    let mut pem = String::from("-----BEGIN CERTIFICATE-----\n");
    for chunk in b64.as_bytes().chunks(64) {
        pem.push_str(std::str::from_utf8(chunk).unwrap());
        pem.push('\n');
    }
    pem.push_str("-----END CERTIFICATE-----\n");
    pem
}

#[test]
fn cert_store_all_6_obn_cases() {
    use rsa::pkcs8::EncodePublicKey;
    let dir = unique_temp_dir("cert_store");
    std::fs::create_dir_all(dir.join("certs")).unwrap();

    // Cert A: bundled test fixture
    let pem_a = include_str!("fixtures/test_slicer_cert.pem").to_string();
    // Cert B: freshly generated distinct synthetic RSA-1024 key wrapped in X.509 PEM
    let mut rng = rand::thread_rng();
    let priv_b = rsa::RsaPrivateKey::new(&mut rng, 1024).unwrap();
    let pub_b = priv_b.to_public_key();
    let spki_b = pub_b.to_public_key_der().unwrap();
    let pem_b = make_test_x509_pem(spki_b.as_bytes(), "DeviceB");

    let mut cache = DeviceCertCache::new(Some(dir.clone()));

    // Extract reference keys
    assert!(cache.set_printer_pub_key_from_cert_pem("REF_A", &pem_a));
    let key_a = cache.get_printer_pub_key("REF_A").unwrap();
    cache.forget_printer("REF_A");
    assert!(cache.set_printer_pub_key_from_cert_pem("REF_B", &pem_b));
    let key_b = cache.get_printer_pub_key("REF_B").unwrap();
    cache.forget_printer("REF_B");
    assert_ne!(key_a, key_b);

    // Test 1: Cold-start disk fallback loads from <config_dir>/certs/<dev>.pem
    let p1 = DeviceCertCache::cert_path(&dir, "DEV_COLD_START");
    std::fs::write(&p1, &pem_a).unwrap();
    assert_eq!(cache.get_printer_pub_key("DEV_COLD_START").unwrap(), key_a);
    cache.forget_printer("DEV_COLD_START");

    // Test 2: In-memory authoritative key is NOT clobbered by cert on disk
    let p2 = DeviceCertCache::cert_path(&dir, "DEV_AUTHORITATIVE");
    std::fs::write(&p2, &pem_b).unwrap();
    assert!(cache.set_printer_pub_key_from_cert_pem("DEV_AUTHORITATIVE", &pem_a));
    assert!(cache.prime_pub_key_from_cert_file("DEV_AUTHORITATIVE", &p2));
    let k2 = cache.get_printer_pub_key("DEV_AUTHORITATIVE").unwrap();
    assert_eq!(k2, key_a);
    assert_ne!(k2, key_b);
    cache.forget_printer("DEV_AUTHORITATIVE");

    // Test 3: Corrupt disk file does not destroy good in-memory key
    assert!(cache.set_printer_pub_key_from_cert_pem("DEV_CORRUPT_DISK", &pem_a));
    let p3 = DeviceCertCache::cert_path(&dir, "DEV_CORRUPT_DISK");
    std::fs::write(&p3, "-----BEGIN CERTIFICATE-----\ncorrupted_data\n").unwrap();
    assert_eq!(
        cache.get_printer_pub_key("DEV_CORRUPT_DISK").unwrap(),
        key_a
    );
    cache.forget_printer("DEV_CORRUPT_DISK");

    // Test 4: Negative cache suppresses repeat stat, clears on set
    let p4 = DeviceCertCache::cert_path(&dir, "DEV_NEG_CACHE");
    assert!(cache.get_printer_pub_key("DEV_NEG_CACHE").is_none());
    std::fs::write(&p4, &pem_a).unwrap();
    assert!(cache.get_printer_pub_key("DEV_NEG_CACHE").is_none());
    assert!(cache.set_printer_pub_key_from_cert_pem("DEV_NEG_CACHE", &pem_a));
    assert_eq!(cache.get_printer_pub_key("DEV_NEG_CACHE").unwrap(), key_a);
    cache.forget_printer("DEV_NEG_CACHE");

    // Test 5: Cold start with corrupt disk cert enters negative cache, cleared on forget
    let p5 = DeviceCertCache::cert_path(&dir, "DEV_CORRUPT_COLD");
    std::fs::write(&p5, "-----BEGIN CERTIFICATE-----\nnot_base64\n").unwrap();
    assert!(cache.get_printer_pub_key("DEV_CORRUPT_COLD").is_none());
    std::fs::write(&p5, &pem_a).unwrap();
    assert!(cache.get_printer_pub_key("DEV_CORRUPT_COLD").is_none());
    cache.forget_printer("DEV_CORRUPT_COLD");
    assert_eq!(
        cache.get_printer_pub_key("DEV_CORRUPT_COLD").unwrap(),
        key_a
    );
    cache.forget_printer("DEV_CORRUPT_COLD");

    // Test 6: Without config_dir, miss must NOT be remembered
    let p6 = DeviceCertCache::cert_path(&dir, "DEV_NO_CONFIG_DIR");
    std::fs::write(&p6, &pem_a).unwrap();
    cache.set_config_dir(None);
    assert!(cache.get_printer_pub_key("DEV_NO_CONFIG_DIR").is_none());
    cache.set_config_dir(Some(dir.clone()));
    assert_eq!(
        cache.get_printer_pub_key("DEV_NO_CONFIG_DIR").unwrap(),
        key_a
    );

    let _ = std::fs::remove_dir_all(&dir);
}

// ===========================================================================
// 6. ftps_parse_test.cpp (all 9 functions + 15 PASV checks)
// ===========================================================================

fn utc_epoch(y: i64, mo: u32, d: u32, h: u32, mi: u32) -> u64 {
    let adj_y = y - if mo <= 2 { 1 } else { 0 };
    let era = adj_y.div_euclid(400);
    let yoe = (adj_y - era * 400) as u64;
    let m = mo as u64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + (d as u64) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe as i64 - 719_468;
    (days * 86_400 + (h as i64) * 3_600 + (mi as i64) * 60) as u64
}

#[test]
fn ftps_parse_ls_all_8_cases() {
    // Reference point: 2026-04-21 10:00:00 UTC
    const NOW: i64 = 1_776_765_600;
    assert_eq!(NOW as u64, utc_epoch(2026, 4, 21, 10, 0));

    // 1. With year
    let e = parse_ls_line(
        "-rw-r--r--    1 root     root         2048 Oct 21  2020 foo.3mf",
        NOW,
    )
    .unwrap();
    assert!(!e.is_dir);
    assert_eq!(e.size, 2048);
    assert_eq!(e.name, "foo.3mf");
    assert_eq!(e.mtime, utc_epoch(2020, 10, 21, 0, 0));

    // 2. Recent this year
    let e = parse_ls_line(
        "-rw-r--r--    1 root     root        12345 Mar 15 14:25 model.gcode",
        NOW,
    )
    .unwrap();
    assert!(!e.is_dir);
    assert_eq!(e.size, 12345);
    assert_eq!(e.name, "model.gcode");
    assert_eq!(e.mtime, utc_epoch(2026, 3, 15, 14, 25));

    // 3. Recent last year (>6 months in future -> previous year)
    let e = parse_ls_line(
        "-rw-rw-rw-    1 ftp      ftp         99999 Dec 12 08:00 old.3mf",
        NOW,
    )
    .unwrap();
    assert_eq!(e.mtime, utc_epoch(2025, 12, 12, 8, 0));

    // 4. Directory
    let e = parse_ls_line(
        "drwxr-xr-x    2 root     root         4096 Apr 21 09:30 cache",
        NOW,
    )
    .unwrap();
    assert!(e.is_dir);
    assert_eq!(e.name, "cache");
    assert_eq!(e.size, 4096);
    assert_eq!(e.mtime, utc_epoch(2026, 4, 21, 9, 30));

    // 5. Filename with spaces
    let e = parse_ls_line(
        "-rw-r--r--    1 root     root         1000 Apr 21 12:00 My model v2.3mf",
        NOW,
    )
    .unwrap();
    assert_eq!(e.name, "My model v2.3mf");

    // 6. Symlink
    let e = parse_ls_line(
        "lrwxrwxrwx    1 root     root           12 Apr 21 12:00 current -> cache",
        NOW,
    )
    .unwrap();
    assert!(!e.is_dir);
    assert_eq!(e.name, "current");
    assert_eq!(e.mtime, utc_epoch(2026, 4, 21, 12, 0));

    // 7. Verbatim Bambu O1S firmware lines (numeric uid/gid)
    let e = parse_ls_line(
        "-rwxr-xr-x    1 103      107        921589 Apr 13 16:56 Cat_Treat_Toy_-_Rocking_Pear.gcode.3mf",
        NOW,
    )
    .unwrap();
    assert!(!e.is_dir);
    assert_eq!(e.size, 921_589);
    assert_eq!(e.name, "Cat_Treat_Toy_-_Rocking_Pear.gcode.3mf");
    assert_eq!(e.mtime, utc_epoch(2026, 4, 13, 16, 56));

    let e = parse_ls_line(
        "drwxr-xr-x    2 103      107         65536 Apr 20 19:11 cache",
        NOW,
    )
    .unwrap();
    assert!(e.is_dir);
    assert_eq!(e.name, "cache");
    assert_eq!(e.mtime, utc_epoch(2026, 4, 20, 19, 11));

    let e = parse_ls_line(
        "-rwxr-xr-x    1 103      107            16 Apr 20 18:15 verify_job",
        NOW,
    )
    .unwrap();
    assert_eq!(e.size, 16);
    assert_eq!(e.name, "verify_job");
    assert_eq!(e.mtime, utc_epoch(2026, 4, 20, 18, 15));

    // 8. Junk lines never fabricate mtime
    assert!(parse_ls_line("", NOW).is_none());
    assert!(parse_ls_line("not a real listing line", NOW).is_none());
    assert!(parse_ls_line("-rw- short output", NOW).is_none());
}

#[test]
fn ftps_parse_pasv_reply_all_15_checks() {
    assert_eq!(
        parse_pasv_reply("227 Entering Passive Mode (192,168,1,50,195,80)."),
        Some(([192, 168, 1, 50], 195 * 256 + 80))
    );
    assert_eq!(
        parse_pasv_reply("227 ( 10, 0, 0, 1, 0, 21 )"),
        Some(([10, 0, 0, 1], 21))
    );
    assert_eq!(
        parse_pasv_reply("227 (0,0,0,0,255,255)"),
        Some(([0, 0, 0, 0], 65535))
    );

    for bad in [
        "227 (192,168,1,50,256,0)",
        "227 (192,168,1,50,-1,80)",
        "227 (192,168,1,50,99999999999999999999,80)",
        "227 (192,168,1,50,0255,80)",
        "227 (192,168,1,50,195)",
        "227 (192,168,1,50,195,80,1)",
        "227 (192,168,1,50,195,x)",
        "227 (192,168,1,50,,80)",
        "227 Entering Passive Mode 192,168,1,50,195,80",
        "227 )192,168,1,50,195,80(",
        "",
        "227 (192,168,1,50,0,0)",
    ] {
        assert!(
            parse_pasv_reply(bad).is_none(),
            "PASV reply {bad:?} must be rejected"
        );
    }
}

// ===========================================================================
// 7. ssdp_listener_test.cpp (all 12 embedded synthetic SSDP fixtures)
// ===========================================================================

fn ssdp_doc(raw: &[u8]) -> (std::collections::BTreeMap<String, String>, Value) {
    let h = parse_ssdp(raw).expect("SSDP packet should parse");
    let json = to_device_info_json(&h);
    let doc: Value = serde_json::from_str(&json).expect("device JSON should parse");
    (h, doc)
}

#[test]
fn ssdp_all_12_synthetic_fixtures() {
    // 1. NOTIFY + NT (X1C)
    let (h, doc) = ssdp_doc(
        b"NOTIFY * HTTP/1.1\r\nHOST: 239.255.255.250:2021\r\nServer: UPnP/1.0\r\n\
          Location: 192.168.0.2\r\nNT: urn:bambulab-com:device:3dprinter:1\r\n\
          USN: 00M09A000000000\r\nCache-Control: max-age=1800\r\n\
          DevModel.bambu.com: 3DPrinter-X1-Carbon\r\nDevName.bambu.com: REDACTED-NAME\r\n\
          DevSignal.bambu.com: -44\r\nDevConnect.bambu.com: lan\r\nDevBind.bambu.com: free\r\n\r\n",
    );
    assert_eq!(h["nt"], "urn:bambulab-com:device:3dprinter:1");
    assert_eq!(doc["dev_id"], "00M09A000000000");
    assert_eq!(doc["dev_ip"], "192.168.0.2");
    assert_eq!(doc["dev_type"], "3DPrinter-X1-Carbon");
    assert_eq!(doc["dev_name"], "REDACTED-NAME");
    assert_eq!(doc["connect_type"], "lan");
    assert_eq!(doc["bind_state"], "free");

    // 2. HTTP/1.1 200 OK + ST (P1S)
    let (h, doc) = ssdp_doc(
        b"HTTP/1.1 200 OK\r\nHOST: 239.255.255.250:2021\r\nServer: UPnP/1.0\r\n\
          Location: 192.168.0.3\r\nST: urn:bambulab-com:device:3dprinter:1\r\n\
          USN: 01P00A000000000\r\nCache-Control: max-age=1800\r\n\
          DevModel.bambu.com: C12\r\nDevName.bambu.com: REDACTED-NAME\r\n\
          DevSignal.bambu.com: -58\r\nDevConnect.bambu.com: lan\r\nDevBind.bambu.com: free\r\n\r\n",
    );
    assert_eq!(h["st"], "urn:bambulab-com:device:3dprinter:1");
    assert_eq!(doc["dev_id"], "01P00A000000000");
    assert_eq!(doc["dev_ip"], "192.168.0.3");
    assert_eq!(doc["dev_type"], "C12");

    // 3. LF-only + lowercase headers (A1 mini)
    let lf_raw = b"NOTIFY * HTTP/1.1\nhost: 239.255.255.250:2021\nserver: UPnP/1.0\n\
                   location: 192.168.0.4\nnt: urn:bambulab-com:device:3dprinter:1\n\
                   usn: 03900A000000000\ncache-control: max-age=1800\n\
                   devmodel.bambu.com: N1\ndevname.bambu.com: REDACTED-NAME\n\
                   devsignal.bambu.com: -67\ndevconnect.bambu.com: lan\ndevbind.bambu.com: free\n\n";
    assert!(!lf_raw.contains(&b'\r'));
    let (h, doc) = ssdp_doc(lf_raw);
    assert_eq!(h["host"], "239.255.255.250:2021");
    assert_eq!(doc["dev_id"], "03900A000000000");
    assert_eq!(doc["dev_ip"], "192.168.0.4");
    assert_eq!(doc["dev_type"], "N1");

    // 4. Colonless header line dropped
    let (h, doc) = ssdp_doc(
        b"NOTIFY * HTTP/1.1\r\nHOST: 239.255.255.250:2021\r\nthis-line-has-no-colon\r\n\
          Location: 192.168.0.8\r\nUSN: 01P00A000000000\r\nDevModel.bambu.com: C12\r\n\r\n",
    );
    assert!(!h.contains_key("this-line-has-no-colon"));
    assert_eq!(doc["dev_id"], "01P00A000000000");
    assert_eq!(doc["dev_ip"], "192.168.0.8");
    assert_eq!(doc["dev_type"], "C12");

    // 5. No Location header -> bare parser emits dev_ip=""
    let (h, doc) = ssdp_doc(
        b"NOTIFY * HTTP/1.1\r\nHOST: 239.255.255.250:2021\r\nServer: UPnP/1.0\r\n\
          NT: urn:bambulab-com:device:3dprinter:1\r\nUSN: 09400A000000000\r\n\
          DevModel.bambu.com: O1D\r\nDevName.bambu.com: REDACTED-NAME\r\n\r\n",
    );
    assert!(!h.contains_key("location"));
    assert_eq!(doc["dev_ip"], "");
    assert_eq!(doc["dev_id"], "09400A000000000");
    assert_eq!(doc["dev_type"], "O1D");

    // 6. M-SEARCH echo accepted
    let (h, doc) = ssdp_doc(
        b"M-SEARCH * HTTP/1.1\r\nHOST: 239.255.255.250:2021\r\n\
          MAN: \"ssdp:discover\"\r\nMX: 3\r\nST: urn:bambulab-com:device:3dprinter:1\r\n\r\n",
    );
    assert_eq!(h["man"], "\"ssdp:discover\"");
    assert_eq!(doc["dev_id"], "");
    assert_eq!(doc["dev_ip"], "");

    // 7. Non-SSDP rejected
    assert!(parse_ssdp(b"{\"service\":\"_bambulab._tcp.local\",\"port\":2021}").is_none());

    // 8. https:// Location passed verbatim
    let (_, doc) = ssdp_doc(
        b"NOTIFY * HTTP/1.1\r\nHOST: 239.255.255.250:2021\r\n\
          Location: https://192.168.0.11:8883/desc\r\nUSN: 05A00A000000000\r\n\
          DevModel.bambu.com: N2S\r\n\r\n",
    );
    assert_eq!(doc["dev_ip"], "https://192.168.0.11:8883/desc");
    assert_eq!(doc["dev_id"], "05A00A000000000");
    assert_eq!(doc["dev_type"], "N2S");
    assert_eq!(doc["dev_name"], "");

    // 9. http:// Location passed verbatim
    let (_, doc) = ssdp_doc(
        b"NOTIFY * HTTP/1.1\r\nHOST: 239.255.255.250:2021\r\n\
          Location: http://192.168.0.7:8883/desc\r\nUSN: 01S00A000000000\r\n\
          DevModel.bambu.com: C11\r\nDevName.bambu.com: REDACTED-NAME\r\n\r\n",
    );
    assert_eq!(doc["dev_ip"], "http://192.168.0.7:8883/desc");
    assert_eq!(doc["dev_id"], "01S00A000000000");
    assert_eq!(doc["dev_type"], "C11");

    // 10. Missing identity headers
    let (_, doc) = ssdp_doc(
        b"NOTIFY * HTTP/1.1\r\nHOST: 239.255.255.250:2021\r\n\
          Location: 192.168.0.9\r\nNT: urn:bambulab-com:device:3dprinter:1\r\n\r\n",
    );
    assert_eq!(doc["dev_id"], "");
    assert_eq!(doc["dev_ip"], "192.168.0.9");
    assert_eq!(doc["dev_type"], "");

    // 11. Unknown model passthrough
    let (_, doc) = ssdp_doc(
        b"NOTIFY * HTTP/1.1\r\nHOST: 239.255.255.250:2021\r\nLocation: 192.168.0.9\r\n\
          USN: 0XX00A000000000\r\nDevModel.bambu.com: 3DPrinter-X9-Hyper\r\n\
          DevName.bambu.com: REDACTED-NAME\r\n\r\n",
    );
    assert_eq!(doc["dev_type"], "3DPrinter-X9-Hyper");
    assert_eq!(doc["dev_id"], "0XX00A000000000");

    // 12. 404 response accepted by bare parser
    let (h, doc) = ssdp_doc(
        b"HTTP/1.1 404 Not Found\r\nHOST: 239.255.255.250:2021\r\nServer: UPnP/1.0\r\n\r\n",
    );
    assert_eq!(h["host"], "239.255.255.250:2021");
    assert_eq!(doc["dev_id"], "");
}

// ===========================================================================
// 8. Pure-Rust Agora AES-256-GCM2 + RDT ctrl hello tests
// ===========================================================================

#[test]
fn agora_aes_256_gcm2_roundtrip_tamper_rejection_and_rdt_frames() {
    let salt = encryption_salt("synthetic-salt-value");
    let enc1 = EncryptionConfig {
        mode: ENCRYPTION_AES_256_GCM2,
        key: "synthetic-channel-secret-key".to_string(),
        salt: salt.clone(),
    };
    let enc2 = EncryptionConfig {
        mode: ENCRYPTION_AES_256_GCM2,
        key: "different-channel-secret-key".to_string(),
        salt,
    };
    let key = derive_gcm2_key(&enc1).unwrap();
    let key2 = derive_gcm2_key(&enc2).unwrap();
    assert_ne!(key, key2);

    let nonce = [0x12u8; 12];
    let plaintext = b"\x00\x00\x00\x01\x67\x42\x00\x1eH264-NAL-PAYLOAD";
    let wire = encrypt_gcm2_packet(&enc1, &nonce, plaintext).unwrap();
    assert_eq!(wire.len(), 12 + plaintext.len() + 16);

    let recovered = decrypt_gcm2_packet(&enc1, &wire).unwrap();
    assert_eq!(recovered, plaintext);

    // Wrong key fails authentication
    assert!(decrypt_gcm2_packet(&enc2, &wire).is_err());

    // Tampered ciphertext byte fails GCM tag verification
    let mut tampered = wire.clone();
    tampered[15] ^= 0x01;
    assert!(decrypt_gcm2_packet(&enc1, &tampered).is_err());

    // Truncated packet (< 12 + 16 = 28 bytes) rejected cleanly
    assert!(decrypt_gcm2_packet(&enc1, &wire[..27]).is_err());

    // RDT hello & ctrl hello framing
    let hello = agora_rdt_hello("01P00A000000000", "02.09.02.99");
    let ctrl_hello = agora_rdt_ctrl_hello("01P00A000000000", "02.09.02.99");
    let framed_video = encode_rdt_frame(RDT_MTYPE_VIDEO, &hello);
    let framed_ctrl = encode_rdt_frame(RDT_MTYPE_CTRL, &ctrl_hello);
    assert!(framed_video.len() > hello.len());
    assert!(framed_ctrl.len() > ctrl_hello.len());
    assert_ne!(framed_video, framed_ctrl);
}
