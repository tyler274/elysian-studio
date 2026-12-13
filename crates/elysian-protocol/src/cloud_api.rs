//! Public Bambu cloud HTTPS (OpenBambuAPI / Home Assistant Bambu Lab).
//!
//! Fixture-tested JSON only in `cargo test --offline`. Live calls stay in CLI/UI.

use std::path::PathBuf;
use std::sync::OnceLock;

use serde_json::{json, Value};
use thiserror::Error;

use crate::credentials::{default_config_dir, load_from_dir, SlicerCredentials};
use crate::https::{self, HttpsError};
use crate::signing::http_security_headers;

pub const API_HOST_US: &str = "api.bambulab.com";
pub const API_HOST_CN: &str = "api.bambulab.cn";

#[derive(Debug, Error)]
pub enum CloudApiError {
    #[error("cloud: {0}")]
    Message(String),
    #[error(transparent)]
    Https(#[from] HttpsError),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CloudDevice {
    pub dev_id: String,
    pub name: String,
    pub online: bool,
    pub dev_name: String,
    pub access_code: String,
    pub dev_ver: String,
}

impl CloudDevice {
    pub fn label(&self) -> String {
        let name = if self.name.is_empty() {
            self.dev_name.as_str()
        } else {
            self.name.as_str()
        };
        if name.is_empty() {
            self.dev_id.clone()
        } else {
            format!("{name} ({})", self.dev_id)
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UploadTicket {
    pub put_url: String,
    pub public_url: String,
    pub extra_headers: Vec<(String, String)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CameraProto {
    #[default]
    Tutk,
    Agora,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CameraCreds {
    pub proto: CameraProto,
    pub uid: String,
    pub authkey: String,
    pub passwd: String,
    pub region: String,
    pub channel: String,
    pub app_id: String,
    pub token: String,
    pub stream_key: String,
    pub stream_salt: String,
    pub user: String,
    pub device: String,
}

impl CameraCreds {
    pub fn bambu_url(&self) -> String {
        match self.proto {
            CameraProto::Agora if !self.channel.is_empty() => {
                let mut url = crate::camera::agora_url(
                    &self.channel,
                    &self.region,
                    &self.token,
                    &self.authkey,
                    &self.app_id,
                );
                if !self.user.is_empty() {
                    url.push_str("&user=");
                    url.push_str(&crate::oauth::percent_encode_query(&self.user));
                }
                if !self.stream_key.is_empty() {
                    url.push_str("&streamKey=");
                    url.push_str(&crate::oauth::percent_encode_query(&self.stream_key));
                }
                if !self.stream_salt.is_empty() {
                    url.push_str("&streamSalt=");
                    url.push_str(&crate::oauth::percent_encode_query(&self.stream_salt));
                }
                if !self.device.is_empty() {
                    url.push_str("&device=");
                    url.push_str(&crate::oauth::percent_encode_query(&self.device));
                }
                url
            }
            _ => crate::camera::tutk_url(&self.uid, &self.authkey, &self.passwd, &self.region),
        }
    }

    pub fn bambu_url_for_device(&self, serial: &str) -> String {
        crate::tutk::append_device_query(self.bambu_url(), serial)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoginResult {
    Tokens {
        access_token: String,
        refresh_token: String,
        user_id: String,
    },
    NeedsCode {
        login_type: String,
    },
}

pub fn api_host(region: &str) -> &'static str {
    match region.trim().to_ascii_lowercase().as_str() {
        "cn" | "china" => API_HOST_CN,
        _ => API_HOST_US,
    }
}

pub fn bind_path() -> &'static str {
    "/v1/iot-service/api/user/bind"
}

pub fn upload_path() -> &'static str {
    "/v1/iot-service/api/file/upload"
}

pub fn ttcode_path() -> &'static str {
    "/v1/iot-service/api/user/ttcode"
}

pub fn login_path() -> &'static str {
    "/v1/user-service/user/login"
}

pub fn refresh_path() -> &'static str {
    "/v1/user-service/user/refreshtoken"
}

pub fn profile_path() -> &'static str {
    "/v1/user-service/my/profile"
}

pub fn user_print_path() -> &'static str {
    "/v1/iot-service/api/user/print?force=true"
}

pub fn user_tasks_path(dev_id: Option<&str>, status: i32, offset: i32, limit: i32) -> String {
    let mut path =
        format!("/v1/user-service/my/tasks?limit={limit}&offset={offset}&status={status}");
    if let Some(id) = dev_id.map(str::trim).filter(|s| !s.is_empty()) {
        path.push_str("&deviceId=");
        path.push_str(&crate::oauth::percent_encode_query(id));
    }
    path
}

pub fn user_task_detail_path(task_id: &str) -> String {
    format!(
        "/v1/user-service/my/task/{}",
        crate::oauth::percent_encode_query(task_id)
    )
}

pub fn iot_subtask_path(subtask_id: &str) -> String {
    format!(
        "/v1/iot-service/api/user/task/{}",
        crate::oauth::percent_encode_query(subtask_id)
    )
}

pub fn mw_user_preference_path() -> &'static str {
    "/v1/design-user-service/my/preference"
}

pub fn mw_user_recommend_path(seed: i32, limit: i32) -> String {
    format!("/v1/design-service/my/design/recommend?seed={seed}&limit={limit}")
}

pub fn model_mall_rating_inst_path(instance_id: i64) -> String {
    format!("/v1/comment-service/rating/inst/{instance_id}")
}

pub fn model_mall_rating_put_path(rating_id: i64) -> String {
    format!("/v1/comment-service/rating/{rating_id}")
}

pub fn oss_config_path(use_type: u32) -> String {
    format!("/v1/user-service/my/ossconfig?useType={use_type}")
}

pub fn s3_config_path(use_type: u32) -> String {
    format!("/v1/user-service/my/s3config?useType={use_type}")
}

pub fn user_project_detail_path(project_id: &str, profile_id: &str) -> String {
    format!(
        "/v1/iot-service/api/user/project/{}?profile_id={}",
        crate::oauth::percent_encode_query(project_id),
        crate::oauth::percent_encode_query(profile_id),
    )
}

pub fn device_region_path() -> &'static str {
    "/v1/user-service/device/region"
}

/// Parameters for `POST /v1/user-service/device/region` (`02.08.04`+).
///
/// Matching stock `02.08.04.60` / OBN `device_region_test.cpp`, only `ClientType`
/// is serialized (`device_id`, `country`, and `x_client_country` are intentionally dropped).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DeviceRegionParams {
    pub device_id: String,
    pub client_type: String,
    pub country: String,
    pub x_client_country: String,
}

/// Build the `POST /v1/user-service/device/region` JSON body.
/// Empty `client_type` defaults to `"slicer"`; non-empty values go out raw inside JSON.
pub fn build_device_region_body(params: &DeviceRegionParams) -> Value {
    let ct = if params.client_type.is_empty() {
        "slicer"
    } else {
        params.client_type.as_str()
    };
    json!({ "ClientType": ct })
}

fn percent_encode_minors_scene(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' => {
                out.push(b as char);
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// Build the `?sceneCodes=...` query string for `GET /v1/user-service/minors/decisions`
/// (matching OBN `minors_test.cpp`).
pub fn build_minors_decisions_query(scene_codes: &[&str]) -> String {
    let mut out = String::new();
    for (idx, code) in scene_codes.iter().enumerate() {
        out.push(if idx == 0 { '?' } else { '&' });
        out.push_str("sceneCodes=");
        out.push_str(&percent_encode_minors_scene(code));
    }
    out
}

pub fn minors_decisions_path(scene_codes: &[&str]) -> String {
    format!(
        "/v1/user-service/minors/decisions{}",
        build_minors_decisions_query(scene_codes)
    )
}

/// Validate `scene_codes` for `GET /v1/user-service/minors/decisions`:
/// rejects empty lists and duplicate entries (stock `02.09.01.54` returns `-61` locally).
pub fn minors_scene_codes_valid(scene_codes: &[&str]) -> bool {
    if scene_codes.is_empty() {
        return false;
    }
    let mut seen = std::collections::HashSet::with_capacity(scene_codes.len());
    for &code in scene_codes {
        if !seen.insert(code) {
            return false;
        }
    }
    true
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MinorDecision {
    Allow,
    Deny,
    NeedIdv,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MinorsDecisionResult {
    pub scene_code: String,
    pub family_link_enable: bool,
    pub family_link_decision: String,
    pub decision: MinorDecision,
}

/// Strict parser for `GET /v1/user-service/minors/decisions` matching stock `02.09.01.54` /
/// OBN `minors_test.cpp`:
/// - `decisions` must be a JSON array.
/// - Every entry must carry strictly typed `sceneCode` (string), `familyLinkEnable` (bool),
///   `familyLinkDecision` (string), and `decision` (`"ALLOW"` | `"DENY"` | `"NEED_IDV"`).
/// - Returned scenes must match `requested_scenes` 1-to-1 (no duplicates, extras, or missing).
/// - Results are returned in `requested_scenes` order.
pub fn parse_minors_decisions(
    body: &str,
    requested_scenes: &[&str],
) -> Result<Vec<MinorsDecisionResult>, CloudApiError> {
    if !minors_scene_codes_valid(requested_scenes) {
        return Err(CloudApiError::Message(
            "minors/decisions (-61): invalid requested scene_codes".into(),
        ));
    }
    let root: Value = serde_json::from_str(body)
        .map_err(|_| CloudApiError::Message("minors/decisions (-61): invalid JSON".into()))?;
    let arr = root
        .get("decisions")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            CloudApiError::Message("minors/decisions (-61): missing decisions array".into())
        })?;
    let mut by_scene = std::collections::HashMap::with_capacity(arr.len());
    for item in arr {
        let obj = item.as_object().ok_or_else(|| {
            CloudApiError::Message("minors/decisions (-61): entry is not an object".into())
        })?;
        let scene_code = obj
            .get("sceneCode")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                CloudApiError::Message("minors/decisions (-61): invalid sceneCode".into())
            })?
            .to_string();
        let family_link_enable = obj
            .get("familyLinkEnable")
            .and_then(Value::as_bool)
            .ok_or_else(|| {
                CloudApiError::Message("minors/decisions (-61): invalid familyLinkEnable".into())
            })?;
        let family_link_decision = obj
            .get("familyLinkDecision")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                CloudApiError::Message("minors/decisions (-61): invalid familyLinkDecision".into())
            })?
            .to_string();
        let decision = match obj.get("decision").and_then(Value::as_str) {
            Some("ALLOW") => MinorDecision::Allow,
            Some("DENY") => MinorDecision::Deny,
            Some("NEED_IDV") => MinorDecision::NeedIdv,
            _ => {
                return Err(CloudApiError::Message(
                    "minors/decisions (-61): invalid decision value".into(),
                ));
            }
        };
        if by_scene
            .insert(
                scene_code.clone(),
                MinorsDecisionResult {
                    scene_code,
                    family_link_enable,
                    family_link_decision,
                    decision,
                },
            )
            .is_some()
        {
            return Err(CloudApiError::Message(
                "minors/decisions (-61): duplicate sceneCode in response".into(),
            ));
        }
    }
    if by_scene.len() != requested_scenes.len() {
        return Err(CloudApiError::Message(
            "minors/decisions (-61): response scene set mismatch".into(),
        ));
    }
    let mut ordered = Vec::with_capacity(requested_scenes.len());
    for &scene in requested_scenes {
        let res = by_scene.remove(scene).ok_or_else(|| {
            CloudApiError::Message(format!(
                "minors/decisions (-61): missing requested scene {scene}"
            ))
        })?;
        ordered.push(res);
    }
    Ok(ordered)
}

pub fn child_registration_key_path() -> &'static str {
    "/v1/user-service/my/familyhub/child-registration/key"
}

/// Active-job plate thumbnail & summary parsed from `GET /v1/iot-service/api/user/task/<subtask_id>`
/// (`MachineObject::update_slice_info`, `DeviceManager.cpp:3981-4028`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SubtaskCoverInfo {
    pub plate_index: u32,
    pub thumbnail_url: String,
    pub prediction_s: Option<u64>,
    pub weight_g: Option<f32>,
}

/// Parse `GET /v1/iot-service/api/user/task/<subtask_id>` response into [`SubtaskCoverInfo`].
///
/// Mirrors `DeviceManager.cpp:3985-4003`: extracts `plate_idx` from the JSON-encoded `content`
/// string (`content.info.plate_idx`) when `hint_plate_idx` is absent, then selects the matching
/// entry in `context.plates[]` (falling back to the first plate with a `thumbnail.url`).
pub fn parse_subtask_cover_info(
    v: &Value,
    hint_plate_idx: Option<u32>,
) -> Option<SubtaskCoverInfo> {
    let root = v.get("data").unwrap_or(v);
    let content_plate_idx = root.get("content").and_then(|c| {
        let parsed_owned;
        let obj = if let Some(s) = c.as_str() {
            parsed_owned = serde_json::from_str::<Value>(s).ok()?;
            &parsed_owned
        } else {
            c
        };
        obj.pointer("/info/plate_idx")
            .and_then(|n| {
                n.as_u64()
                    .or_else(|| n.as_str().and_then(|s| s.trim().parse().ok()))
            })
            .map(|n| n as u32)
            .filter(|&n| n > 0)
    });
    let plate_idx = content_plate_idx.or_else(|| hint_plate_idx.filter(|&n| n > 0));
    let plates = root.pointer("/context/plates").and_then(Value::as_array)?;
    let chosen = plate_idx
        .and_then(|idx| {
            plates.iter().find(|p| {
                p.get("index")
                    .and_then(|n| {
                        n.as_u64()
                            .or_else(|| n.as_str().and_then(|s| s.trim().parse().ok()))
                    })
                    .map(|n| n as u32)
                    == Some(idx)
            })
        })
        .or_else(|| {
            plates.iter().find(|p| {
                p.pointer("/thumbnail/url")
                    .and_then(Value::as_str)
                    .is_some_and(|u| !u.is_empty())
            })
        })?;
    let thumbnail_url = chosen
        .pointer("/thumbnail/url")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    if thumbnail_url.is_empty() {
        return None;
    }
    let resolved_idx = chosen
        .get("index")
        .and_then(Value::as_u64)
        .map(|n| n as u32)
        .or(plate_idx)
        .unwrap_or(1);
    let prediction_s = chosen.get("prediction").and_then(Value::as_u64);
    let weight_g = chosen
        .get("weight")
        .and_then(|w| {
            w.as_f64()
                .or_else(|| w.as_str().and_then(|s| s.parse().ok()))
        })
        .map(|f| f as f32);
    Some(SubtaskCoverInfo {
        plate_index: resolved_idx,
        thumbnail_url,
        prediction_s,
        weight_g,
    })
}

pub fn device_info_path() -> &'static str {
    "/v1/iot-service/api/user/device/info"
}

pub fn logout_path() -> &'static str {
    "/v1/user-service/my/logout"
}

pub fn device_version_path(dev_id: &str) -> String {
    format!(
        "/v1/iot-service/api/user/device/version?dev_id={}",
        crate::oauth::percent_encode_query(dev_id)
    )
}

pub fn ticket_path(ticket: &str) -> String {
    format!(
        "/v1/user-service/user/ticket/{}",
        crate::oauth::percent_encode_query(ticket)
    )
}

pub fn ticket_body(ticket: &str) -> Value {
    json!({ "ticket": ticket })
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CloudProfile {
    pub user_id: String,
    pub name: String,
    pub account: String,
}

pub fn login_body(account: &str, password: &str, code: Option<&str>) -> Value {
    let mut body = serde_json::Map::new();
    body.insert("account".into(), json!(account));
    if let Some(code) = code.filter(|c| !c.is_empty()) {
        body.insert("code".into(), json!(code));
    } else {
        body.insert("password".into(), json!(password));
    }
    Value::Object(body)
}

pub fn refresh_body(refresh_token: &str) -> Value {
    json!({ "refreshToken": refresh_token })
}

/// Numeric uid (MQTT topics use `u_{uid}`).
pub fn http_user_id(user_id: &str) -> String {
    let id = user_id.trim();
    id.strip_prefix("u_").unwrap_or(id).to_string()
}

/// iot-service `user-id` header: bambulab-cloud / Handy send `u_{uid}`.
pub fn iot_user_id(user_id: &str) -> String {
    let id = user_id.trim();
    if id.is_empty() {
        return String::new();
    }
    if id.starts_with("u_") {
        return id.to_string();
    }
    let numeric = http_user_id(id);
    if !numeric.is_empty() && numeric.bytes().all(|b| b.is_ascii_digit()) {
        return format!("u_{numeric}");
    }
    id.to_string()
}

pub fn upload_ticket_body(filename: &str, size: usize, md5_hex: &str) -> Value {
    json!({
        "filename": filename,
        "size": size,
        "hash": md5_hex,
    })
}

pub fn parse_bind_devices(v: &Value) -> Vec<CloudDevice> {
    let mut out = Vec::new();
    let candidates = [
        v.get("devices"),
        v.get("bind_list"),
        v.pointer("/data/devices"),
        v.pointer("/data/bind_list"),
        v.pointer("/data/list"),
    ];
    for list in candidates.into_iter().flatten() {
        let Some(arr) = list.as_array() else {
            continue;
        };
        for item in arr {
            if let Some(dev) = parse_device(item) {
                if !out.iter().any(|d: &CloudDevice| d.dev_id == dev.dev_id) {
                    out.push(dev);
                }
            }
        }
    }
    out
}

/// If `requested` is missing from `/bind`, use the first online bound printer.
/// Stale `cloud_serial` (e.g. an old P1) otherwise 403s ttcode against the H2 that is actually bound.
pub fn camera_serial_from_bind(requested: &str, devices: &[CloudDevice]) -> String {
    let requested = requested.trim();
    if devices.iter().any(|d| d.dev_id == requested) {
        return requested.to_string();
    }
    devices
        .iter()
        .find(|d| d.online && !d.dev_id.is_empty())
        .or_else(|| devices.iter().find(|d| !d.dev_id.is_empty()))
        .map(|d| d.dev_id.clone())
        .unwrap_or_else(|| requested.to_string())
}

fn parse_device(v: &Value) -> Option<CloudDevice> {
    let dev_id = string_field(v, &["dev_id", "devId", "device_id"])?;
    if dev_id.is_empty() {
        return None;
    }
    let name = string_field(v, &["name", "nickname", "dev_name"]).unwrap_or_default();
    let dev_name =
        string_field(v, &["dev_name", "dev_product_name", "dev_model_name"]).unwrap_or_default();
    let online = v
        .get("dev_online")
        .or_else(|| v.get("online"))
        .and_then(|val| {
            val.as_bool().or_else(|| {
                val.as_str()
                    .map(|s| s == "1" || s.eq_ignore_ascii_case("true"))
            })
        })
        .unwrap_or(false);
    let access_code = string_field(v, &["dev_access_code", "access_code", "user_access_code"])
        .unwrap_or_default();
    let dev_ver =
        string_field(v, &["dev_ver", "fw_ver", "ota_version", "sw_ver"]).unwrap_or_default();
    Some(CloudDevice {
        dev_id,
        name,
        online,
        dev_name,
        access_code,
        dev_ver,
    })
}

pub fn parse_camera_creds(v: &Value) -> Option<CameraCreds> {
    let data = v.get("data").unwrap_or(v);
    let uid = string_field(data, &["ttcode", "uid", "tutk_id"]).unwrap_or_default();
    let authkey = string_field(data, &["authkey", "auth_key"]).unwrap_or_default();
    let passwd = string_field(data, &["passwd", "password"]).unwrap_or_default();
    let region = string_field(data, &["region"]).unwrap_or_default();
    let channel = string_field(data, &["channel_name", "channel"]).unwrap_or_default();
    let app_id = string_field(data, &["app_id", "appId", "app", "license"]).unwrap_or_default();
    let token = string_field(data, &["token"]).unwrap_or_default();
    let stream_key = string_field(data, &["stream_key", "streamKey"]).unwrap_or_default();
    let stream_salt = string_field(data, &["stream_salt", "streamSalt"]).unwrap_or_default();
    let user = string_field(data, &["user", "local_uid"]).unwrap_or_default();
    let token = if token.is_empty() {
        stream_key.clone()
    } else {
        token
    };
    let kind = string_field(data, &["type", "proto"]).unwrap_or_default();
    let proto = if kind.eq_ignore_ascii_case("agora") || (uid.is_empty() && !channel.is_empty()) {
        CameraProto::Agora
    } else {
        CameraProto::Tutk
    };
    if uid.is_empty() && channel.is_empty() {
        return None;
    }
    Some(CameraCreds {
        proto,
        uid,
        authkey,
        passwd,
        region,
        channel,
        app_id,
        token,
        stream_key,
        stream_salt,
        user,
        device: String::new(),
    })
}

pub fn parse_upload_ticket(v: &Value) -> Result<UploadTicket, CloudApiError> {
    let data = v.get("data").unwrap_or(v);
    let put_url = first_url(
        data,
        &["url", "upload_url", "put_url", "signed_url", "uploadUrl"],
    )
    .or_else(|| {
        data.pointer("/url/put")
            .and_then(Value::as_str)
            .map(str::to_string)
    })
    .ok_or_else(|| CloudApiError::Message("upload ticket missing PUT url".into()))?;
    let public_url = first_url(
        data,
        &["public_url", "file_url", "get_url", "download_url", "url"],
    )
    .or_else(|| {
        data.pointer("/url/get")
            .and_then(Value::as_str)
            .map(str::to_string)
    })
    .unwrap_or_else(|| put_url.clone());
    let mut extra_headers = Vec::new();
    if let Some(Value::Object(map)) = data.get("headers").or_else(|| data.get("header")) {
        for (k, val) in map {
            if let Some(s) = val.as_str() {
                extra_headers.push((k.clone(), s.to_string()));
            }
        }
    }
    Ok(UploadTicket {
        put_url,
        public_url,
        extra_headers,
    })
}

fn first_url(v: &Value, keys: &[&str]) -> Option<String> {
    for key in keys {
        match v.get(*key) {
            Some(Value::String(s)) if s.starts_with("https://") => return Some(s.clone()),
            _ => {}
        }
    }
    None
}

pub fn parse_login(v: &Value) -> Result<LoginResult, CloudApiError> {
    let data = v.get("data").unwrap_or(v);
    let login_type = string_field(data, &["loginType", "login_type"]).unwrap_or_default();
    let access = string_field(data, &["accessToken", "access_token"]).unwrap_or_default();
    if access.is_empty()
        && (login_type.eq_ignore_ascii_case("verifyCode")
            || login_type.eq_ignore_ascii_case("verifycode")
            || login_type.to_ascii_lowercase().contains("code"))
    {
        return Ok(LoginResult::NeedsCode { login_type });
    }
    if access.is_empty() {
        return Err(CloudApiError::Message(
            "login did not return an access token (email code may be required)".into(),
        ));
    }
    let refresh = string_field(data, &["refreshToken", "refresh_token"]).unwrap_or_default();
    let user_id = string_field(data, &["userId", "user_id", "uid"]).unwrap_or_default();
    Ok(LoginResult::Tokens {
        access_token: access,
        refresh_token: refresh,
        user_id,
    })
}

pub fn parse_profile(v: &Value) -> CloudProfile {
    let data = v.get("data").unwrap_or(v);
    let user_id = string_field(data, &["uidStr", "uid", "userId", "user_id"]).unwrap_or_default();
    let name = string_field(data, &["name", "nickname", "nickName"]).unwrap_or_default();
    let account = string_field(data, &["account", "email"]).unwrap_or_default();
    CloudProfile {
        user_id,
        name,
        account,
    }
}

pub fn jwt_user_id(token: &str) -> Option<String> {
    let v = jwt_payload(token)?;
    let id = string_field(&v, &["uid", "userId", "user_id"])
        .or_else(|| string_field(&v, &["username", "sub"]))?;
    if id.contains('@') {
        return string_field(&v, &["uid", "userId", "user_id"]);
    }
    Some(http_user_id(&id))
}

/// `user-id` for iot-service (`ttcode`): JWT `username`, as bambulab-cloud sends.
pub fn jwt_iot_user_id(token: &str) -> Option<String> {
    let v = jwt_payload(token)?;
    string_field(&v, &["username"]).or_else(|| string_field(&v, &["uid", "userId", "user_id"]))
}

fn jwt_payload(token: &str) -> Option<Value> {
    let payload = token.split('.').nth(1)?;
    let mut b64 = payload.replace('-', "+").replace('_', "/");
    while b64.len() % 4 != 0 {
        b64.push('=');
    }
    let bytes = base64::Engine::decode(&base64::engine::general_purpose::STANDARD, b64).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn enrich_user_id(result: LoginResult, profile: Option<CloudProfile>) -> LoginResult {
    let LoginResult::Tokens {
        access_token,
        refresh_token,
        mut user_id,
    } = result
    else {
        return result;
    };
    if user_id.is_empty() {
        if let Some(p) = profile {
            user_id = p.user_id;
        }
    }
    if user_id.is_empty() {
        if let Some(id) = jwt_user_id(&access_token) {
            user_id = id;
        }
    }
    LoginResult::Tokens {
        access_token,
        refresh_token,
        user_id,
    }
}

pub fn parse_refresh(v: &Value) -> Result<(String, String), CloudApiError> {
    match parse_login(v)? {
        LoginResult::Tokens {
            access_token,
            refresh_token,
            ..
        } => Ok((access_token, refresh_token)),
        LoginResult::NeedsCode { login_type } => Err(CloudApiError::Message(format!(
            "refresh returned loginType {login_type}"
        ))),
    }
}

fn string_field(v: &Value, keys: &[&str]) -> Option<String> {
    for key in keys {
        if let Some(s) = v.get(*key).and_then(Value::as_str) {
            let s = s.trim();
            if !s.is_empty() {
                return Some(s.to_string());
            }
        }
        if let Some(n) = v.get(*key).and_then(Value::as_i64) {
            return Some(n.to_string());
        }
    }
    None
}

/// RFC 1321 MD5 hex (cloud upload `hash` field).
pub fn md5_hex(data: &[u8]) -> String {
    let digest = md5(data);
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

fn md5(data: &[u8]) -> [u8; 16] {
    let mut s = [0x6745_2301u32, 0xEFCD_AB89, 0x98BA_DCFE, 0x1032_5476];
    let mut buf = data.to_vec();
    let bit_len = (data.len() as u64) * 8;
    buf.push(0x80);
    while buf.len() % 64 != 56 {
        buf.push(0);
    }
    buf.extend_from_slice(&bit_len.to_le_bytes());
    for chunk in buf.as_chunks::<64>().0 {
        let mut w = [0u32; 16];
        for (i, word) in w.iter_mut().enumerate() {
            let o = i * 4;
            let mut bytes = [0u8; 4];
            bytes.copy_from_slice(&chunk[o..o + 4]);
            *word = u32::from_le_bytes(bytes);
        }
        let (mut a, mut b, mut c, mut d) = (s[0], s[1], s[2], s[3]);
        for i in 0..64 {
            let (f, g) = if i < 16 {
                ((b & c) | ((!b) & d), i)
            } else if i < 32 {
                ((d & b) | ((!d) & c), (5 * i + 1) % 16)
            } else if i < 48 {
                (b ^ c ^ d, (3 * i + 5) % 16)
            } else {
                (c ^ (b | (!d)), (7 * i) % 16)
            };
            let k = MD5_K[i];
            let sum = a
                .wrapping_add(f)
                .wrapping_add(k)
                .wrapping_add(w[g])
                .rotate_left(MD5_S[i]);
            let new_b = b.wrapping_add(sum);
            a = d;
            d = c;
            c = b;
            b = new_b;
        }
        s[0] = s[0].wrapping_add(a);
        s[1] = s[1].wrapping_add(b);
        s[2] = s[2].wrapping_add(c);
        s[3] = s[3].wrapping_add(d);
    }
    let mut out = [0u8; 16];
    for (i, word) in s.iter().enumerate() {
        out[i * 4..(i + 1) * 4].copy_from_slice(&word.to_le_bytes());
    }
    out
}

const MD5_S: [u32; 64] = [
    7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20, 5, 9,
    14, 20, 5, 9, 14, 20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 6, 10, 15,
    21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
];

const MD5_K: [u32; 64] = [
    0xd76a_a478,
    0xe8c7_b756,
    0x2420_70db,
    0xc1bd_ceee,
    0xf57c_0faf,
    0x4787_c62a,
    0xa830_4613,
    0xfd46_9501,
    0x6980_98d8,
    0x8b44_f7af,
    0xffff_5bb1,
    0x895c_d7be,
    0x6b90_1122,
    0xfd98_7193,
    0xa679_438e,
    0x49b4_0821,
    0xf61e_2562,
    0xc040_b340,
    0x265e_5a51,
    0xe9b6_c7aa,
    0xd62f_105d,
    0x0244_1453,
    0xd8a1_e681,
    0xe7d3_fbc8,
    0x21e1_cde6,
    0xc337_07d6,
    0xf4d5_0d87,
    0x455a_14ed,
    0xa9e3_e905,
    0xfcef_a3f8,
    0x676f_02d9,
    0x8d2a_4c8a,
    0xfffa_3942,
    0x8771_f681,
    0x6d9d_6122,
    0xfde5_380c,
    0xa4be_ea44,
    0x4bde_cfa9,
    0xf6bb_4b60,
    0xbebf_bc70,
    0x289b_7ec6,
    0xeaa1_27fa,
    0xd4ef_3085,
    0x0488_1d05,
    0xd9d4_d039,
    0xe6db_99e5,
    0x1fa2_7cf8,
    0xc4ac_5665,
    0xf429_2244,
    0x432a_ff97,
    0xab94_23a7,
    0xfc93_a039,
    0x655b_59c3,
    0x8f0c_cc92,
    0xffef_f47d,
    0x8584_5dd1,
    0x6fa8_7e4f,
    0xfe2c_e6e0,
    0xa301_4314,
    0x4e08_11a1,
    0xf753_7e82,
    0xbd3a_f235,
    0x2ad7_d2bb,
    0xeb86_d391,
];

#[derive(Debug, Clone)]
pub struct CloudApi {
    pub region: String,
    pub access_token: String,
    pub refresh_token: String,
    pub user_id: String,
}

impl CloudApi {
    pub fn new(
        region: impl Into<String>,
        access_token: impl Into<String>,
        refresh_token: impl Into<String>,
    ) -> Self {
        Self {
            region: region.into(),
            access_token: access_token.into(),
            refresh_token: refresh_token.into(),
            user_id: String::new(),
        }
    }

    pub fn with_user_id(mut self, user_id: impl Into<String>) -> Self {
        self.user_id = http_user_id(&user_id.into());
        self
    }

    /// Construct a `CloudApi` from `cloud_region`, `cloud_token`, `cloud_refresh`,
    /// and `cloud_user` stored under `dir`.
    pub fn from_config_dir(dir: &std::path::Path) -> Result<Self, CloudApiError> {
        let session = crate::cloud::load_cloud_session(dir)
            .map_err(|e| CloudApiError::Message(format!("load cloud session: {e}")))?;
        if session.access_token.is_empty() && session.refresh_token.is_empty() {
            return Err(CloudApiError::Message(
                "not signed in to Bambu Cloud (missing cloud_token and cloud_refresh)".into(),
            ));
        }
        let mut api = Self::new(session.region, session.access_token, session.refresh_token);
        if !session.user_id.is_empty() {
            api = api.with_user_id(session.user_id);
        } else if let Some(id) = jwt_user_id(&api.access_token) {
            api = api.with_user_id(id);
        }
        Ok(api)
    }

    /// Construct a `CloudApi` from `dir`, auto-importing from `~/.config/BambuStudio`
    /// if credentials are missing and proactively refreshing when the JWT is absent or expired.
    pub fn from_config_dir_auto_refresh(dir: &std::path::Path) -> Result<Self, CloudApiError> {
        let _ = crate::studio_import::auto_import_if_needed(dir);
        let mut api = Self::from_config_dir(dir)?;
        let needs_proactive_refresh =
            api.access_token.is_empty() || jwt_is_expired(&api.access_token, 60);
        if needs_proactive_refresh && !api.refresh_token.is_empty() && api.refresh().is_ok() {
            persist_refreshed_tokens(dir, &api);
        }
        Ok(api)
    }

    /// Load `CloudApi` from `dir`, run `f`, and on HTTP 401 automatically refresh the
    /// session token, persist the refreshed `cloud_token` / `cloud_refresh` back to `dir`,
    /// and retry `f` once.
    pub fn run_with_refresh<T, F>(dir: &std::path::Path, mut f: F) -> Result<T, CloudApiError>
    where
        F: FnMut(&CloudApi) -> Result<T, CloudApiError>,
    {
        let mut api = Self::from_config_dir_auto_refresh(dir)?;
        let prev_access = api.access_token.clone();
        let prev_refresh = api.refresh_token.clone();
        let res = api.with_retry(|a| f(a));
        if api.access_token != prev_access || api.refresh_token != prev_refresh {
            persist_refreshed_tokens(dir, &api);
        }
        res
    }

    /// iot-service `user-id`: JWT `username`, else `u_{uid}`.
    pub fn auth_user_id(&self) -> String {
        if let Some(id) = jwt_iot_user_id(&self.access_token) {
            return iot_user_id(&id);
        }
        iot_user_id(&self.user_id)
    }

    /// Plugin `bambu_network_get_user_id` is digits; JWT usernames stay `u_{uid}`.
    pub fn ttcode_user_id(&self) -> String {
        if jwt_iot_user_id(&self.access_token).is_some() {
            self.auth_user_id()
        } else {
            http_user_id(&self.user_id)
        }
    }

    fn host(&self) -> &'static str {
        api_host(&self.region)
    }

    #[cfg(test)]
    fn json_headers(&self, json_body: bool) -> Vec<(&str, String)> {
        self.json_headers_as(&self.auth_user_id(), json_body)
    }

    fn json_headers_as(&self, uid: &str, json_body: bool) -> Vec<(&str, String)> {
        let mut h = vec![("Accept", "application/json".into())];
        if json_body {
            h.push(("Content-Type", "application/json".into()));
        }
        if !self.access_token.is_empty() {
            h.push(("Authorization", format!("Bearer {}", self.access_token)));
        }
        if !uid.is_empty() {
            h.push(("user-id", uid.to_string()));
        }
        for (k, v) in slicer_http_headers(&slicer_device_id()) {
            h.push((k, v));
        }
        if let Some(creds) = loaded_slicer_creds() {
            let unix_ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0);
            if let Ok(extra) = http_security_headers(creds, unix_ms) {
                h.extend(extra);
            }
        }
        h
    }

    pub(crate) fn send_json(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
    ) -> Result<Value, CloudApiError> {
        self.send_json_typed(method, path, body, body.is_some(), None)
    }

    pub(crate) fn send_json_typed(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
        json_content_type: bool,
        user_id: Option<&str>,
    ) -> Result<Value, CloudApiError> {
        let payload = body.map(serde_json::to_vec).transpose()?;
        let uid = user_id
            .map(str::to_string)
            .unwrap_or_else(|| self.auth_user_id());
        let owned = self.json_headers_as(&uid, json_content_type);
        let headers: Vec<(&str, &str)> = owned.iter().map(|(k, v)| (*k, v.as_str())).collect();
        tracing::debug!(
            target: "elysian_protocol::cloud",
            method,
            host = self.host(),
            path,
            body_bytes = payload.as_ref().map(Vec::len).unwrap_or(0),
            user_id_len = uid.len(),
            user_id_u_prefix = uid.starts_with("u_"),
            token_len = self.access_token.len(),
            token_jwt_dots = self.access_token.bytes().filter(|&b| b == b'.').count(),
            "cloud HTTPS request"
        );
        let resp = https::request(method, self.host(), path, &headers, payload.as_deref())?;
        let retry_after = resp
            .headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("retry-after"))
            .map(|(_, v)| v.as_str());
        let text = resp.body_text();
        tracing::debug!(
            target: "elysian_protocol::cloud",
            method,
            path,
            status = resp.status,
            retry_after,
            body_len = text.len(),
            body_keys = %json_field_names(&text),
            error_code = json_error_code(&text),
            "cloud HTTPS response"
        );
        if resp.status < 200 || resp.status >= 300 {
            return Err(CloudApiError::Message(cloud_http_error(resp.status, &text)));
        }
        if text.trim().is_empty() {
            return Ok(json!({}));
        }
        Ok(serde_json::from_str(&text)?)
    }

    pub fn list_devices(&self) -> Result<Vec<CloudDevice>, CloudApiError> {
        let v = self.send_json("GET", bind_path(), None)?;
        Ok(parse_bind_devices(&v))
    }

    /// Fetch cloud devices via `/v1/iot-service/api/user/print?force=true`, falling back
    /// to `/v1/iot-service/api/user/bind` when empty or unavailable.
    pub fn list_user_print_devices(&self) -> Result<Vec<CloudDevice>, CloudApiError> {
        if let Ok(v) = self.send_json("GET", user_print_path(), None) {
            let devs = parse_bind_devices(&v);
            if !devs.is_empty() {
                return Ok(devs);
            }
        }
        self.list_devices()
    }

    /// Fetch Print History tasks from `GET /v1/user-service/my/tasks`.
    pub fn get_user_tasks(
        &self,
        dev_id: Option<&str>,
        status: i32,
        offset: i32,
        limit: i32,
    ) -> Result<TaskListResponse, CloudApiError> {
        let path = user_tasks_path(dev_id, status, offset, limit);
        let v = self.send_json("GET", &path, None)?;
        Ok(parse_user_tasks(&v))
    }

    /// Fetch a single task record from `GET /v1/user-service/my/task/<id>`.
    pub fn get_user_task_detail(&self, task_id: &str) -> Result<Value, CloudApiError> {
        let path = user_task_detail_path(task_id);
        self.send_json("GET", &path, None)
    }

    /// Fetch active/recent print subtask metadata (cover thumbnail URL + plate index)
    /// from `GET /v1/iot-service/api/user/task/<subtask_id>`.
    pub fn get_subtask_info(&self, subtask_id: &str) -> Result<Value, CloudApiError> {
        let path = iot_subtask_path(subtask_id);
        self.send_json("GET", &path, None)
    }

    /// Rename a cloud-bound printer via `PATCH /v1/iot-service/api/user/device/info`.
    pub fn rename_device(&self, dev_id: &str, dev_name: &str) -> Result<Value, CloudApiError> {
        let body = json!({
            "dev_id": dev_id,
            "dev_name": dev_name,
        });
        self.send_json("PATCH", device_info_path(), Some(&body))
    }

    /// Log out the active cloud session via `POST /v1/user-service/my/logout`.
    pub fn logout(&self) -> Result<(), CloudApiError> {
        if self.access_token.is_empty() {
            return Ok(());
        }
        // Stock uses all-lowercase `refreshtoken` with empty string; Bearer alone authorizes.
        let body = json!({ "refreshtoken": "" });
        let _ = self.send_json("POST", logout_path(), Some(&body))?;
        Ok(())
    }

    /// Fetch cloud OTA firmware catalogue from `GET /v1/iot-service/api/user/device/version?dev_id=`.
    /// Filters out `status == "beta"` entries unless `include_beta` is true.
    pub fn get_device_version(
        &self,
        dev_id: &str,
        include_beta: bool,
    ) -> Result<Value, CloudApiError> {
        let path = device_version_path(dev_id);
        let v = self.send_json("GET", &path, None)?;
        if include_beta {
            Ok(v)
        } else {
            Ok(filter_device_version_beta(&v))
        }
    }

    pub fn ttcode(&self, dev_id: &str) -> Result<CameraCreds, CloudApiError> {
        self.mint_camera_creds(dev_id)
    }

    /// Resolve `/bind` serial, then POST ttcode (Studio `dev|fw|proto`).
    pub fn mint_camera_creds(&self, serial: &str) -> Result<CameraCreds, CloudApiError> {
        self.mint_camera_creds_with(serial, None)
    }

    /// `firmware` is MQTT `ota` / Studio `dev_ver` (e.g. `01.02.00.00`).
    pub fn mint_camera_creds_with(
        &self,
        serial: &str,
        firmware: Option<&str>,
    ) -> Result<CameraCreds, CloudApiError> {
        let (serial, bind_fw) = match self.list_devices() {
            Ok(devs) => {
                let serial = camera_serial_from_bind(serial, &devs);
                let bind_fw = devs
                    .iter()
                    .find(|d| d.dev_id == serial)
                    .map(|d| d.dev_ver.trim().to_string())
                    .filter(|v| !v.is_empty());
                tracing::debug!(
                    target: "elysian_protocol::cloud",
                    requested = %redact_id(&serial),
                    device_count = devs.len(),
                    bind_fw_len = bind_fw.as_ref().map(String::len).unwrap_or(0),
                    "bind for camera mint"
                );
                (serial, bind_fw)
            }
            Err(err) => {
                tracing::debug!(
                    target: "elysian_protocol::cloud",
                    error = %err,
                    "bind list failed; using requested serial"
                );
                (serial.trim().to_string(), None)
            }
        };
        let owned = firmware
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_string)
            .or_else(|| {
                std::env::var("BAMBU_DEV_VER")
                    .ok()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
            })
            .or(bind_fw);
        let fw = owned.as_deref();
        tracing::debug!(
            target: "elysian_protocol::cloud",
            requested = %redact_id(&serial),
            firmware = fw.unwrap_or(""),
            "mint camera creds"
        );
        // Always advertise both TUTK and Agora so printers whose remote liveview
        // uses TUTK (such as H2C / O1C2) receive TUTK credentials instead of being
        // forced onto Agora when firmware is known.
        let protocols: &[&str] = default_camera_protocols();
        let mut creds = self.ttcode_with(&serial, fw, protocols)?;
        creds.device = serial;
        Ok(creds)
    }

    /// Studio `NetworkAgent::get_camera_url`: `dev|fw|proto[|channel]`.
    /// Non-403 failures may retry `"agora"`; iot-service 403 is not retried.
    pub fn get_camera_url(&self, key: &str) -> Result<CameraCreds, CloudApiError> {
        let parsed = parse_camera_url_key(key);
        let protocols: Vec<&str> = parsed.protocols.iter().map(String::as_str).collect();
        let first = self.ttcode_post(
            &parsed.dev_id,
            parsed.firmware.as_deref(),
            &protocols,
            parsed.channel.as_deref(),
        );
        match first {
            Ok(creds) => Ok(creds),
            Err(err) if !ttcode_should_retry_protocol(&err) => Err(err),
            Err(err) => {
                let agora_only = protocols.len() != 1 || protocols.first() != Some(&"agora");
                if agora_only {
                    match self.ttcode_post(
                        &parsed.dev_id,
                        parsed.firmware.as_deref(),
                        &["agora"],
                        parsed.channel.as_deref(),
                    ) {
                        Ok(creds) => return Ok(creds),
                        Err(retry) if !ttcode_should_retry_protocol(&retry) => return Err(retry),
                        Err(_) => {}
                    }
                }
                Err(err)
            }
        }
    }

    pub fn ttcode_with(
        &self,
        dev_id: &str,
        firmware: Option<&str>,
        protocols: &[&str],
    ) -> Result<CameraCreds, CloudApiError> {
        self.ttcode_post(dev_id, firmware, protocols, None)
    }

    fn ttcode_post(
        &self,
        dev_id: &str,
        firmware: Option<&str>,
        protocols: &[&str],
        channel: Option<&str>,
    ) -> Result<CameraCreds, CloudApiError> {
        let mut body = ttcode_post_body(dev_id, firmware, protocols);
        if let Some(ch) = channel.filter(|c| !c.is_empty()) {
            body["channel"] = json!(ch);
        }
        let uid = self.ttcode_user_id();
        tracing::debug!(
            target: "elysian_protocol::cloud",
            dev = %redact_id(dev_id),
            firmware = firmware.unwrap_or(""),
            protocols = ?protocols,
            channel_set = channel.map(|c| !c.is_empty()).unwrap_or(false),
            user_id_len = uid.len(),
            user_id_u_prefix = uid.starts_with("u_"),
            "POST ttcode"
        );
        let v =
            self.send_json_typed("POST", ttcode_path(), Some(&body), true, Some(uid.as_str()))?;
        let creds = parse_camera_creds(&v).ok_or_else(|| {
            CloudApiError::Message("ttcode response missing uid/authkey/channel".into())
        })?;
        tracing::debug!(
            target: "elysian_protocol::cloud",
            proto = ?creds.proto,
            has_channel = !creds.channel.is_empty(),
            has_token = !creds.token.is_empty(),
            has_ttcode = !creds.uid.is_empty(),
            token_prefix = %agora_token_kind(&creds.token),
            "ttcode parsed"
        );
        Ok(creds)
    }

    pub fn request_upload(
        &self,
        filename: &str,
        bytes: &[u8],
    ) -> Result<UploadTicket, CloudApiError> {
        let hash = md5_hex(bytes);
        let body = upload_ticket_body(filename, bytes.len(), &hash);
        let v = self.send_json("POST", upload_path(), Some(&body))?;
        parse_upload_ticket(&v)
    }

    pub fn put_file(&self, ticket: &UploadTicket, bytes: &[u8]) -> Result<(), CloudApiError> {
        let mut headers: Vec<(&str, &str)> = vec![("Content-Type", "application/octet-stream")];
        let extra: Vec<(String, String)> = ticket.extra_headers.clone();
        for (k, v) in &extra {
            headers.push((k.as_str(), v.as_str()));
        }
        let resp = https::request_url("PUT", &ticket.put_url, &headers, Some(bytes))?;
        if resp.status < 200 || resp.status >= 300 {
            return Err(CloudApiError::Message(format!(
                "cloud PUT HTTP {}",
                resp.status
            )));
        }
        Ok(())
    }

    pub fn upload_file(&self, filename: &str, bytes: &[u8]) -> Result<UploadTicket, CloudApiError> {
        let ticket = self.request_upload(filename, bytes)?;
        self.put_file(&ticket, bytes)?;
        Ok(ticket)
    }

    pub fn list_filaments(&self) -> Result<Vec<crate::FilamentSpool>, CloudApiError> {
        let v = self.send_json("GET", crate::filament_v2_path(), None)?;
        Ok(crate::parse_cloud_filaments(&v))
    }

    pub fn list_filaments_query(
        &self,
        params: &crate::spools::FilamentQueryParams,
    ) -> Result<Vec<crate::FilamentSpool>, CloudApiError> {
        let path = crate::spools::filament_v2_list_path(params);
        let v = self.send_json("GET", &path, None)?;
        Ok(crate::parse_cloud_filaments(&v))
    }

    pub fn get_filament_config(&self) -> Result<Value, CloudApiError> {
        self.send_json("GET", crate::spools::filament_config_path(), None)
    }

    pub fn sync_slot_mappings(
        &self,
        params: &crate::spools::SlotMappingsSyncParams,
    ) -> Result<Value, CloudApiError> {
        if !crate::spools::slot_mappings_valid(params) {
            return Err(CloudApiError::Message(
                "invalid slot mapping (empty amsSn/slotId or negative id)".into(),
            ));
        }
        let body = crate::spools::slot_mappings_sync_body(params);
        self.send_json(
            "POST",
            crate::spools::filament_v2_slot_mappings_sync_path(),
            Some(&body),
        )
    }

    pub fn get_soft_match_pending(
        &self,
        dev_id: &str,
        ams_sn: &str,
    ) -> Result<crate::spools::SoftMatchPendingResponse, CloudApiError> {
        let path = crate::spools::filament_v2_soft_match_pending_query_path(dev_id, ams_sn);
        // Stock keeps Content-Type: application/json on this GET.
        let v = self.send_json_typed("GET", &path, None, true, None)?;
        Ok(crate::spools::parse_soft_match_pending(&v))
    }

    pub fn post_soft_match_pending(
        &self,
        action: &str,
        spool_id: i64,
        target_spool_id: i64,
    ) -> Result<Value, CloudApiError> {
        let body = crate::spools::soft_match_pending_action_body(action, spool_id, target_spool_id);
        self.send_json(
            "POST",
            crate::spools::filament_v2_soft_match_pending_path(),
            Some(&body),
        )
    }

    pub fn create_filament(
        &self,
        spool: &crate::FilamentSpool,
    ) -> Result<crate::FilamentSpool, CloudApiError> {
        let body = crate::spool_to_cloud_json(spool);
        let v = self.send_json("POST", crate::filament_v2_path(), Some(&body))?;
        Ok(crate::spool_from_cloud_json(&v)
            .or_else(|| crate::parse_cloud_filaments(&v).into_iter().next())
            .unwrap_or_else(|| {
                let mut next = spool.clone();
                next.cloud_synced = true;
                next
            }))
    }

    pub fn update_filament(
        &self,
        spool: &crate::FilamentSpool,
    ) -> Result<crate::FilamentSpool, CloudApiError> {
        let body = crate::spool_to_cloud_json(spool);
        let v = self.send_json("PUT", crate::filament_v2_path(), Some(&body))?;
        Ok(crate::spool_from_cloud_json(&v).unwrap_or_else(|| {
            let mut next = spool.clone();
            next.cloud_synced = true;
            next
        }))
    }

    pub fn delete_filaments(&self, ids: &[String]) -> Result<(), CloudApiError> {
        let body = crate::batch_delete_body(ids);
        let _ = self.send_json("DELETE", crate::filament_v2_batch_path(), Some(&body))?;
        Ok(())
    }

    pub fn delete_filaments_with_rfids(
        &self,
        ids: &[String],
        rfids: &[String],
    ) -> Result<(), CloudApiError> {
        let body = crate::spools::batch_delete_params_body(ids, rfids);
        let _ = self.send_json("DELETE", crate::filament_v2_batch_path(), Some(&body))?;
        Ok(())
    }

    pub fn sync_ams_weights(&self, body: &Value) -> Result<Value, CloudApiError> {
        self.send_json("POST", crate::filament_v2_ams_sync_path(), Some(body))
    }

    /// Typed `POST /v1/design-user-service/my/filament/v2/ams/sync` (`02.08.01`+).
    /// Rejects empty `dev_id` or `items` locally (`-32`) without issuing an HTTP request.
    pub fn sync_ams_filaments(
        &self,
        params: &crate::spools::AmsSyncParams,
    ) -> Result<Value, CloudApiError> {
        if !crate::spools::ams_sync_valid(params) {
            return Err(CloudApiError::Message(
                "ams/sync (-32): devId and items must be non-empty".into(),
            ));
        }
        let body = crate::spools::ams_sync_body(params);
        self.send_json("POST", crate::filament_v2_ams_sync_path(), Some(&body))
    }

    pub fn login(
        region: &str,
        account: &str,
        password: &str,
        code: Option<&str>,
    ) -> Result<LoginResult, CloudApiError> {
        let api = CloudApi::new(region, String::new(), String::new());
        let v = api.send_json(
            "POST",
            login_path(),
            Some(&login_body(account, password, code)),
        )?;
        parse_login(&v)
    }

    pub fn login_with_ticket(region: &str, ticket: &str) -> Result<LoginResult, CloudApiError> {
        let ticket = ticket.trim();
        if ticket.is_empty() {
            return Err(CloudApiError::Message("empty oauth ticket".into()));
        }
        let api = CloudApi::new(region, String::new(), String::new());
        let v = api.send_json("POST", &ticket_path(ticket), Some(&ticket_body(ticket)))?;
        let parsed = parse_login(&v)?;
        let api = match &parsed {
            LoginResult::Tokens { access_token, .. } => {
                CloudApi::new(region, access_token.clone(), String::new())
            }
            LoginResult::NeedsCode { login_type } => {
                return Err(CloudApiError::Message(format!(
                    "oauth ticket returned loginType {login_type}"
                )));
            }
        };
        let profile = api.profile().ok();
        Ok(enrich_user_id(parsed, profile))
    }

    pub fn profile(&self) -> Result<CloudProfile, CloudApiError> {
        let v = self.send_json("GET", profile_path(), None)?;
        Ok(parse_profile(&v))
    }

    /// Download raw bytes from an absolute `https://` URL (e.g. cloud plate cover thumbnail).
    pub fn download_public_url_bytes(url: &str) -> Result<Vec<u8>, CloudApiError> {
        let resp = https::request_url("GET", url, &[], None)?;
        if resp.status < 200 || resp.status >= 300 {
            return Err(CloudApiError::Message(format!(
                "HTTP {} fetching thumbnail URL",
                resp.status
            )));
        }
        Ok(resp.body)
    }

    /// `GET /v1/design-user-service/my/preference` (`bambu_network_get_mw_user_preference`).
    pub fn get_mw_user_preference(&self) -> Result<Value, CloudApiError> {
        self.send_json("GET", mw_user_preference_path(), None)
    }

    /// `GET /v1/design-service/my/design/recommend?seed=&limit=` (`bambu_network_get_mw_user_4ulist`).
    pub fn get_mw_user_recommend(&self, seed: i32, limit: i32) -> Result<Value, CloudApiError> {
        self.send_json("GET", &mw_user_recommend_path(seed, limit), None)
    }

    /// `GET /v1/comment-service/rating/inst/<instance_id>` (`bambu_network_get_model_mall_rating`).
    pub fn get_model_mall_rating(&self, instance_id: i64) -> Result<Value, CloudApiError> {
        self.send_json("GET", &model_mall_rating_inst_path(instance_id), None)
    }

    /// `PUT /v1/comment-service/rating/<rating_id>` (`bambu_network_put_model_mall_rating`).
    pub fn put_model_mall_rating(
        &self,
        rating_id: i64,
        score: i32,
        content: &str,
        images: &[String],
    ) -> Result<Value, CloudApiError> {
        let body = json!({
            "content": content,
            "images": images,
            "score": score,
        });
        self.send_json("PUT", &model_mall_rating_put_path(rating_id), Some(&body))
    }

    /// `GET /v1/user-service/my/ossconfig?useType=1` with `s3config` fallback (`bambu_network_get_oss_config`).
    pub fn get_oss_config(&self, use_type: u32) -> Result<Value, CloudApiError> {
        self.send_json("GET", &oss_config_path(use_type), None)
            .or_else(|_| self.send_json("GET", &s3_config_path(use_type), None))
    }

    /// `GET /v1/iot-service/api/user/project/<project_id>?profile_id=<profile_id>` (`bambu_network_get_slice_info`).
    pub fn get_user_project_detail(
        &self,
        project_id: &str,
        profile_id: &str,
    ) -> Result<Value, CloudApiError> {
        self.send_json(
            "GET",
            &user_project_detail_path(project_id, profile_id),
            None,
        )
    }

    /// `POST /v1/user-service/device/region` (`bambu_network_post_device_region`, `02.08.04`+).
    pub fn post_device_region(&self, client_type: &str) -> Result<Value, CloudApiError> {
        let params = DeviceRegionParams {
            client_type: client_type.to_string(),
            ..DeviceRegionParams::default()
        };
        self.post_device_region_params(&params)
    }

    /// `POST /v1/user-service/device/region` with full [`DeviceRegionParams`] (dropping
    /// `device_id`, `country`, and `x_client_country` to match stock `02.08.04.60`).
    pub fn post_device_region_params(
        &self,
        params: &DeviceRegionParams,
    ) -> Result<Value, CloudApiError> {
        let body = build_device_region_body(params);
        self.send_json("POST", device_region_path(), Some(&body))
    }

    /// `GET /v1/user-service/minors/decisions?sceneCodes=...` (`bambu_network_get_minors_decisions`, `02.09.01`+).
    /// Rejects logged-out callers and empty/duplicate `scene_codes` locally (`-61`, no HTTP request),
    /// and omits `Content-Type` on the `GET` request.
    pub fn get_minors_decisions(&self, scene_codes: &[&str]) -> Result<Value, CloudApiError> {
        if self.access_token.is_empty() {
            return Err(CloudApiError::Message(
                "minors/decisions (-61): requires signed-in bearer token".into(),
            ));
        }
        if !minors_scene_codes_valid(scene_codes) {
            return Err(CloudApiError::Message(
                "minors/decisions (-61): scene_codes must be non-empty and unique".into(),
            ));
        }
        self.send_json_typed(
            "GET",
            &minors_decisions_path(scene_codes),
            None,
            false,
            None,
        )
    }

    /// Typed strict-validated `GET /v1/user-service/minors/decisions` returning results in request order.
    pub fn get_minors_decisions_parsed(
        &self,
        scene_codes: &[&str],
    ) -> Result<Vec<MinorsDecisionResult>, CloudApiError> {
        let raw = self.get_minors_decisions(scene_codes)?;
        parse_minors_decisions(&raw.to_string(), scene_codes)
    }

    /// `POST /v1/user-service/my/familyhub/child-registration/key` (`bambu_network_get_child_registration_key`, `02.09.01`+).
    /// Rejects logged-out callers locally (`-62`, no HTTP request).
    pub fn get_child_registration_key(&self) -> Result<Value, CloudApiError> {
        if self.access_token.is_empty() {
            return Err(CloudApiError::Message(
                "child-registration/key (-62): requires signed-in bearer token".into(),
            ));
        }
        let body = json!({});
        self.send_json("POST", child_registration_key_path(), Some(&body))
    }

    pub fn refresh(&mut self) -> Result<(), CloudApiError> {
        if self.refresh_token.is_empty() {
            return Err(CloudApiError::Message(
                "no cloud_refresh token (sign in again)".into(),
            ));
        }
        let body = refresh_body(&self.refresh_token);
        let v = match self.send_json("POST", refresh_path(), Some(&body)) {
            Ok(v) => v,
            Err(err) if auth_rejected(&err) => {
                let access = self.access_token.clone();
                self.access_token.clear();
                let retry = self.send_json("POST", refresh_path(), Some(&body));
                self.access_token = access;
                retry?
            }
            Err(err) => return Err(err),
        };
        let (access, refresh) = parse_refresh(&v)?;
        self.access_token = access;
        if !refresh.is_empty() {
            self.refresh_token = refresh;
        }
        if self.user_id.is_empty() {
            if let Some(id) = jwt_user_id(&self.access_token) {
                self.user_id = id;
            }
        }
        Ok(())
    }

    pub fn with_retry<T>(
        &mut self,
        mut op: impl FnMut(&CloudApi) -> Result<T, CloudApiError>,
    ) -> Result<T, CloudApiError> {
        if self.user_id.is_empty() {
            if let Some(id) = jwt_user_id(&self.access_token) {
                self.user_id = id;
            }
        }
        match op(self) {
            Err(err) if auth_rejected(&err) => {
                self.refresh().map_err(|refresh_err| {
                    CloudApiError::Message(format!(
                        "{err}; refresh failed ({refresh_err}) — sign in again"
                    ))
                })?;
                op(self)
            }
            other => other,
        }
    }
}

fn auth_rejected(err: &CloudApiError) -> bool {
    let msg = err.to_string();
    let lower = msg.to_ascii_lowercase();
    msg.contains("HTTP 401")
        || lower.contains("unauthorized")
        || lower.contains("token expired")
        || lower.contains("invalid token")
}

/// Return `true` when `token` is a JWT whose `exp` claim is within `leeway_secs` of now.
/// Non-JWT tokens or tokens without an `exp` claim return `false`.
pub(crate) fn jwt_is_expired(token: &str, leeway_secs: u64) -> bool {
    let mut parts = token.split('.');
    let _hdr = parts.next();
    let Some(payload_b64) = parts.next() else {
        return false;
    };
    if parts.next().is_none() {
        return false;
    }
    let Ok(bytes) = base64_url_decode(payload_b64) else {
        return false;
    };
    let Ok(v) = serde_json::from_slice::<Value>(&bytes) else {
        return false;
    };
    let Some(exp) = v.get("exp").and_then(Value::as_u64) else {
        return false;
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    now.saturating_add(leeway_secs) >= exp
}

fn base64_url_decode(input: &str) -> Result<Vec<u8>, base64::DecodeError> {
    use base64::Engine;
    base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(input.trim_end_matches('='))
}

fn persist_refreshed_tokens(dir: &std::path::Path, api: &CloudApi) {
    let mut session = crate::cloud::load_cloud_session(dir).unwrap_or_default();
    if session.region.is_empty() && !api.region.is_empty() {
        session.region = api.region.clone();
    }
    if !api.access_token.is_empty() {
        session.access_token = api.access_token.clone();
    }
    if !api.refresh_token.is_empty() {
        session.refresh_token = api.refresh_token.clone();
    }
    if !api.user_id.is_empty() {
        session.user_id = api.user_id.clone();
    }
    let _ = crate::cloud::save_cloud_session(dir, &session);
}

fn json_error_code(text: &str) -> Option<i64> {
    serde_json::from_str::<Value>(text).ok().and_then(|v| {
        v.get("code")
            .and_then(|c| c.as_i64().or_else(|| c.as_u64().map(|n| n as i64)))
            .or_else(|| {
                v.get("code")
                    .and_then(Value::as_str)
                    .and_then(|s| s.parse().ok())
            })
    })
}

fn json_error_hint(text: &str) -> String {
    let parsed = serde_json::from_str::<Value>(text).ok();
    let code = json_error_code(text);
    let msg = parsed
        .as_ref()
        .and_then(|v| {
            v.get("error")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .or_else(|| {
                    v.get("message")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                })
        })
        .unwrap_or_default();
    match (code, msg.is_empty()) {
        (Some(code), false) => format!("error code {code}: {msg}"),
        (Some(code), true) => format!("error code {code}"),
        (None, false) => msg,
        (None, true) => String::new(),
    }
}

/// Default camera protocol list advertised on `POST /v1/iot-service/api/user/ttcode`.
/// Always includes `"tutk"` so H2C / O1C2 receives TUTK credentials.
pub fn default_camera_protocols() -> &'static [&'static str] {
    &["tutk", "agora"]
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UserTask {
    pub id: String,
    pub title: String,
    pub device_id: String,
    pub device_name: String,
    pub cover: String,
    pub status: i64,
    pub start_time: String,
    pub end_time: String,
    pub profile_id: String,
    pub design_id: String,
    pub design_title: String,
    pub mode: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TaskListResponse {
    pub total: u64,
    pub hits: Vec<UserTask>,
}

pub fn parse_user_tasks(v: &Value) -> TaskListResponse {
    let data = v.get("data").unwrap_or(v);
    let total = data.get("total").and_then(Value::as_u64).unwrap_or(0);
    let hits = data
        .get("hits")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .map(|item| UserTask {
                    id: string_field(item, &["id"]).unwrap_or_default(),
                    title: string_field(item, &["title"]).unwrap_or_default(),
                    device_id: string_field(item, &["deviceId", "device_id"]).unwrap_or_default(),
                    device_name: string_field(item, &["deviceName", "device_name"])
                        .unwrap_or_default(),
                    cover: string_field(item, &["cover"]).unwrap_or_default(),
                    status: item.get("status").and_then(Value::as_i64).unwrap_or(0),
                    start_time: string_field(item, &["startTime", "start_time"])
                        .unwrap_or_default(),
                    end_time: string_field(item, &["endTime", "end_time"]).unwrap_or_default(),
                    profile_id: string_field(item, &["profileId", "profile_id"])
                        .unwrap_or_default(),
                    design_id: string_field(item, &["designId", "design_id"]).unwrap_or_default(),
                    design_title: string_field(item, &["designTitle", "design_title"])
                        .unwrap_or_default(),
                    mode: string_field(item, &["mode"]).unwrap_or_default(),
                })
                .collect()
        })
        .unwrap_or_default();
    TaskListResponse { total, hits }
}

/// Remove `status == "beta"` firmware entries from a `/v1/iot-service/api/user/device/version` payload.
pub fn filter_device_version_beta(v: &Value) -> Value {
    let filter_fw = |arr: &Value| -> Value {
        let Some(items) = arr.as_array() else {
            return json!([]);
        };
        Value::Array(
            items
                .iter()
                .filter(|e| e.get("status").and_then(Value::as_str) != Some("beta"))
                .cloned()
                .collect(),
        )
    };
    let Some(devs) = v.get("devices").and_then(Value::as_array) else {
        return v.clone();
    };
    let filtered_devs: Vec<Value> = devs
        .iter()
        .map(|dev| {
            let mut obj = dev.as_object().cloned().unwrap_or_default();
            if let Some(fw) = obj.get("firmware").cloned() {
                obj.insert("firmware".into(), filter_fw(&fw));
            }
            if let Some(ams_arr) = obj.get("ams").and_then(Value::as_array).cloned() {
                let filtered_ams: Vec<Value> = ams_arr
                    .into_iter()
                    .map(|ams| {
                        let mut aobj = ams.as_object().cloned().unwrap_or_default();
                        if let Some(fw) = aobj.get("firmware").cloned() {
                            aobj.insert("firmware".into(), filter_fw(&fw));
                        }
                        Value::Object(aobj)
                    })
                    .collect();
                obj.insert("ams".into(), Value::Array(filtered_ams));
            }
            Value::Object(obj)
        })
        .collect();
    let mut out = v.as_object().cloned().unwrap_or_default();
    out.insert("devices".into(), Value::Array(filtered_devs));
    Value::Object(out)
}

pub fn ttcode_post_body(dev_id: &str, firmware: Option<&str>, protocols: &[&str]) -> Value {
    let mut body = serde_json::Map::new();
    body.insert("dev_id".into(), json!(dev_id));
    if let Some(ver) = firmware.filter(|v| !v.is_empty()) {
        body.insert("dev_ver".into(), json!(ver));
    }
    if !protocols.is_empty() {
        body.insert("protocols".into(), json!(protocols));
    }
    Value::Object(body)
}

/// Studio `X-BBL-Client-Version` / `cli_ver` (installed Bambu Studio).
pub const SLICER_CLIENT_VERSION: &str = "02.08.02.61";
/// Plugin `User-Agent: bambu_network_agent/…` / `X-BBL-Agent-Version`.
pub const SLICER_AGENT_VERSION: &str = "02.08.02.54";

/// Studio `X-BBL-Device-ID` is `slicer_uuid` from BambuStudio.conf, not the printer serial.
pub fn slicer_device_id() -> String {
    static ID: OnceLock<String> = OnceLock::new();
    ID.get_or_init(|| {
        if let Ok(id) = std::env::var("BAMBU_SLICER_UUID") {
            let id = id.trim();
            if !id.is_empty() {
                return id.to_string();
            }
        }
        read_studio_slicer_uuid().unwrap_or_else(|| "bambu-studio-rs".into())
    })
    .clone()
}

/// Extract `slicer_uuid` from a parsed `BambuStudio.conf` JSON value (`/app/slicer_uuid`,
/// falling back to top-level `slicer_uuid`).
pub fn parse_studio_slicer_uuid(v: &Value) -> Option<String> {
    v.pointer("/app/slicer_uuid")
        .or_else(|| v.get("slicer_uuid"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// Extract `iot_environment` from a parsed `BambuStudio.conf` JSON value (`/app/iot_environment`,
/// falling back to top-level `iot_environment`).
pub fn parse_studio_iot_environment(v: &Value) -> Option<String> {
    let val = v
        .pointer("/app/iot_environment")
        .or_else(|| v.get("iot_environment"))?;
    match val {
        Value::String(s) if !s.trim().is_empty() => Some(s.trim().to_string()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

/// Read `iot_environment` from the local `BambuStudio.conf` if present.
#[allow(dead_code)]
pub fn studio_iot_environment() -> Option<String> {
    for path in studio_conf_candidate_paths() {
        let Ok(text) = std::fs::read_to_string(path) else {
            continue;
        };
        let Ok(v) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        if let Some(env) = parse_studio_iot_environment(&v) {
            return Some(env);
        }
    }
    None
}

fn studio_conf_candidate_paths() -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
        if !xdg.is_empty() {
            paths.push(PathBuf::from(xdg).join("BambuStudio/BambuStudio.conf"));
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        if !home.is_empty() {
            paths.push(PathBuf::from(home).join(".config/BambuStudio/BambuStudio.conf"));
        }
    }
    paths
}

fn read_studio_slicer_uuid() -> Option<String> {
    for path in studio_conf_candidate_paths() {
        let Ok(text) = std::fs::read_to_string(path) else {
            continue;
        };
        let Ok(v) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        if let Some(id) = parse_studio_slicer_uuid(&v) {
            return Some(id);
        }
    }
    None
}

pub fn is_cloud_forbidden(err: &CloudApiError) -> bool {
    let t = err.to_string().to_ascii_lowercase();
    t.contains("403") || t.contains("forbidden")
}

pub fn is_cloud_rate_limited(err: &CloudApiError) -> bool {
    cloud_error_is_rate_limited(&err.to_string())
}

pub fn cloud_error_is_rate_limited(text: &str) -> bool {
    let t = text.to_ascii_lowercase();
    t.contains("http 429") || t.contains("1015") || t.contains("rate limit")
}

pub(crate) fn redact_id(id: &str) -> String {
    let id = id.trim();
    if id.len() <= 4 {
        format!("len={}", id.len())
    } else {
        format!("{}…(len={})", &id[..4], id.len())
    }
}

fn json_field_names(text: &str) -> String {
    serde_json::from_str::<Value>(text)
        .ok()
        .and_then(|v| v.as_object().map(|m| m.keys().cloned().collect::<Vec<_>>()))
        .map(|keys| keys.join(","))
        .unwrap_or_default()
}

fn agora_token_kind(token: &str) -> &'static str {
    if token.starts_with("006") {
        "006"
    } else if token.starts_with("007") {
        "007"
    } else if token.is_empty() {
        "empty"
    } else {
        "other"
    }
}

/// Studio `X-BBL-OS-Version` from `wxGetOsVersion` (kernel release on Linux).
pub fn slicer_os_version() -> String {
    std::fs::read_to_string("/proc/sys/kernel/osrelease")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "6.1.0".into())
}

fn loaded_slicer_creds() -> Option<&'static SlicerCredentials> {
    static CREDS: OnceLock<SlicerCredentials> = OnceLock::new();
    let creds = CREDS.get_or_init(|| load_from_dir(default_config_dir()).unwrap_or_default());
    creds.has_cert_and_key().then_some(creds)
}

/// Studio `GUI_App::get_extra_header` plus plugin `User-Agent` / agent version.
/// Do not send `x-bbl-be: go` — that is not a Studio extra header and iot-service
/// `/ttcode` returns code 8 when the camera mint is routed to the Go backend.
/// Do not send empty `X-BBL-Executable-info: {}` — the plugin omits it or sends
/// a real blob; `{}` has been observed to 403 `/ttcode` (iot-service code 8).
pub fn slicer_http_headers(device_id: &str) -> Vec<(&'static str, String)> {
    let id = if device_id.is_empty() {
        "bambu-studio-rs"
    } else {
        device_id
    };
    vec![
        (
            "User-Agent",
            format!("bambu_network_agent/{SLICER_AGENT_VERSION}"),
        ),
        ("X-BBL-Client-Type", "slicer".into()),
        ("X-BBL-Client-Name", "BambuStudio".into()),
        ("X-BBL-Client-Version", SLICER_CLIENT_VERSION.into()),
        ("X-BBL-OS-Type", "linux".into()),
        ("X-BBL-OS-Version", slicer_os_version()),
        ("X-BBL-Language", "en-US".into()),
        ("X-BBL-Device-ID", id.into()),
        ("X-BBL-Agent-Version", SLICER_AGENT_VERSION.into()),
        ("X-BBL-Agent-OS-Type", "linux".into()),
    ]
}

/// 403 code 8 / Cloudflare 1015: do not mint again with a different body.
pub fn ttcode_should_retry_protocol(err: &CloudApiError) -> bool {
    !is_cloud_forbidden(err) && !is_cloud_rate_limited(err)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CameraUrlKey {
    pub dev_id: String,
    pub firmware: Option<String>,
    pub protocols: Vec<String>,
    pub channel: Option<String>,
}

/// Build Studio `dev|fw|"agora"` / `dev|fw|"tutk","agora"|channel`.
pub fn camera_url_key(
    dev_id: &str,
    firmware: &str,
    protocols: &[&str],
    channel: Option<&str>,
) -> String {
    let quoted = protocols
        .iter()
        .map(|p| format!("\"{p}\""))
        .collect::<Vec<_>>()
        .join(",");
    let mut key = format!("{dev_id}|{firmware}|{quoted}");
    if let Some(ch) = channel.filter(|c| !c.is_empty()) {
        key.push('|');
        key.push_str(ch);
    }
    key
}

/// Parse Studio `get_camera_url` / refresh `dev|fw|proto[|channel]`.
pub fn parse_camera_url_key(raw: &str) -> CameraUrlKey {
    let mut parts = raw.split('|');
    let dev_id = parts.next().unwrap_or("").trim().to_string();
    let firmware = parts
        .next()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let proto_raw = parts.next().unwrap_or("").trim();
    let mut protocols: Vec<String> = proto_raw
        .split(',')
        .map(|s| s.trim().trim_matches('"').to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if protocols.is_empty() {
        protocols.extend(["tutk".into(), "agora".into()]);
    }
    let channel = parts
        .next()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    CameraUrlKey {
        dev_id,
        firmware,
        protocols,
        channel,
    }
}

pub fn ttcode_get_path(dev_id: &str) -> String {
    format!(
        "{}?dev_id={}",
        ttcode_path(),
        crate::oauth::percent_encode_query(dev_id)
    )
}

/// GET `/ttcode` is not a Studio method (the public API is POST-only).
pub fn ttcode_should_retry_get(err: &CloudApiError) -> bool {
    let _ = err;
    false
}

pub fn cloud_http_error(status: u16, body: &str) -> String {
    if status == 429 || body.contains("1015") {
        return format!(
            "cloud HTTP {status} (Cloudflare rate limit 1015). Wait a minute before Play; extra /ttcode retries make this worse."
        );
    }
    let hint = json_error_hint(body);
    if !hint.is_empty() {
        return format!("cloud HTTP {status}: {hint}");
    }
    if status == 401 {
        return format!("cloud HTTP {status} (token expired or rejected)");
    }
    let snippet = body.trim();
    if snippet.is_empty() {
        format!("cloud HTTP {status}")
    } else {
        let clipped: String = snippet.chars().take(180).collect();
        format!("cloud HTTP {status}: {clipped}")
    }
}

/// Resolve ttcode JSON after POST. GET is not a valid fallback (405).
pub fn ttcode_after_post(post: Result<Value, CloudApiError>) -> Result<CameraCreds, CloudApiError> {
    parse_camera_creds(&post?)
        .ok_or_else(|| CloudApiError::Message("ttcode response missing uid/authkey".into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn md5_matches_rfc() {
        assert_eq!(md5_hex(b""), "d41d8cd98f00b204e9800998ecf8427e");
        assert_eq!(md5_hex(b"abc"), "900150983cd24fb0d6963f7d28e17f72");
    }

    #[test]
    fn bind_fixture_devices() {
        let v = serde_json::json!({
            "code": 0,
            "data": {
                "bind_list": [
                    {
                        "dev_id": "01P00AFAKE00001",
                        "name": "Workbench",
                        "dev_name": "P1S",
                        "online": true
                    }
                ]
            }
        });
        let devices = parse_bind_devices(&v);
        assert_eq!(devices.len(), 1);
        assert_eq!(devices[0].dev_id, "01P00AFAKE00001");
        assert!(devices[0].online);
        assert!(devices[0].access_code.is_empty());
        assert!(devices[0].label().contains("Workbench"));
    }

    #[test]
    fn bind_parses_dev_access_code() {
        let v = serde_json::json!({
            "devices": [{
                "dev_id": "01H2C0000000001",
                "name": "H2C",
                "dev_product_name": "H2C",
                "online": true,
                "dev_access_code": "abcd1234",
                "dev_ver": "01.02.00.00"
            }]
        });
        let devices = parse_bind_devices(&v);
        assert_eq!(devices[0].access_code, "abcd1234");
        assert_eq!(devices[0].dev_ver, "01.02.00.00");
        assert_eq!(
            camera_serial_from_bind("01P00AFAKE00001", &devices),
            "01H2C0000000001"
        );
        assert_eq!(
            camera_serial_from_bind("01H2C0000000001", &devices),
            "01H2C0000000001"
        );
    }

    #[test]
    fn bind_data_devices_shape() {
        let v = serde_json::json!({
            "data": {
                "devices": [
                    {
                        "dev_id": "01P00AFAKE00003",
                        "name": "Office",
                        "dev_name": "A1",
                        "online": "1"
                    }
                ]
            }
        });
        let devices = parse_bind_devices(&v);
        assert_eq!(devices.len(), 1);
        assert_eq!(devices[0].dev_id, "01P00AFAKE00003");
        assert!(devices[0].online);
    }

    #[test]
    fn upload_ticket_and_body() {
        let body = upload_ticket_body("cube.gcode.3mf", 12, "d41d8cd98f00b204e9800998ecf8427e");
        assert_eq!(body["filename"], "cube.gcode.3mf");
        assert_eq!(body["size"], 12);
        let v = serde_json::json!({
            "data": {
                "url": "https://oss.example/put",
                "public_url": "https://cdn.example/cube.gcode.3mf"
            }
        });
        let ticket = parse_upload_ticket(&v).unwrap();
        assert_eq!(ticket.put_url, "https://oss.example/put");
        assert!(ticket.public_url.starts_with("https://"));
    }

    #[test]
    fn upload_ticket_nested_url_and_headers() {
        let v = serde_json::json!({
            "data": {
                "url": {
                    "put": "https://oss.example/put",
                    "get": "https://cdn.example/cube.gcode.3mf"
                },
                "headers": {
                    "x-amz-acl": "private"
                }
            }
        });
        let ticket = parse_upload_ticket(&v).unwrap();
        assert_eq!(ticket.put_url, "https://oss.example/put");
        assert_eq!(ticket.public_url, "https://cdn.example/cube.gcode.3mf");
        assert!(ticket
            .extra_headers
            .iter()
            .any(|(k, v)| k == "x-amz-acl" && v == "private"));
    }

    #[test]
    fn parse_refresh_tokens() {
        let v = serde_json::json!({
            "data": {
                "accessToken": "tok_refresh",
                "refreshToken": "ref_refresh",
                "userId": "99"
            }
        });
        let (access, refresh) = parse_refresh(&v).unwrap();
        assert_eq!(access, "tok_refresh");
        assert_eq!(refresh, "ref_refresh");
    }

    #[test]
    fn login_needs_email_code() {
        let v = serde_json::json!({
            "data": { "loginType": "verifyCode" }
        });
        match parse_login(&v).unwrap() {
            LoginResult::NeedsCode { login_type } => assert_eq!(login_type, "verifyCode"),
            LoginResult::Tokens { .. } => panic!("expected code prompt"),
        }
    }

    #[test]
    fn login_tokens() {
        let v = serde_json::json!({
            "accessToken": "tok_test",
            "refreshToken": "ref_test",
            "userId": "4242"
        });
        match parse_login(&v).unwrap() {
            LoginResult::Tokens {
                access_token,
                user_id,
                ..
            } => {
                assert_eq!(access_token, "tok_test");
                assert_eq!(user_id, "4242");
            }
            LoginResult::NeedsCode { .. } => panic!("expected tokens"),
        }
    }

    #[test]
    fn ticket_login_fixture() {
        let v = serde_json::json!({
            "accessToken": "tok_ticket",
            "refreshToken": "ref_ticket",
            "accessMethod": "ticket",
            "loginType": ""
        });
        match parse_login(&v).unwrap() {
            LoginResult::Tokens { access_token, .. } => assert_eq!(access_token, "tok_ticket"),
            LoginResult::NeedsCode { .. } => panic!("expected tokens"),
        }
    }

    #[test]
    fn profile_uid_str() {
        let v = serde_json::json!({
            "uidStr": "4242",
            "name": "Ada",
            "account": "ada@example.com"
        });
        let p = parse_profile(&v);
        assert_eq!(p.user_id, "4242");
        assert_eq!(p.account, "ada@example.com");
    }

    #[test]
    fn jwt_uid_from_payload() {
        // {"uid":"99"}
        let payload = base64::Engine::encode(
            &base64::engine::general_purpose::URL_SAFE_NO_PAD,
            br#"{"uid":"99"}"#,
        );
        let token = format!("eyJhbGciOiJub25lIn0.{payload}.sig");
        assert_eq!(jwt_user_id(&token).as_deref(), Some("99"));
    }

    #[test]
    fn jwt_user_id_field_and_mqtt_prefix() {
        let payload = base64::Engine::encode(
            &base64::engine::general_purpose::URL_SAFE_NO_PAD,
            br#"{"user_id":"012345678"}"#,
        );
        let token = format!("eyJhbGciOiJub25lIn0.{payload}.sig");
        assert_eq!(jwt_user_id(&token).as_deref(), Some("012345678"));
        assert_eq!(http_user_id("u_4242"), "4242");
        assert_eq!(iot_user_id("4242"), "u_4242");
        assert_eq!(iot_user_id("u_4242"), "u_4242");
        let api = CloudApi::new("us", token, String::new());
        assert_eq!(api.auth_user_id(), "u_012345678");
        let api = CloudApi::new("us", "tok", String::new()).with_user_id("u_99");
        assert_eq!(api.auth_user_id(), "u_99");
    }

    #[test]
    fn ttcode_user_id_prefers_jwt_username() {
        let payload = base64::Engine::encode(
            &base64::engine::general_purpose::URL_SAFE_NO_PAD,
            br#"{"username":"u_4242","user_id":"4242"}"#,
        );
        let token = format!("eyJhbGciOiJub25lIn0.{payload}.sig");
        assert_eq!(jwt_iot_user_id(&token).as_deref(), Some("u_4242"));
        let api = CloudApi::new("us", token, String::new()).with_user_id("999");
        assert_eq!(api.auth_user_id(), "u_4242");
        assert_eq!(api.ttcode_user_id(), "u_4242");
    }

    #[test]
    fn ttcode_user_id_is_digits_for_studio_token() {
        let api = CloudApi::new("us", "tok", String::new()).with_user_id("u_4242");
        assert_eq!(api.auth_user_id(), "u_4242");
        assert_eq!(api.ttcode_user_id(), "4242");
    }

    #[test]
    fn json_error_hint_skips_empty_message() {
        let hint = json_error_hint(
            r#"{"code":8,"error":"The specified resource is forbidden.","message":""}"#,
        );
        assert!(hint.contains("forbidden"));
        assert!(hint.contains("error code 8"));
        let err = CloudApiError::Message(cloud_http_error(
            403,
            r#"{"code":8,"error":"The specified resource is forbidden.","message":""}"#,
        ));
        assert!(is_cloud_forbidden(&err));
    }

    #[test]
    fn region_hosts() {
        assert_eq!(api_host("us"), API_HOST_US);
        assert_eq!(api_host("CN"), API_HOST_CN);
    }

    #[test]
    fn ttcode_fixture_tutk_url() {
        let v = serde_json::json!({
            "message": "success",
            "ttcode": "01234567890ABCDEF012",
            "authkey": "01234567",
            "passwd": "012345",
            "region": "us",
            "type": "tutk"
        });
        let creds = parse_camera_creds(&v).unwrap();
        assert_eq!(creds.proto, CameraProto::Tutk);
        assert!(creds
            .bambu_url()
            .starts_with("bambu:///tutk?uid=01234567890ABCDEF012"));
    }

    #[test]
    fn ttcode_fixture_agora_url() {
        let v = serde_json::json!({
            "data": {
                "type": "agora",
                "channel_name": "devchan",
                "region": "us",
                "token": "tok",
                "authkey": "ak",
                "app_id": "app",
                "stream_key": "k",
                "stream_salt": "s",
                "user": "42"
            }
        });
        let creds = parse_camera_creds(&v).unwrap();
        assert_eq!(creds.proto, CameraProto::Agora);
        let url = creds.bambu_url();
        assert!(url.starts_with("bambu:///agora?channel=devchan"));
        assert!(url.contains("token=tok"));
        assert!(url.contains("streamKey=k"));
        assert!(url.contains("streamSalt=s"));
        assert!(url.contains("user=42"));
        let mut with_dev = creds.clone();
        with_dev.device = "01P00A000000001".into();
        assert!(with_dev.bambu_url().contains("&device=01P00A000000001"));
        assert!(creds
            .bambu_url_for_device("01P00A000000001")
            .contains("&device=01P00A000000001"));
    }

    #[test]
    fn camera_url_key_roundtrip_studio_quotes() {
        let key = camera_url_key("01H2C", "01.00", &["tutk", "agora"], Some("ch"));
        let parsed = parse_camera_url_key(&key);
        assert_eq!(parsed.dev_id, "01H2C");
        assert_eq!(parsed.firmware.as_deref(), Some("01.00"));
        assert_eq!(parsed.protocols, vec!["tutk", "agora"]);
        assert_eq!(parsed.channel.as_deref(), Some("ch"));
        let body = ttcode_post_body(
            &parsed.dev_id,
            parsed.firmware.as_deref(),
            &parsed
                .protocols
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
        );
        assert_eq!(body["dev_id"], "01H2C");
        assert_eq!(body["protocols"][1], "agora");
    }

    #[test]
    fn ttcode_post_body_is_studio_shaped() {
        let v = ttcode_post_body("01P00A000000001", Some("01.07.00.00"), &["tutk", "agora"]);
        assert_eq!(v["dev_id"], "01P00A000000001");
        assert_eq!(v["dev_ver"], "01.07.00.00");
        assert_eq!(
            v["protocols"]
                .as_array()
                .map(|a| a.iter().filter_map(Value::as_str).collect::<Vec<_>>()),
            Some(vec!["tutk", "agora"])
        );
    }

    #[test]
    fn ttcode_get_omits_content_type() {
        let path = ttcode_get_path("01P 1");
        assert!(path.starts_with("/v1/iot-service/api/user/ttcode?dev_id="));
        assert!(path.contains("01P"));
        let api = CloudApi::new("us", "tok", String::new()).with_user_id("4242");
        let get = api.json_headers(false);
        assert!(!get.iter().any(|(k, _)| *k == "Content-Type"));
        assert!(get.iter().any(|(k, _)| *k == "Authorization"));
        assert!(get.iter().any(|(k, v)| *k == "user-id" && v == "u_4242"));
        assert!(get
            .iter()
            .any(|(k, v)| *k == "X-BBL-Client-Type" && v == "slicer"));
        assert!(get
            .iter()
            .any(|(k, v)| *k == "X-BBL-Client-Name" && v == "BambuStudio"));
        assert!(get.iter().any(|(k, _)| *k == "X-BBL-OS-Version"));
        assert!(get
            .iter()
            .any(|(k, v)| *k == "X-BBL-Language" && v == "en-US"));
        assert!(!get
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("x-bbl-executable-info")));
        assert!(!get.iter().any(|(k, _)| k.eq_ignore_ascii_case("x-bbl-be")));
        assert!(!get
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("x-bbl-client-country")));
        assert!(get
            .iter()
            .any(|(k, v)| *k == "User-Agent" && v.starts_with("bambu_network_agent/")));
        let post = api.json_headers(true);
        assert!(post.iter().any(|(k, _)| *k == "Content-Type"));
    }

    #[test]
    fn ttcode_post_success_parses_tutk_url() {
        let get = serde_json::json!({
            "message": "success",
            "ttcode": "01234567890ABCDEF012",
            "authkey": "01234567",
            "passwd": "012345",
            "region": "us",
            "type": "tutk"
        });
        let creds = ttcode_after_post(Ok(get)).unwrap();
        assert_eq!(creds.proto, CameraProto::Tutk);
        assert!(creds
            .bambu_url()
            .starts_with("bambu:///tutk?uid=01234567890ABCDEF012"));
        let forbidden = CloudApiError::Message(cloud_http_error(
            403,
            r#"{"code":8,"error":"The specified resource is forbidden.","message":""}"#,
        ));
        assert!(!ttcode_should_retry_get(&forbidden));
        assert!(forbidden.to_string().contains("forbidden"));
        let method = CloudApiError::Message(cloud_http_error(405, ""));
        assert!(!ttcode_should_retry_get(&method));
        assert!(ttcode_after_post(Err(method)).is_err());
    }

    #[test]
    fn cloud_http_error_includes_405_body() {
        let msg = cloud_http_error(405, "Method Not Allowed");
        assert!(msg.contains("405"));
        assert!(msg.contains("Method Not Allowed"));
    }

    #[test]
    fn cloud_http_error_names_cloudflare_1015() {
        let msg = cloud_http_error(429, "error code: 1015");
        assert!(msg.contains("429"));
        assert!(msg.contains("rate limit"));
        assert!(msg.contains("1015"));
        assert!(cloud_error_is_rate_limited(&msg));
        let err = CloudApiError::Message(msg);
        assert!(is_cloud_rate_limited(&err));
        let forbidden = CloudApiError::Message(cloud_http_error(
            403,
            r#"{"code":8,"error":"The specified resource is forbidden."}"#,
        ));
        assert!(!is_cloud_rate_limited(&forbidden));
        assert!(!cloud_error_is_rate_limited(&forbidden.to_string()));
        assert!(!ttcode_should_retry_protocol(&forbidden));
        let other = CloudApiError::Message("ttcode response missing uid".into());
        assert!(ttcode_should_retry_protocol(&other));
    }

    #[test]
    fn redact_id_keeps_prefix_not_full_serial() {
        let shown = redact_id("31B800000000001");
        assert!(shown.starts_with("31B8"));
        assert!(shown.contains("len=15"));
        assert!(!shown.contains("00000000001"));
    }

    #[test]
    fn reads_slicer_uuid_and_iot_environment_from_app_section() {
        let nested = json!({
            "app": {
                "slicer_uuid": "11111111-2222-3333-4444-555555555555",
                "iot_environment": "3"
            }
        });
        assert_eq!(
            parse_studio_slicer_uuid(&nested).as_deref(),
            Some("11111111-2222-3333-4444-555555555555")
        );
        assert_eq!(parse_studio_iot_environment(&nested).as_deref(), Some("3"));

        let flat = json!({
            "slicer_uuid": "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee",
            "iot_environment": 1
        });
        assert_eq!(
            parse_studio_slicer_uuid(&flat).as_deref(),
            Some("aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee")
        );
        assert_eq!(parse_studio_iot_environment(&flat).as_deref(), Some("1"));
    }

    #[test]
    fn default_camera_protocols_always_includes_tutk_and_agora() {
        assert_eq!(default_camera_protocols(), &["tutk", "agora"]);
    }

    #[test]
    fn parses_user_print_dev_online_and_new_cloud_endpoints() {
        assert_eq!(
            user_print_path(),
            "/v1/iot-service/api/user/print?force=true"
        );
        assert_eq!(
            user_tasks_path(Some("31B1"), 0, 0, 20),
            "/v1/user-service/my/tasks?limit=20&offset=0&status=0&deviceId=31B1"
        );
        assert_eq!(
            user_tasks_path(None, 0, 10, 5),
            "/v1/user-service/my/tasks?limit=5&offset=10&status=0"
        );
        assert_eq!(
            user_task_detail_path("1114566547"),
            "/v1/user-service/my/task/1114566547"
        );
        assert_eq!(
            iot_subtask_path("1114566547"),
            "/v1/iot-service/api/user/task/1114566547"
        );
        assert_eq!(device_info_path(), "/v1/iot-service/api/user/device/info");
        assert_eq!(logout_path(), "/v1/user-service/my/logout");
        assert_eq!(
            device_version_path("31B1"),
            "/v1/iot-service/api/user/device/version?dev_id=31B1"
        );

        let print_resp = json!({
            "devices": [{
                "dev_id": "31B800000000001",
                "dev_name": "H2C",
                "dev_online": true,
                "dev_access_code": "12345678",
                "dev_product_name": "H2C"
            }]
        });
        let devs = parse_bind_devices(&print_resp);
        assert_eq!(devs.len(), 1);
        assert!(devs[0].online);
        assert_eq!(devs[0].name, "H2C");

        let tasks_resp = json!({
            "total": 1,
            "hits": [{
                "id": 9991,
                "title": "Benchy",
                "deviceId": "31B800000000001",
                "deviceName": "H2C",
                "cover": "https://cdn.example/cover.png",
                "status": 2,
                "startTime": "2026-04-21T10:00:00Z",
                "endTime": "2026-04-21T11:00:00Z",
                "mode": "cloud_file"
            }]
        });
        let parsed = parse_user_tasks(&tasks_resp);
        assert_eq!(parsed.total, 1);
        assert_eq!(parsed.hits.len(), 1);
        assert_eq!(parsed.hits[0].id, "9991");
        assert_eq!(parsed.hits[0].title, "Benchy");
        assert_eq!(parsed.hits[0].mode, "cloud_file");

        let ver_resp = json!({
            "devices": [{
                "dev_id": "31B1",
                "firmware": [
                    {"version": "01.02.00.00", "status": "release"},
                    {"version": "01.03.00.01", "status": "beta"}
                ],
                "ams": [{
                    "ams_id": 0,
                    "firmware": [
                        {"version": "00.01.02.00", "status": "release"},
                        {"version": "00.01.03.00", "status": "beta"}
                    ]
                }]
            }]
        });
        let filtered = filter_device_version_beta(&ver_resp);
        assert_eq!(
            filtered["devices"][0]["firmware"].as_array().unwrap().len(),
            1
        );
        assert_eq!(
            filtered["devices"][0]["firmware"][0]["version"],
            "01.02.00.00"
        );
        assert_eq!(
            filtered["devices"][0]["ams"][0]["firmware"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn rea_cloud_rest_paths_and_subtask_cover_parser() {
        assert_eq!(
            mw_user_preference_path(),
            "/v1/design-user-service/my/preference"
        );
        assert_eq!(
            mw_user_recommend_path(7, 20),
            "/v1/design-service/my/design/recommend?seed=7&limit=20"
        );
        assert_eq!(
            model_mall_rating_inst_path(42),
            "/v1/comment-service/rating/inst/42"
        );
        assert_eq!(
            model_mall_rating_put_path(99),
            "/v1/comment-service/rating/99"
        );
        assert_eq!(
            oss_config_path(1),
            "/v1/user-service/my/ossconfig?useType=1"
        );
        assert_eq!(s3_config_path(1), "/v1/user-service/my/s3config?useType=1");
        assert_eq!(
            user_project_detail_path("123", "456"),
            "/v1/iot-service/api/user/project/123?profile_id=456"
        );
        assert_eq!(device_region_path(), "/v1/user-service/device/region");
        assert_eq!(
            minors_decisions_path(&["s1", "s2"]),
            "/v1/user-service/minors/decisions?sceneCodes=s1&sceneCodes=s2"
        );
        assert_eq!(
            child_registration_key_path(),
            "/v1/user-service/my/familyhub/child-registration/key"
        );

        let subtask_json = json!({
            "content": {
                "title": "Dual Benchy",
                "info": { "plate_idx": 2 }
            },
            "context": {
                "plates": [
                    { "index": 1, "thumbnail": { "url": "https://cdn.example/plate1.png" } },
                    { "index": 2, "thumbnail": { "url": "https://cdn.example/plate2.png" } }
                ]
            }
        });
        let cover = parse_subtask_cover_info(&subtask_json, Some(1)).unwrap();
        assert_eq!(cover.plate_index, 2);
        assert_eq!(cover.thumbnail_url, "https://cdn.example/plate2.png");
    }
}
