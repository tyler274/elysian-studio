//! Cloud user preset CRUD sync against `/v1/iot-service/api/slicer/setting`.
//!
//! Mirrors ClusterM/open-bamboo-networking `src/cloud_presets.cpp` & `research/08.09-presets.md`:
//! - `GET    /v1/iot-service/api/slicer/setting?public=false[&version=<bundle_ver>]`
//! - `GET    /v1/iot-service/api/slicer/setting/<setting_id>`
//! - `POST   /v1/iot-service/api/slicer/setting`
//! - `PATCH  /v1/iot-service/api/slicer/setting/<setting_id>`
//! - `DELETE /v1/iot-service/api/slicer/setting/<setting_id>`

use std::collections::BTreeMap;

use serde_json::{json, Value};

use crate::cloud_api::{CloudApi, CloudApiError};
use crate::oauth::percent_encode_query;

pub const SLICER_SETTING_PATH: &str = "/v1/iot-service/api/slicer/setting";

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PresetMeta {
    pub setting_id: String,
    pub preset_type: String,
    pub name: String,
    pub version: String,
    pub base_id: String,
    pub filament_id: String,
    pub inherits: String,
    pub update_time: String,
    pub updated_time_unix: i64,
    pub is_public: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PresetWriteResult {
    pub setting_id: String,
    pub updated_time_unix: i64,
    pub error_code: Option<String>,
}

pub fn list_presets_path(bundle_version: Option<&str>) -> String {
    match bundle_version.map(str::trim).filter(|s| !s.is_empty()) {
        Some(ver) => format!(
            "{SLICER_SETTING_PATH}?public=false&version={}",
            percent_encode_query(ver)
        ),
        None => format!("{SLICER_SETTING_PATH}?public=false"),
    }
}

pub fn preset_detail_path(setting_id: &str) -> String {
    format!("{SLICER_SETTING_PATH}/{}", percent_encode_query(setting_id))
}

/// Convert `"YYYY-MM-DD HH:MM:SS"` (UTC) to unix seconds. Returns `0` on parse failure.
pub fn parse_iso_utc(s: &str) -> i64 {
    let s = s.trim();
    let Some((date_part, time_part)) = s.split_once(' ').or_else(|| s.split_once('T')) else {
        return 0;
    };
    let time_clean = time_part.trim_end_matches('Z');
    let mut d_it = date_part.split('-');
    let mut t_it = time_clean.split(':');
    let (Some(ys), Some(ms), Some(ds)) = (d_it.next(), d_it.next(), d_it.next()) else {
        return 0;
    };
    let (Some(hs), Some(mis), Some(ss)) = (t_it.next(), t_it.next(), t_it.next()) else {
        return 0;
    };
    let Ok(year) = ys.parse::<i64>() else {
        return 0;
    };
    let Ok(month) = ms.parse::<i64>() else {
        return 0;
    };
    let Ok(day) = ds.parse::<i64>() else { return 0 };
    let Ok(hour) = hs.parse::<i64>() else {
        return 0;
    };
    let Ok(min) = mis.parse::<i64>() else {
        return 0;
    };
    let Ok(sec) = ss.split('.').next().unwrap_or("0").parse::<i64>() else {
        return 0;
    };
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || !(0..=23).contains(&hour)
        || !(0..=59).contains(&min)
        || !(0..=60).contains(&sec)
    {
        return 0;
    }
    // Howard Hinnant's civil-to-days algorithm (UTC, proleptic Gregorian).
    let y = year - if month <= 2 { 1 } else { 0 };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let m = month + if month > 2 { -3 } else { 9 };
    let doy = (153 * m + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    days * 86_400 + hour * 3600 + min * 60 + sec
}

/// Parse `GET /v1/iot-service/api/slicer/setting?public=false` response into `PresetMeta` items.
pub fn parse_preset_list(v: &Value) -> Vec<PresetMeta> {
    let mut out = Vec::new();
    for preset_type in ["print", "printer", "filament"] {
        let Some(priv_arr) = v
            .get(preset_type)
            .and_then(|g| g.get("private"))
            .and_then(Value::as_array)
        else {
            continue;
        };
        for item in priv_arr {
            let setting_id = str_field(item, "setting_id");
            let name = str_field(item, "name");
            if setting_id.is_empty() || name.is_empty() {
                continue;
            }
            let update_time = str_field(item, "update_time");
            let updated_time_unix = parse_iso_utc(&update_time);
            out.push(PresetMeta {
                setting_id,
                preset_type: preset_type.to_string(),
                name,
                version: str_field(item, "version"),
                base_id: str_field(item, "base_id"),
                filament_id: str_field(item, "filament_id"),
                inherits: str_field(item, "inherits"),
                update_time,
                updated_time_unix,
                is_public: false,
            });
        }
    }
    out
}

/// Flatten a `GET /v1/iot-service/api/slicer/setting/<id>` response into Studio's `values_map`.
pub fn parse_preset_detail(v: &Value, user_id: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for key in [
        "name",
        "type",
        "version",
        "setting_id",
        "base_id",
        "filament_id",
    ] {
        let val = str_field(v, key);
        if !val.is_empty() {
            out.insert(key.to_string(), val);
        }
    }
    if let Some(setting) = v.get("setting").and_then(Value::as_object) {
        for (k, val) in setting {
            out.insert(k.clone(), json_scalar_to_string(val));
        }
    }
    let iso = {
        let a = str_field(v, "update_time");
        if a.is_empty() {
            str_field(v, "updated_time")
        } else {
            a
        }
    };
    let mut unix_ts = parse_iso_utc(&iso);
    if unix_ts == 0 {
        // Avoid "0" sentinel which triggers Studio's always-overwrite path.
        unix_ts = 1;
    }
    out.insert("updated_time".into(), unix_ts.to_string());
    out.entry("base_id".into()).or_default();
    if !user_id.is_empty() {
        out.insert("user_id".into(), user_id.to_string());
    }
    out
}

/// Build the POST (create) or PATCH (update) JSON body for `/v1/iot-service/api/slicer/setting`.
///
/// Lifts `version`, `type`, `base_id` to top level while keeping `filament_id` **only** inside
/// `setting` (matching stock `POST /setting` so the server persists material IDs).
pub fn build_preset_upload_body(
    name: &str,
    values: &BTreeMap<String, String>,
    is_create: bool,
) -> Value {
    let base_id = values.get("base_id").map(String::as_str).unwrap_or("");
    let preset_type = values.get("type").map(String::as_str).unwrap_or("");
    let version = values.get("version").map(String::as_str).unwrap_or("");

    let mut setting = serde_json::Map::new();
    for (k, v) in values {
        if matches!(
            k.as_str(),
            "version" | "type" | "base_id" | "code" | "name" | "setting_id" | "user_id" | "public"
        ) {
            continue;
        }
        setting.insert(k.clone(), json!(v));
    }

    let mut root = serde_json::Map::new();
    if !is_create && !base_id.is_empty() {
        root.insert("base_id".into(), json!(base_id));
    }
    root.insert("name".into(), json!(name));
    if is_create {
        root.insert("public".into(), json!(false));
    }
    root.insert("setting".into(), Value::Object(setting));

    if is_create {
        root.insert("type".into(), json!(preset_type));
        root.insert("version".into(), json!(version));
        if !base_id.is_empty() {
            root.insert("base_id".into(), json!(base_id));
        }
    } else {
        if !preset_type.is_empty() {
            root.insert("type".into(), json!(preset_type));
        }
        if !version.is_empty() {
            root.insert("version".into(), json!(version));
        }
    }
    Value::Object(root)
}

fn parse_write_result(v: &Value, fallback_id: &str) -> PresetWriteResult {
    let setting_id = {
        let s = str_field(v, "setting_id");
        if s.is_empty() {
            fallback_id.to_string()
        } else {
            s
        }
    };
    let iso = {
        let a = str_field(v, "update_time");
        if a.is_empty() {
            str_field(v, "updated_time")
        } else {
            a
        }
    };
    let updated_time_unix = parse_iso_utc(&iso);
    let error_code = match v.get("code") {
        Some(Value::Number(n)) if n.as_i64().unwrap_or(0) != 0 => Some(n.to_string()),
        Some(Value::String(s)) if !s.is_empty() && s != "0" => Some(s.clone()),
        _ => None,
    };
    PresetWriteResult {
        setting_id,
        updated_time_unix,
        error_code,
    }
}

fn str_field(v: &Value, key: &str) -> String {
    match v.get(key) {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    }
}

fn json_scalar_to_string(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::Bool(b) => if *b { "1" } else { "0" }.into(),
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        Value::Array(_) | Value::Object(_) => v.to_string(),
    }
}

// ---------------------------------------------------------------------------
// CloudApi preset CRUD calls
// ---------------------------------------------------------------------------

pub fn list_user_presets(
    api: &CloudApi,
    bundle_version: Option<&str>,
) -> Result<Vec<PresetMeta>, CloudApiError> {
    let path = list_presets_path(bundle_version);
    let v = api.send_json("GET", &path, None)?;
    Ok(parse_preset_list(&v))
}

pub fn get_user_preset(
    api: &CloudApi,
    setting_id: &str,
) -> Result<BTreeMap<String, String>, CloudApiError> {
    if setting_id.trim().is_empty() {
        return Err(CloudApiError::Message("setting_id is empty".into()));
    }
    let path = preset_detail_path(setting_id);
    let v = api.send_json("GET", &path, None)?;
    Ok(parse_preset_detail(&v, &api.user_id))
}

pub fn create_user_preset(
    api: &CloudApi,
    name: &str,
    values: &BTreeMap<String, String>,
) -> Result<PresetWriteResult, CloudApiError> {
    let body = build_preset_upload_body(name, values, true);
    let v = api.send_json("POST", SLICER_SETTING_PATH, Some(&body))?;
    Ok(parse_write_result(&v, ""))
}

pub fn update_user_preset(
    api: &CloudApi,
    setting_id: &str,
    name: &str,
    values: &BTreeMap<String, String>,
) -> Result<PresetWriteResult, CloudApiError> {
    if setting_id.trim().is_empty() {
        return Err(CloudApiError::Message("setting_id is empty".into()));
    }
    let body = build_preset_upload_body(name, values, false);
    let path = preset_detail_path(setting_id);
    let v = api.send_json("PATCH", &path, Some(&body))?;
    Ok(parse_write_result(&v, setting_id))
}

pub fn delete_user_preset(api: &CloudApi, setting_id: &str) -> Result<(), CloudApiError> {
    if setting_id.trim().is_empty() {
        return Err(CloudApiError::Message("setting_id is empty".into()));
    }
    let path = preset_detail_path(setting_id);
    let _ = api.send_json("DELETE", &path, None)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_iso_utc_timestamps() {
        assert_eq!(parse_iso_utc("1970-01-01 00:00:00"), 0);
        assert_eq!(parse_iso_utc("2026-04-21 17:11:27"), 1_776_791_487);
        assert_eq!(parse_iso_utc("invalid"), 0);
    }

    #[test]
    fn list_and_detail_paths_and_parsers() {
        assert_eq!(
            list_presets_path(Some("02.08.02.61")),
            "/v1/iot-service/api/slicer/setting?public=false&version=02.08.02.61"
        );
        assert_eq!(
            list_presets_path(None),
            "/v1/iot-service/api/slicer/setting?public=false"
        );
        assert_eq!(
            preset_detail_path("PFUS123"),
            "/v1/iot-service/api/slicer/setting/PFUS123"
        );

        let list_json = json!({
            "message": "success",
            "print": {
                "private": [{
                    "setting_id": "PPUS001",
                    "name": "0.16mm Fine Custom",
                    "version": "02.08.02.61",
                    "base_id": "GP004",
                    "inherits": "0.16mm Optimal @BBL H2C",
                    "update_time": "2026-04-21 17:11:27"
                }]
            },
            "filament": {
                "private": [{
                    "setting_id": "PFUS002",
                    "name": "My Matte PLA",
                    "version": "02.08.02.61",
                    "filament_id": "P1ec9c9c",
                    "update_time": "2026-04-21 17:11:27"
                }]
            },
            "printer": { "private": [] }
        });
        let list = parse_preset_list(&list_json);
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].preset_type, "print");
        assert_eq!(list[0].setting_id, "PPUS001");
        assert_eq!(list[0].updated_time_unix, 1_776_791_487);
        assert_eq!(list[1].preset_type, "filament");
        assert_eq!(list[1].filament_id, "P1ec9c9c");

        let detail_json = json!({
            "setting_id": "PFUS002",
            "name": "My Matte PLA",
            "type": "filament",
            "version": "02.08.02.61",
            "base_id": null,
            "update_time": "2026-04-21 17:11:27",
            "setting": {
                "filament_id": "P1ec9c9c",
                "nozzle_temperature": "220",
                "enable_cooling": true,
                "fan_min_speed": 40
            }
        });
        let map = parse_preset_detail(&detail_json, "4242");
        assert_eq!(map.get("setting_id").map(String::as_str), Some("PFUS002"));
        assert_eq!(map.get("filament_id").map(String::as_str), Some("P1ec9c9c"));
        assert_eq!(map.get("enable_cooling").map(String::as_str), Some("1"));
        assert_eq!(map.get("fan_min_speed").map(String::as_str), Some("40"));
        assert_eq!(map.get("base_id").map(String::as_str), Some(""));
        assert_eq!(map.get("user_id").map(String::as_str), Some("4242"));
        assert_eq!(
            map.get("updated_time").map(String::as_str),
            Some("1776791487")
        );
    }

    #[test]
    fn upload_body_keeps_filament_id_inside_setting_only() {
        let mut values = BTreeMap::new();
        values.insert("type".into(), "filament".into());
        values.insert("version".into(), "02.08.02.61".into());
        values.insert("base_id".into(), "".into());
        values.insert("filament_id".into(), "P1ec9c9c".into());
        values.insert("nozzle_temperature".into(), "220".into());
        values.insert("code".into(), "14".into());
        values.insert("user_id".into(), "4242".into());

        let create = build_preset_upload_body("My PLA", &values, true);
        assert_eq!(create["name"], "My PLA");
        assert_eq!(create["public"], false);
        assert_eq!(create["type"], "filament");
        assert!(create.get("base_id").is_none());
        assert!(create.get("filament_id").is_none());
        assert_eq!(create["setting"]["filament_id"], "P1ec9c9c");
        assert_eq!(create["setting"]["nozzle_temperature"], "220");
        assert!(create["setting"].get("code").is_none());
        assert!(create["setting"].get("user_id").is_none());

        values.insert("base_id".into(), "GP004".into());
        let patch = build_preset_upload_body("My Print", &values, false);
        assert_eq!(patch["base_id"], "GP004");
        assert!(patch.get("public").is_none());
    }
}
