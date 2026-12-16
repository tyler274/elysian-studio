//! Stock Bambu cloud print pipeline, print transport policy, and SD-card print dispatch.
//!
//! Mirrors ClusterM/open-bamboo-networking `src/cloud_print.cpp` & `src/print_job.cpp`:
//! - `[A]` `POST /v1/iot-service/api/user/project` -> `project_id`, `model_id`, `profile_id`, `upload_url`, `upload_ticket`
//! - `[B]` `PUT <presigned>` config `.3mf` (no `Content-Type`, S3 SigV2)
//! - `[C]` `PUT /v1/iot-service/api/user/notification`
//! - `[D]` `GET /v1/iot-service/api/user/notification?action=upload&ticket=...` (poll until `"success"`)
//! - `[E]` optional FTPS STOR (when `use_lan_channel`) + `[F]` `PATCH /v1/iot-service/api/user/project/<pid>` (`url=ftp://...`)
//! - `[G]` `GET /v1/iot-service/api/user/upload?models=<mid>_<prof>_<plate>.3mf`
//! - `[H]` `PUT <presigned>` main `.3mf` (skipped when `use_lan_channel && slim_cloud`)
//! - `[I]` `PATCH /v1/iot-service/api/user/project/<pid>` (`url=S3`, skipped when `slim_cloud`)
//! - `[J]` `POST /v1/user-service/my/task` (`mode: "cloud_file" | "lan_file"`, PoP + `X-BBL-Client-Name: BambuStudio` + `X-BBL-OS-Type`)

use std::thread;
use std::time::Duration;

use serde_json::{json, Value};

use crate::cloud_api::{md5_hex, CloudApi, CloudApiError};
use crate::ftps;
use crate::https;
use crate::lan_mqtt;
use crate::mqtt::{next_sequence_id, parse_printer_cert};
use crate::oauth::percent_encode_query;
use crate::tunnel6000::{
    brtc_emmc_url, fun_supports_brtc_emmc, TlsTunnel6000Client, Tunnel6000Error,
};
use crate::{LanBackend, ProtocolError};

pub fn user_project_path() -> &'static str {
    "/v1/iot-service/api/user/project"
}

pub fn user_project_patch_path(project_id: &str) -> String {
    format!(
        "/v1/iot-service/api/user/project/{}",
        percent_encode_query(project_id)
    )
}

pub fn user_notification_path() -> &'static str {
    "/v1/iot-service/api/user/notification"
}

pub fn user_notification_poll_path(ticket: &str) -> String {
    format!(
        "/v1/iot-service/api/user/notification?action=upload&ticket={}",
        percent_encode_query(ticket)
    )
}

pub fn user_upload_models_path(model_slot: &str) -> String {
    format!(
        "/v1/iot-service/api/user/upload?models={}",
        percent_encode_query(model_slot)
    )
}

pub fn my_task_create_path() -> &'static str {
    "/v1/user-service/my/task"
}

/// How print jobs choose between LAN upload+MQTT and the cloud print pipeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PrintTransportPolicy {
    /// Never upload to cloud; fail if LAN is unavailable.
    LanOnly,
    /// Prefer LAN (`:6000` eMMC or FTPS `:990` + LAN MQTT) and fall back to cloud on error.
    #[default]
    TryLanFirst,
    /// Always use the stock cloud print pipeline (`/user/project` + `/my/task`).
    CloudOnly,
}

impl PrintTransportPolicy {
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "lan_only" | "lan" => Self::LanOnly,
            "cloud_only" | "cloud" => Self::CloudOnly,
            _ => Self::TryLanFirst,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::LanOnly => "lan_only",
            Self::TryLanFirst => "try_lan_first",
            Self::CloudOnly => "cloud_only",
        }
    }
}

/// LAN file upload channel chosen for a print job.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LanUploadTransport {
    /// Native `:6000` `BambuTunnelLocal` chunked upload to `"emmc"` -> `brtc://emmc/<name>`.
    Brtc6000,
    /// Legacy implicit FTPS `:990` STOR -> `ftp://<name>`.
    Ftps990,
}

/// Select `:6000` eMMC vs FTPS `:990` respecting H2C `fun` bit 31.
pub fn choose_lan_upload_transport(
    try_emmc_print: bool,
    force_ftps: bool,
    fun_hex: Option<&str>,
) -> LanUploadTransport {
    if force_ftps || !try_emmc_print {
        return LanUploadTransport::Ftps990;
    }
    if let Some(hex) = fun_hex.filter(|s| !s.trim().is_empty()) {
        if !fun_supports_brtc_emmc(hex) {
            return LanUploadTransport::Ftps990;
        }
    }
    LanUploadTransport::Brtc6000
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloudPrintStage {
    Create,
    Upload,
    Record,
    Waiting,
    Sending,
    Finished,
    Error,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AmsSlotPair {
    pub ams_id: i32,
    pub slot_id: i32,
}

impl AmsSlotPair {
    /// External-spool sentinel (`{amsId:255, slotId:0}`, linear index `254`/`255`).
    pub const EXTERNAL: Self = Self {
        ams_id: 255,
        slot_id: 0,
    };

    /// Auto-match / unassigned sentinel (`{amsId:255, slotId:255}`, linear index `-1`).
    pub const AUTO: Self = Self {
        ams_id: 255,
        slot_id: 255,
    };

    pub fn from_linear_index(idx: i32) -> Self {
        match idx {
            // OBN issue #48 / cloud_print_test.cpp:75: negative flat indices (-1)
            // and 254/255 map to external-spool sentinel {amsId: 255, slotId: 0}
            // (never slotId: 255). Explicit `AmsSlotPair::AUTO` stays distinct.
            n if n < 0 || n == 254 || n == 255 => Self::EXTERNAL,
            n => Self {
                ams_id: n / 4,
                slot_id: n % 4,
            },
        }
    }
}

/// Parameters for stock cloud print, LAN print, and SD-card print.
#[derive(Debug, Clone)]
pub struct CloudPrintParams {
    pub dev_id: String,
    pub dev_ip: String,
    pub access_code: String,
    pub project_name: String,
    pub task_name: String,
    pub remote_filename: String,
    pub plate_index: u32,
    pub use_ams: bool,
    pub ams_mapping: Vec<i32>,
    pub ams_mapping2: Vec<AmsSlotPair>,
    pub ams_detail_mapping: Option<Value>,
    pub nozzle_mapping: Vec<i32>,
    pub nozzles_info: Option<Value>,
    pub bed_type: String,
    pub bed_leveling: bool,
    pub auto_bed_leveling: i32,
    pub flow_cali: bool,
    pub auto_flow_cali: i32,
    pub extrude_cali_manual_mode: Option<i32>,
    pub vibration_cali: bool,
    pub layer_inspect: bool,
    pub timelapse: bool,
    pub timelapse_use_internal: bool,
    pub ext_change_assist: bool,
    pub auto_offset_cali: i32,
    pub origin_model_id: String,
    pub origin_profile_id: i64,
    pub stl_design_id: i64,
    pub queue_plate_id: Option<i64>,
    pub svc_context: String,
    pub slicer_uid: String,
    /// When true, upload via LAN FTPS + register cloud record (`mode: "lan_file"`).
    pub use_lan_channel: bool,
    /// When true alongside `use_lan_channel`, skip uploading the full `.3mf` to S3.
    pub slim_cloud: bool,
    /// Prefer `:6000` eMMC upload (`brtc://emmc/<name>`) on LAN print when supported.
    pub try_emmc_print: bool,
    /// Force FTPS `:990` even when `try_emmc_print` is set.
    pub force_ftps: bool,
    /// Optional MQTT `print.fun` hex string for capability gating (bit 31 = BRTC eMMC).
    pub fun_hex: Option<String>,
}

impl Default for CloudPrintParams {
    fn default() -> Self {
        Self {
            dev_id: String::new(),
            dev_ip: String::new(),
            access_code: String::new(),
            project_name: String::new(),
            task_name: String::new(),
            remote_filename: String::new(),
            plate_index: 1,
            use_ams: false,
            ams_mapping: Vec::new(),
            ams_mapping2: Vec::new(),
            ams_detail_mapping: None,
            nozzle_mapping: Vec::new(),
            nozzles_info: None,
            bed_type: "auto".into(),
            bed_leveling: true,
            auto_bed_leveling: 0,
            flow_cali: false,
            auto_flow_cali: 0,
            extrude_cali_manual_mode: None,
            vibration_cali: false,
            layer_inspect: false,
            timelapse: false,
            timelapse_use_internal: false,
            ext_change_assist: false,
            auto_offset_cali: 0,
            origin_model_id: String::new(),
            origin_profile_id: 0,
            stl_design_id: 0,
            queue_plate_id: None,
            svc_context: String::new(),
            slicer_uid: String::new(),
            use_lan_channel: false,
            slim_cloud: false,
            try_emmc_print: true,
            force_ftps: false,
            fun_hex: None,
        }
    }
}

impl CloudPrintParams {
    pub fn effective_plate_index(&self) -> u32 {
        self.plate_index.max(1)
    }

    pub fn effective_title(&self) -> &str {
        if !self.project_name.is_empty() {
            &self.project_name
        } else if !self.task_name.is_empty() {
            &self.task_name
        } else {
            "untitled"
        }
    }

    pub fn effective_bed_type(&self) -> &str {
        if self.bed_type.is_empty() {
            "auto"
        } else {
            &self.bed_type
        }
    }

    pub fn effective_remote_name(&self) -> String {
        let base = if !self.remote_filename.is_empty() {
            self.remote_filename.as_str()
        } else {
            self.effective_title()
        };
        let stem = crate::pack::sanitize_remote_name(base);
        format!("{stem}.gcode.3mf")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectInfo {
    pub project_id: String,
    pub model_id: String,
    pub profile_id: String,
    pub upload_url: String,
    pub upload_ticket: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CloudPrintOutcome {
    pub project_id: String,
    pub model_id: String,
    pub profile_id: String,
    pub task_id: String,
    pub mode: String,
    pub registered_url: String,
    pub md5_upper: String,
}

/// Result of dispatching a print under [`PrintTransportPolicy`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrintDispatchOutcome {
    Lan {
        transport: LanUploadTransport,
        remote_name: String,
        url: String,
    },
    Cloud(CloudPrintOutcome),
}

// ---------------------------------------------------------------------------
// Pure JSON payload builders & parsers
// ---------------------------------------------------------------------------

pub fn create_project_body(name: &str) -> Value {
    let name = if name.trim().is_empty() {
        "untitled"
    } else {
        name.trim()
    };
    json!({ "name": name })
}

pub fn parse_project_info(v: &Value) -> Result<ProjectInfo, CloudApiError> {
    let data = v.get("data").unwrap_or(v);
    let field = |k: &str| -> String {
        match data.get(k) {
            Some(Value::String(s)) => s.trim().to_string(),
            Some(Value::Number(n)) => n.to_string(),
            _ => String::new(),
        }
    };
    let project_id = field("project_id");
    let model_id = field("model_id");
    let profile_id = field("profile_id");
    let upload_url = field("upload_url");
    let upload_ticket = field("upload_ticket");
    if project_id.is_empty() || upload_url.is_empty() {
        return Err(CloudApiError::Message(
            "create_project response missing project_id or upload_url".into(),
        ));
    }
    Ok(ProjectInfo {
        project_id,
        model_id,
        profile_id,
        upload_url,
        upload_ticket,
    })
}

pub fn notify_upload_body(ticket: &str, origin_file_name: &str) -> Value {
    json!({
        "upload": {
            "origin_file_name": origin_file_name,
            "ticket": ticket,
        }
    })
}

pub fn patch_project_body(profile_id: &str, md5_upper: &str, plate_idx: u32, url: &str) -> Value {
    json!({
        "profile_id": profile_id,
        "profile_print_3mf": [{
            "md5": md5_upper,
            "plate_idx": plate_idx.max(1),
            "url": url,
        }]
    })
}

pub fn parse_user_upload_url(v: &Value) -> Result<String, CloudApiError> {
    let data = v.get("data").unwrap_or(v);
    let url = data
        .get("urls")
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
        .and_then(|item| item.get("url"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| CloudApiError::Message("user/upload response missing urls[0].url".into()))?;
    Ok(url.to_string())
}

/// Build camelCase `amsMapping2` elements (`{"amsId": N, "slotId": M}`) for `/v1/user-service/my/task`.
///
/// Negative flat indices become the external-spool sentinel `{amsId: 255, slotId: 0}` (never `slotId: 255`).
pub fn ams_mapping2_for_cloud(flat: &[i32], explicit: &[AmsSlotPair]) -> Vec<Value> {
    if !explicit.is_empty() {
        return explicit
            .iter()
            .map(|p| json!({ "amsId": p.ams_id, "slotId": p.slot_id }))
            .collect();
    }
    flat.iter()
        .map(|&idx| {
            let p = AmsSlotPair::from_linear_index(idx);
            json!({ "amsId": p.ams_id, "slotId": p.slot_id })
        })
        .collect()
}

/// Build snake_case `ams_mapping2` elements (`{"ams_id": N, "slot_id": M}`) for LAN MQTT `project_file`.
pub fn ams_mapping2_for_mqtt(flat: &[i32], explicit: &[AmsSlotPair]) -> Vec<Value> {
    if !explicit.is_empty() {
        return explicit
            .iter()
            .map(|p| json!({ "ams_id": p.ams_id, "slot_id": p.slot_id }))
            .collect();
    }
    flat.iter()
        .map(|&idx| {
            let p = AmsSlotPair::from_linear_index(idx);
            json!({ "ams_id": p.ams_id, "slot_id": p.slot_id })
        })
        .collect()
}

/// Decimal string bitmask shared by cloud `/my/task` `cfg` and LAN MQTT `project_file` `cfg`.
///
/// - bit 0 (1): `task_ext_change_assist`
/// - bit 2 (4): `task_timelapse_use_internal`
pub fn cfg_bitmask(ext_change_assist: bool, timelapse_use_internal: bool) -> String {
    let mut bits = 0u32;
    if ext_change_assist {
        bits |= 1;
    }
    if timelapse_use_internal {
        bits |= 4;
    }
    bits.to_string()
}

/// Build the stock `POST /v1/user-service/my/task` request payload.
pub fn build_create_task_body(params: &CloudPrintParams, info: &ProjectInfo) -> Value {
    let mut map = serde_json::Map::new();
    map.insert(
        "amsDetailMapping".into(),
        params
            .ams_detail_mapping
            .clone()
            .unwrap_or_else(|| json!([])),
    );
    if !params.ams_mapping.is_empty() {
        map.insert("amsMapping".into(), json!(params.ams_mapping));
    }
    if !params.ams_mapping2.is_empty() || !params.ams_mapping.is_empty() {
        map.insert(
            "amsMapping2".into(),
            Value::Array(ams_mapping2_for_cloud(
                &params.ams_mapping,
                &params.ams_mapping2,
            )),
        );
    }
    map.insert("autoBedLeveling".into(), json!(params.auto_bed_leveling));
    map.insert("bedLeveling".into(), json!(params.bed_leveling));
    map.insert("bedType".into(), json!(params.effective_bed_type()));
    map.insert(
        "cfg".into(),
        json!(cfg_bitmask(
            params.ext_change_assist,
            params.timelapse_use_internal
        )),
    );
    map.insert("cover".into(), json!(""));
    if params.stl_design_id != 0 {
        map.insert("designId".into(), json!(params.stl_design_id));
    }
    map.insert("deviceId".into(), json!(params.dev_id));
    map.insert("extrudeCaliFlag".into(), json!(params.auto_flow_cali));
    if let Some(mode) = params.extrude_cali_manual_mode.filter(|&m| m >= 0) {
        map.insert("extrudeCaliManualMode".into(), json!(mode));
    }
    map.insert("filamentSettingIds".into(), json!([]));
    map.insert("flowCali".into(), json!(params.flow_cali));
    map.insert("layerInspect".into(), json!(params.layer_inspect));
    map.insert(
        "mode".into(),
        json!(if params.use_lan_channel {
            "lan_file"
        } else {
            "cloud_file"
        }),
    );
    map.insert("modelId".into(), json!(info.model_id));
    map.insert(
        "nozzleInfos".into(),
        params.nozzles_info.clone().unwrap_or_else(|| json!([])),
    );
    if !params.nozzle_mapping.is_empty() {
        map.insert("nozzleMapping".into(), json!(params.nozzle_mapping));
    }
    map.insert("nozzleOffsetCali".into(), json!(params.auto_offset_cali));
    map.insert("oriModelId".into(), json!(params.origin_model_id));
    map.insert("oriProfileId".into(), json!(params.origin_profile_id));
    if let Some(plate_id) = params.queue_plate_id.filter(|&id| id != 0) {
        map.insert("plateId".into(), json!(plate_id));
    }
    map.insert("plateIndex".into(), json!(params.effective_plate_index()));
    let profile_num: i64 = info.profile_id.parse().unwrap_or(0);
    map.insert("profileId".into(), json!(profile_num));
    map.insert("sequence_id".into(), json!("20001"));
    if !params.svc_context.is_empty() {
        map.insert("svcContext".into(), json!(params.svc_context));
    }
    map.insert("timelapse".into(), json!(params.timelapse));
    map.insert("title".into(), json!(params.effective_title()));
    map.insert("useAms".into(), json!(params.use_ams));
    map.insert("vibrationCali".into(), json!(params.vibration_cali));
    Value::Object(map)
}

pub fn parse_create_task_id(v: &Value) -> String {
    let data = v.get("data").unwrap_or(v);
    match data.get("id") {
        Some(Value::String(s)) if !s.is_empty() => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        _ => "0".into(),
    }
}

/// Build `file:///<abs_path>` URL for `start_sdcard_print`.
pub fn build_file_url(dst_file: &str) -> String {
    let trimmed = dst_file.trim();
    if trimmed.starts_with("file://") {
        return trimmed.to_string();
    }
    if trimmed.starts_with('/') {
        format!("file://{trimmed}")
    } else {
        format!("file:///{trimmed}")
    }
}

/// Build `ftp://<path>` URL (no leading slash after `ftp://`, matching stock).
pub fn build_ftp_url(remote_path: &str) -> String {
    format!("ftp://{}", remote_path.trim_start_matches('/'))
}

/// Build `brtc://emmc/<name>` URL for `:6000` eMMC cache print (OBN `print_url_test.cpp`).
pub fn build_brtc_emmc_url(remote_path: &str) -> String {
    format!("brtc://emmc/{}", remote_path.trim_start_matches('/'))
}

/// Normalize Studio's JSON-string `ams_mapping` / `ams_mapping2` fields into camelCase
/// `amsMapping2` for `POST /v1/user-service/my/task` (OBN `cloud_print_test.cpp:69-143`).
///
/// - Converts snake_case `{"ams_id":..,"slot_id":..}` to camelCase `{"amsId":..,"slotId":..}`.
/// - Passes camelCase through verbatim.
/// - Empty `ams_mapping2` (`""` or `"[]"`) falls back to flat `ams_mapping`.
pub fn ams_mapping2_from_json_strings(raw_flat: &str, raw_mapping2: &str) -> Vec<Value> {
    if let Ok(Value::Array(arr)) = serde_json::from_str::<Value>(raw_mapping2) {
        if !arr.is_empty() {
            let mut out = Vec::with_capacity(arr.len());
            for item in arr {
                let ams_id = item
                    .get("amsId")
                    .or_else(|| item.get("ams_id"))
                    .and_then(Value::as_i64)
                    .unwrap_or(255) as i32;
                let slot_id = item
                    .get("slotId")
                    .or_else(|| item.get("slot_id"))
                    .and_then(Value::as_i64)
                    .unwrap_or(0) as i32;
                out.push(json!({ "amsId": ams_id, "slotId": slot_id }));
            }
            return out;
        }
    }
    let flat: Vec<i32> = serde_json::from_str::<Value>(raw_flat)
        .ok()
        .and_then(|v| v.as_array().cloned())
        .map(|arr| {
            arr.into_iter()
                .filter_map(|v| v.as_i64().map(|n| n as i32))
                .collect()
        })
        .unwrap_or_default();
    ams_mapping2_for_cloud(&flat, &[])
}

/// Destination name for `start_send_gcode_to_sdcard` (OBN `remote_name_test.cpp`).
///
/// Uses `project_name` verbatim except replacing `/` and `\` with `_`.
pub fn dest_name_for_send_gcode(project_name: &str) -> String {
    project_name.replace(['/', '\\'], "_")
}

/// Remote filename for `start_local_print` / cloud FTPS leg (OBN `remote_name_test.cpp`).
///
/// Preference: `project_name` → `task_name` → basename of `filename` → `"print.gcode.3mf"`.
/// Appends `.gcode.3mf` if not already present.
pub fn pick_remote_name(project_name: &str, task_name: &str, filename: &str) -> String {
    let raw = if !project_name.is_empty() {
        project_name.to_string()
    } else if !task_name.is_empty() {
        task_name.to_string()
    } else if !filename.is_empty() {
        filename
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or("")
            .to_string()
    } else {
        return "print.gcode.3mf".to_string();
    };
    let clean = raw.replace(['/', '\\'], "_");
    if clean.is_empty() {
        "print.gcode.3mf".to_string()
    } else if clean.ends_with(".gcode.3mf") {
        clean
    } else {
        format!("{clean}.gcode.3mf")
    }
}

/// Combine optional `ftp_folder` with `remote_name` into a normalized `/[folder/]name` path
/// (OBN `remote_name_test.cpp`).
pub fn build_ftp_remote_path(ftp_folder: &str, remote_name: &str) -> String {
    let folder = ftp_folder.trim_matches('/');
    let name = remote_name.trim_start_matches('/');
    if folder.is_empty() {
        format!("/{name}")
    } else {
        format!("/{folder}/{name}")
    }
}

/// Format upload progress matching stock hybrid MITM (`"0.0K/1.1M"`, OBN `cloud_print_test.cpp`).
pub fn format_upload_info(done: u64, total: u64) -> String {
    fn fmt_size(bytes: u64) -> String {
        const MIB: f64 = 1024.0 * 1024.0;
        const KIB: f64 = 1024.0;
        if bytes >= 100 * 1024 {
            format!("{:.1}M", bytes as f64 / MIB)
        } else {
            format!("{:.1}K", bytes as f64 / KIB)
        }
    }
    format!("{}/{}", fmt_size(done), fmt_size(total))
}

/// Uppercase hex MD5 of a file on disk (empty string if unreadable, matching OBN `cloud_print_test.cpp`).
pub fn md5_file_hex_upper(path: &std::path::Path) -> String {
    match std::fs::read(path) {
        Ok(bytes) => md5_hex(&bytes).to_ascii_uppercase(),
        Err(_) => String::new(),
    }
}

/// Extended OBN print-routing mode (preserves [`PrintTransportPolicy`] exhaustiveness).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloudPrintRouteMode {
    CloudOnly,
    TryLanFirst,
    LanOnly,
    CloudForMakerWorldOnly,
}

impl From<PrintTransportPolicy> for CloudPrintRouteMode {
    fn from(p: PrintTransportPolicy) -> Self {
        match p {
            PrintTransportPolicy::CloudOnly => Self::CloudOnly,
            PrintTransportPolicy::TryLanFirst => Self::TryLanFirst,
            PrintTransportPolicy::LanOnly => Self::LanOnly,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrintRouteEntry {
    StartPrint,
    WithRecord,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrintRoute {
    Local,
    LanRecord,
    Cloud,
}

/// Studio passes empty `comments` when no LAN attempt has failed yet; non-empty strings
/// (`no_ip`, `low_version`, `no_sdcard`, `no_password`, `upload_failed`, `failed(-1)`) disallow
/// the LAN step on `start_print` (OBN `print_route_test.cpp`).
pub fn lan_step_allowed(comments: &str) -> bool {
    comments.is_empty()
}

/// Plan ordered print routes for `start_print` / `start_local_print_with_record`
/// matching OBN `obn::print_route::routes` (`print_route_test.cpp`).
pub fn plan_print_routes(
    mode: CloudPrintRouteMode,
    entry: PrintRouteEntry,
    lan_allowed: bool,
) -> Vec<PrintRoute> {
    match entry {
        PrintRouteEntry::WithRecord => match mode {
            CloudPrintRouteMode::CloudOnly => vec![PrintRoute::LanRecord],
            CloudPrintRouteMode::TryLanFirst
            | CloudPrintRouteMode::LanOnly
            | CloudPrintRouteMode::CloudForMakerWorldOnly => vec![PrintRoute::Local],
        },
        PrintRouteEntry::StartPrint => {
            if lan_allowed {
                match mode {
                    CloudPrintRouteMode::CloudOnly => {
                        vec![PrintRoute::LanRecord, PrintRoute::Cloud]
                    }
                    CloudPrintRouteMode::TryLanFirst => vec![PrintRoute::Local, PrintRoute::Cloud],
                    CloudPrintRouteMode::LanOnly | CloudPrintRouteMode::CloudForMakerWorldOnly => {
                        vec![PrintRoute::Local]
                    }
                }
            } else {
                match mode {
                    CloudPrintRouteMode::CloudOnly | CloudPrintRouteMode::TryLanFirst => {
                        vec![PrintRoute::Cloud]
                    }
                    CloudPrintRouteMode::LanOnly | CloudPrintRouteMode::CloudForMakerWorldOnly => {
                        Vec::new()
                    }
                }
            }
        }
    }
}

/// Stock ABI error codes that stop LAN→cloud fallback immediately (OBN `print_route_test.cpp`).
pub const ERR_CANCELED: i32 = -4020;
pub const ERR_SIGNED_ERROR: i32 = -4030;
pub const ERR_PRINT_WR_FILE_NOT_EXIST: i32 = -1001;
pub const ERR_PRINT_SP_FILE_NOT_EXIST: i32 = -2001;
pub const ERR_PRINT_WR_FILE_OVER_SIZE: i32 = -1002;
pub const ERR_PRINT_SP_FILE_OVER_SIZE: i32 = -2002;
pub const ERR_PRINT_LP_FILE_OVER_SIZE: i32 = -3002;

pub fn stops_fallback(err_code: i32) -> bool {
    matches!(
        err_code,
        ERR_CANCELED
            | ERR_SIGNED_ERROR
            | ERR_PRINT_WR_FILE_NOT_EXIST
            | ERR_PRINT_SP_FILE_NOT_EXIST
            | ERR_PRINT_WR_FILE_OVER_SIZE
            | ERR_PRINT_SP_FILE_OVER_SIZE
            | ERR_PRINT_LP_FILE_OVER_SIZE
    )
}

/// True when a stage callback update represents a failure (`PrintingStageERROR` or out-of-range
/// upload progress, OBN `print_route_test.cpp`).
pub fn is_error_stage_update(stage: CloudPrintStage, progress: i32) -> bool {
    matches!(stage, CloudPrintStage::Error)
        || (matches!(stage, CloudPrintStage::Upload) && !(0..=100).contains(&progress))
}

pub type StageCallback<'a> = &'a mut dyn FnMut(CloudPrintStage, u8, &str);

/// Build a full stock-parity MQTT `project_file` JSON payload for LAN / BRTC / SD-card prints.
pub fn build_project_file_payload(
    sequence_id: u64,
    params: &CloudPrintParams,
    file_name: &str,
    url: &str,
    md5: &str,
) -> String {
    let plate = params.effective_plate_index();
    let mut print = serde_json::Map::new();
    print.insert("sequence_id".into(), json!(sequence_id.to_string()));
    print.insert("command".into(), json!("project_file"));
    print.insert(
        "param".into(),
        json!(format!("Metadata/plate_{plate}.gcode")),
    );
    print.insert("project_id".into(), json!("0"));
    print.insert("profile_id".into(), json!("0"));
    print.insert("task_id".into(), json!("0"));
    print.insert("subtask_id".into(), json!("0"));
    print.insert("subtask_name".into(), json!(params.effective_title()));
    if !params.slicer_uid.is_empty() {
        print.insert("slicer_uid".into(), json!(params.slicer_uid));
    }
    print.insert("file".into(), json!(file_name.trim_start_matches('/')));
    if !url.is_empty() {
        print.insert("url".into(), json!(url));
    }
    print.insert("md5".into(), json!(md5));
    print.insert("bed_type".into(), json!(params.effective_bed_type()));
    print.insert("bed_leveling".into(), json!(params.bed_leveling));
    print.insert("flow_cali".into(), json!(params.flow_cali));
    print.insert("vibration_cali".into(), json!(params.vibration_cali));
    print.insert("layer_inspect".into(), json!(params.layer_inspect));
    print.insert("timelapse".into(), json!(params.timelapse));
    print.insert("use_ams".into(), json!(params.use_ams));
    print.insert("ams_mapping".into(), json!(params.ams_mapping));
    print.insert(
        "ams_mapping2".into(),
        Value::Array(ams_mapping2_for_mqtt(
            &params.ams_mapping,
            &params.ams_mapping2,
        )),
    );
    if !params.nozzle_mapping.is_empty() {
        print.insert("nozzle_mapping".into(), json!(params.nozzle_mapping));
    }
    print.insert("auto_bed_leveling".into(), json!(params.auto_bed_leveling));
    print.insert("nozzle_offset_cali".into(), json!(params.auto_offset_cali));
    if let Some(mode) = params.extrude_cali_manual_mode.filter(|&m| m >= 0) {
        print.insert("extrude_cali_manual_mode".into(), json!(mode));
    }
    print.insert(
        "cfg".into(),
        json!(cfg_bitmask(
            params.ext_change_assist,
            params.timelapse_use_internal
        )),
    );
    print.insert("extrude_cali_flag".into(), json!(params.auto_flow_cali));
    json!({ "print": Value::Object(print) }).to_string()
}

/// Build the MQTT `project_file` payload for `start_sdcard_print` (`url: "file:///..."`).
pub fn build_sdcard_print_payload(
    sequence_id: u64,
    params: &CloudPrintParams,
    dst_file: &str,
) -> String {
    let url = build_file_url(dst_file);
    let file_name = params.effective_remote_name();
    build_project_file_payload(sequence_id, params, &file_name, &url, "from_sd_card")
}

// ---------------------------------------------------------------------------
// Live cloud print pipeline & SD-card / LAN-policy dispatch
// ---------------------------------------------------------------------------

/// PUT bytes to a Bambu presigned S3 SigV2 URL without `Content-Type` or `Authorization`.
///
/// Bambu's presigner signs S3 V2 PUTs with an empty `Content-Type`; sending any `Content-Type`
/// header breaks the signature and yields HTTP 403 `SignatureDoesNotMatch`.
pub fn s3_put_presigned(url: &str, bytes: &[u8]) -> Result<(), CloudApiError> {
    let resp = https::request_url("PUT", url, &[], Some(bytes))?;
    if resp.status < 200 || resp.status >= 300 {
        return Err(CloudApiError::Message(format!(
            "S3 presigned PUT failed: HTTP {}",
            resp.status
        )));
    }
    Ok(())
}

/// Execute the full stock cloud print pipeline (`/user/project` -> S3 config + main `.3mf` ->
/// `PATCH /user/project/<id>` -> `POST /v1/user-service/my/task`).
pub fn execute_cloud_print(
    api: &CloudApi,
    params: &CloudPrintParams,
    main_3mf: &[u8],
    config_3mf: Option<&[u8]>,
    mut on_stage: Option<StageCallback<'_>>,
    cancelled: Option<&dyn Fn() -> bool>,
) -> Result<CloudPrintOutcome, CloudApiError> {
    if main_3mf.is_empty() {
        return Err(CloudApiError::Message("main .3mf archive is empty".into()));
    }
    if api.access_token.is_empty() {
        return Err(CloudApiError::Message(
            "cloud print requires a signed-in Bearer token".into(),
        ));
    }
    let check_cancel = || -> Result<(), CloudApiError> {
        if let Some(c) = cancelled {
            if c() {
                return Err(CloudApiError::Message("cloud print cancelled".into()));
            }
        }
        Ok(())
    };
    let mut emit = |stage: CloudPrintStage, pct: u8, info: &str| {
        if let Some(cb) = on_stage.as_deref_mut() {
            cb(stage, pct, info);
        }
    };

    if !params.use_lan_channel {
        emit(CloudPrintStage::Create, 0, "");
    }
    check_cancel()?;

    let remote_name = params.effective_remote_name();
    let md5_upper = md5_hex(main_3mf).to_ascii_uppercase();
    let mut registered_url = String::new();

    // [E] Hybrid LAN channel: upload main .3mf over FTPS first before cloud bookkeeping.
    if params.use_lan_channel {
        if params.dev_ip.is_empty() || params.access_code.is_empty() {
            return Err(CloudApiError::Message(
                "lan_file cloud print requires dev_ip and access_code".into(),
            ));
        }
        emit(CloudPrintStage::Upload, 0, &remote_name);
        ftps::stor(&params.dev_ip, &params.access_code, &remote_name, main_3mf)
            .map_err(|err| CloudApiError::Message(format!("LAN FTPS upload: {err}")))?;
        registered_url = build_ftp_url(&remote_name);
        emit(CloudPrintStage::Upload, 100, &remote_name);
    }

    let cloud_stage = if params.use_lan_channel {
        CloudPrintStage::Record
    } else {
        CloudPrintStage::Upload
    };
    emit(cloud_stage, 0, "creating cloud project");
    check_cancel()?;

    // [A] POST /v1/iot-service/api/user/project
    let proj_v = api.send_json(
        "POST",
        user_project_path(),
        Some(&create_project_body(params.effective_title())),
    )?;
    let info = parse_project_info(&proj_v)?;
    check_cancel()?;

    // [B] S3 PUT config .3mf (required for Print History thumbnails)
    let cfg_bytes = config_3mf.filter(|b| !b.is_empty()).unwrap_or(main_3mf);
    emit(cloud_stage, 15, "uploading config 3mf");
    s3_put_presigned(&info.upload_url, cfg_bytes)?;
    check_cancel()?;

    // [C] PUT /v1/iot-service/api/user/notification
    if !info.upload_ticket.is_empty() {
        let notify_body = notify_upload_body(&info.upload_ticket, &remote_name);
        api.send_json("PUT", user_notification_path(), Some(&notify_body))?;

        // [D] Poll /v1/iot-service/api/user/notification?action=upload&ticket=...
        let poll_path = user_notification_poll_path(&info.upload_ticket);
        let mut settled = false;
        for _ in 0..20 {
            check_cancel()?;
            if let Ok(resp) = api.send_json("GET", &poll_path, None) {
                let msg = resp.get("message").and_then(Value::as_str).unwrap_or("");
                if msg == "success" {
                    settled = true;
                    break;
                }
                if msg != "running" && !msg.is_empty() {
                    return Err(CloudApiError::Message(format!(
                        "upload notification poll failed: {msg}"
                    )));
                }
            }
            thread::sleep(Duration::from_millis(500));
        }
        if !settled {
            return Err(CloudApiError::Message(
                "timed out polling upload notification".into(),
            ));
        }
    }

    // [F] Hybrid LAN: register ftp:// URL first
    let plate = params.effective_plate_index();
    let patch_path = user_project_patch_path(&info.project_id);
    if params.use_lan_channel {
        let body = patch_project_body(&info.profile_id, &md5_upper, plate, &registered_url);
        api.send_json("PATCH", &patch_path, Some(&body))?;
    }

    // [G]-[I] Upload full main .3mf to S3 and PATCH project (skipped when slim_cloud + lan)
    let slim = params.use_lan_channel && params.slim_cloud;
    if !slim {
        check_cancel()?;
        emit(cloud_stage, 40, "requesting main 3mf upload URL");
        let model_slot = format!("{}_{}_{}.3mf", info.model_id, info.profile_id, plate);
        let up_v = api.send_json("GET", &user_upload_models_path(&model_slot), None)?;
        let main_s3_url = parse_user_upload_url(&up_v)?;

        emit(cloud_stage, 55, "uploading main 3mf to S3");
        s3_put_presigned(&main_s3_url, main_3mf)?;
        check_cancel()?;

        emit(cloud_stage, 85, "registering project file");
        let body = patch_project_body(&info.profile_id, &md5_upper, plate, &main_s3_url);
        api.send_json("PATCH", &patch_path, Some(&body))?;
        registered_url = main_s3_url;
    }

    // [J] POST /v1/user-service/my/task (PoP + X-BBL-Client-Name: BambuStudio + X-BBL-OS-Type)
    emit(CloudPrintStage::Sending, 95, "creating cloud task");
    check_cancel()?;
    let task_body = build_create_task_body(params, &info);
    let task_v = api.send_json("POST", my_task_create_path(), Some(&task_body))?;
    let task_id = parse_create_task_id(&task_v);

    emit(CloudPrintStage::Finished, 100, "queued");
    let mode = if params.use_lan_channel {
        "lan_file"
    } else {
        "cloud_file"
    };
    Ok(CloudPrintOutcome {
        project_id: info.project_id,
        model_id: info.model_id,
        profile_id: info.profile_id,
        task_id,
        mode: mode.into(),
        registered_url,
        md5_upper,
    })
}

/// Start a print for a file already stored on the printer (`file:///...`) via LAN MQTT.
///
/// Safe dry-run tip: passing a non-existent `dst_file` verifies signed + `url_enc`-encrypted
/// `project_file` delivery without starting a print.
pub async fn start_sdcard_print(
    lan: &LanBackend,
    params: &CloudPrintParams,
    dst_file: &str,
) -> Result<Option<String>, ProtocolError> {
    if dst_file.trim().is_empty() {
        return Err(ProtocolError::CloudApi(CloudApiError::Message(
            "start_sdcard_print requires non-empty dst_file".into(),
        )));
    }
    let (state, _) = lan_mqtt::fetch_status(
        &lan.host,
        &lan.access_code,
        &lan.serial,
        Duration::from_secs(8),
    )
    .await?;
    let secured = !state.developer_mode;
    ensure_app_cert_if_secured(lan, secured).await?;
    let device_cert = load_or_peek_device_cert(lan);
    let payload = build_sdcard_print_payload(next_sequence_id(), params, dst_file);
    let report = lan_mqtt::publish_signed(lan_mqtt::PublishRequest {
        host: &lan.host,
        access_code: &lan.access_code,
        serial: &lan.serial,
        payload: &payload,
        creds: &lan.credentials,
        device_cert_pem: device_cert.as_deref(),
        secured,
        wait_report: Duration::from_secs(8),
    })
    .await?;
    Ok(report)
}

/// Start a print using the requested [`PrintTransportPolicy`]:
/// - `LanOnly`: `:6000` eMMC (`brtc://emmc/`) or FTPS `:990` + signed LAN MQTT `project_file`.
/// - `TryLanFirst`: tries LAN first, falls back to [`execute_cloud_print`] on failure.
/// - `CloudOnly`: uses [`execute_cloud_print`] directly.
pub async fn start_print_with_policy(
    policy: PrintTransportPolicy,
    lan: Option<&LanBackend>,
    api: Option<&CloudApi>,
    params: &CloudPrintParams,
    main_3mf: &[u8],
    config_3mf: Option<&[u8]>,
) -> Result<PrintDispatchOutcome, ProtocolError> {
    if policy != PrintTransportPolicy::CloudOnly {
        if let Some(lan_backend) = lan {
            match run_lan_print(lan_backend, params, main_3mf).await {
                Ok(outcome) => return Ok(outcome),
                Err(err) => {
                    if policy == PrintTransportPolicy::LanOnly || api.is_none() {
                        return Err(err);
                    }
                    tracing::warn!(
                        error = %err,
                        "LAN print failed under TryLanFirst; falling back to cloud print"
                    );
                }
            }
        } else if policy == PrintTransportPolicy::LanOnly {
            return Err(ProtocolError::CloudApi(CloudApiError::Message(
                "LanOnly print requested without LanBackend".into(),
            )));
        }
    }

    let cloud_api = api.ok_or_else(|| {
        ProtocolError::CloudApi(CloudApiError::Message(
            "cloud print fallback requires CloudApi".into(),
        ))
    })?;
    let mut cloud_params = params.clone();
    cloud_params.use_lan_channel = false;
    let outcome = execute_cloud_print(cloud_api, &cloud_params, main_3mf, config_3mf, None, None)?;
    Ok(PrintDispatchOutcome::Cloud(outcome))
}

async fn run_lan_print(
    lan: &LanBackend,
    params: &CloudPrintParams,
    main_3mf: &[u8],
) -> Result<PrintDispatchOutcome, ProtocolError> {
    let (state, _) = lan_mqtt::fetch_status(
        &lan.host,
        &lan.access_code,
        &lan.serial,
        Duration::from_secs(8),
    )
    .await?;
    let secured = !state.developer_mode;
    ensure_app_cert_if_secured(lan, secured).await?;
    let device_cert = load_or_peek_device_cert(lan);
    let remote_name = params.effective_remote_name();

    let transport = choose_lan_upload_transport(
        params.try_emmc_print,
        params.force_ftps,
        params.fun_hex.as_deref(),
    );

    let (used_transport, url) = match transport {
        LanUploadTransport::Brtc6000 => {
            match upload_via_tunnel6000(
                &lan.host,
                &lan.access_code,
                &lan.serial,
                &remote_name,
                main_3mf,
            ) {
                Ok(brtc_url) => (LanUploadTransport::Brtc6000, brtc_url),
                Err(err) => {
                    tracing::warn!(
                        error = %err,
                        ":6000 eMMC upload failed; falling back to FTPS :990"
                    );
                    ftps::stor(&lan.host, &lan.access_code, &remote_name, main_3mf)?;
                    (LanUploadTransport::Ftps990, build_ftp_url(&remote_name))
                }
            }
        }
        LanUploadTransport::Ftps990 => {
            ftps::stor(&lan.host, &lan.access_code, &remote_name, main_3mf)?;
            (LanUploadTransport::Ftps990, build_ftp_url(&remote_name))
        }
    };

    let payload = build_project_file_payload(
        next_sequence_id(),
        params,
        &remote_name,
        &url,
        "from_sd_card",
    );
    let report = lan_mqtt::publish_signed(lan_mqtt::PublishRequest {
        host: &lan.host,
        access_code: &lan.access_code,
        serial: &lan.serial,
        payload: &payload,
        creds: &lan.credentials,
        device_cert_pem: device_cert.as_deref(),
        secured,
        wait_report: Duration::from_secs(8),
    })
    .await?;
    if let Some(body) = report {
        if crate::mqtt::mqtt_report_rejected(&body) {
            return Err(ProtocolError::CloudApi(CloudApiError::Message(format!(
                "printer rejected project_file: {body}"
            ))));
        }
    }
    Ok(PrintDispatchOutcome::Lan {
        transport: used_transport,
        remote_name,
        url,
    })
}

fn upload_via_tunnel6000(
    host: &str,
    access_code: &str,
    serial: &str,
    remote_name: &str,
    data: &[u8],
) -> Result<String, Tunnel6000Error> {
    let serial_opt = (!serial.is_empty()).then_some(serial);
    let mut client = TlsTunnel6000Client::connect(host, access_code, serial_opt)?;
    let _ = client.set_timeout(Duration::from_secs(120));
    let out = client.file_upload(data, "emmc", remote_name, None, None)?;
    Ok(if out.brtc_url.is_empty() {
        brtc_emmc_url(remote_name)
    } else {
        out.brtc_url
    })
}

async fn ensure_app_cert_if_secured(lan: &LanBackend, secured: bool) -> Result<(), ProtocolError> {
    if !secured || !lan.credentials.can_install_app_cert() {
        return Ok(());
    }
    let payload = crate::mqtt::app_cert_install(
        next_sequence_id(),
        lan.credentials.cert_pem.as_deref().unwrap_or(""),
        lan.credentials.crl_pem.as_deref().unwrap_or(""),
    );
    let report = lan_mqtt::publish_signed(lan_mqtt::PublishRequest {
        host: &lan.host,
        access_code: &lan.access_code,
        serial: &lan.serial,
        payload: &payload,
        creds: &lan.credentials,
        device_cert_pem: None,
        secured: false,
        wait_report: Duration::from_secs(8),
    })
    .await?;
    if let Some(body) = report {
        if let Some(pem) = parse_printer_cert(&body) {
            if !lan.serial.is_empty() {
                let _ = crate::credentials::save_device_cert(
                    crate::credentials::default_config_dir(),
                    &lan.serial,
                    &pem,
                );
            }
        }
    }
    Ok(())
}

fn load_or_peek_device_cert(lan: &LanBackend) -> Option<String> {
    if !lan.serial.is_empty() {
        if let Ok(Some(pem)) = crate::credentials::load_device_cert(
            crate::credentials::default_config_dir(),
            &lan.serial,
        ) {
            return Some(pem);
        }
    }
    let leaf = crate::tls::peek_peer_leaf(&lan.host, crate::mqtt::LAN_MQTT_PORT).ok()?;
    let serial = if lan.serial.is_empty() {
        leaf.cn.as_str()
    } else {
        lan.serial.as_str()
    };
    let _ = crate::credentials::save_device_cert(
        crate::credentials::default_config_dir(),
        serial,
        &leaf.pem,
    );
    Some(leaf.pem)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn project_info_and_patch_payloads_match_stock() {
        let proj_json = json!({
            "project_id": "123456",
            "model_id": "US1234567890",
            "profile_id": "987654",
            "upload_url": "https://s3.us-west-2.amazonaws.com/bucket/cfg.3mf?AWSAccessKeyId=AK&Expires=1&Signature=SIG",
            "upload_ticket": "tick-42"
        });
        let info = parse_project_info(&proj_json).unwrap();
        assert_eq!(info.project_id, "123456");
        assert_eq!(info.model_id, "US1234567890");
        assert_eq!(info.profile_id, "987654");
        assert_eq!(info.upload_ticket, "tick-42");

        let notify = notify_upload_body(&info.upload_ticket, "benchy.gcode.3mf");
        assert_eq!(notify["upload"]["ticket"], "tick-42");
        assert_eq!(notify["upload"]["origin_file_name"], "benchy.gcode.3mf");

        let patch = patch_project_body(&info.profile_id, "ABCDEF012345", 2, "https://s3/main.3mf");
        assert_eq!(patch["profile_id"], "987654");
        assert_eq!(patch["profile_print_3mf"][0]["md5"], "ABCDEF012345");
        assert_eq!(patch["profile_print_3mf"][0]["plate_idx"], 2);
        assert_eq!(patch["profile_print_3mf"][0]["url"], "https://s3/main.3mf");
    }

    #[test]
    fn create_task_body_matches_stock_cloud_and_lan_modes() {
        let p = CloudPrintParams {
            dev_id: "31B800000000001".into(),
            project_name: "Benchy".into(),
            plate_index: 1,
            use_ams: true,
            ams_mapping: vec![0, 254, -1, 5],
            nozzle_mapping: vec![0, 1],
            bed_type: "textured_plate".into(),
            ext_change_assist: true,
            timelapse_use_internal: true,
            extrude_cali_manual_mode: Some(1),
            queue_plate_id: Some(9_988_776_655),
            svc_context: "ctx-abc".into(),
            ..CloudPrintParams::default()
        };

        let info = ProjectInfo {
            project_id: "111".into(),
            model_id: "M222".into(),
            profile_id: "333".into(),
            upload_url: "https://s3/cfg".into(),
            upload_ticket: "t".into(),
        };

        let body = build_create_task_body(&p, &info);
        assert_eq!(body["mode"], "cloud_file");
        assert_eq!(body["deviceId"], "31B800000000001");
        assert_eq!(body["modelId"], "M222");
        assert_eq!(body["profileId"], 333);
        assert_eq!(body["plateId"], 9_988_776_655i64);
        assert_eq!(body["cfg"], "5");
        assert_eq!(body["sequence_id"], "20001");
        assert_eq!(body["svcContext"], "ctx-abc");
        assert_eq!(body["extrudeCaliManualMode"], 1);
        assert_eq!(body["nozzleMapping"], json!([0, 1]));
        assert_eq!(
            body["amsMapping2"],
            json!([
                {"amsId": 0, "slotId": 0},
                {"amsId": 255, "slotId": 0},
                {"amsId": 255, "slotId": 0},
                {"amsId": 1, "slotId": 1},
            ])
        );

        // LAN mode omits amsMapping/amsMapping2 when empty
        let lan_p = CloudPrintParams {
            dev_id: "31B800000000001".into(),
            use_lan_channel: true,
            ..CloudPrintParams::default()
        };
        let lan_body = build_create_task_body(&lan_p, &info);
        assert_eq!(lan_body["mode"], "lan_file");
        assert!(lan_body.get("amsMapping").is_none());
        assert!(lan_body.get("amsMapping2").is_none());
        assert!(lan_body.get("plateId").is_none());
        assert!(lan_body.get("extrudeCaliManualMode").is_none());
    }

    #[test]
    fn sdcard_print_and_transport_selection() {
        assert_eq!(
            build_file_url("/media/usb0/cache/a.gcode.3mf"),
            "file:///media/usb0/cache/a.gcode.3mf"
        );
        assert_eq!(
            build_file_url("nonexistent_dryrun.gcode.3mf"),
            "file:///nonexistent_dryrun.gcode.3mf"
        );

        let p = CloudPrintParams {
            project_name: "dryrun".into(),
            plate_index: 2,
            use_ams: true,
            ams_mapping: vec![0, 254, -1],
            ..CloudPrintParams::default()
        };
        let payload = build_sdcard_print_payload(20005, &p, "/nonexistent_dryrun.gcode.3mf");
        let v: Value = serde_json::from_str(&payload).unwrap();
        assert_eq!(v["print"]["command"], "project_file");
        assert_eq!(v["print"]["url"], "file:///nonexistent_dryrun.gcode.3mf");
        assert_eq!(v["print"]["param"], "Metadata/plate_2.gcode");
        assert_eq!(v["print"]["md5"], "from_sd_card");
        assert_eq!(
            v["print"]["ams_mapping2"],
            json!([
                {"ams_id": 0, "slot_id": 0},
                {"ams_id": 255, "slot_id": 0},
                {"ams_id": 255, "slot_id": 0}
            ])
        );

        // H2C fun bit 31 gates BRTC :6000 vs FTPS :990
        assert_eq!(
            choose_lan_upload_transport(true, false, Some("80000000")),
            LanUploadTransport::Brtc6000
        );
        assert_eq!(
            choose_lan_upload_transport(true, false, Some("00000001")),
            LanUploadTransport::Ftps990
        );
        assert_eq!(
            choose_lan_upload_transport(true, true, Some("80000000")),
            LanUploadTransport::Ftps990
        );

        assert_eq!(
            PrintTransportPolicy::parse("lan_only"),
            PrintTransportPolicy::LanOnly
        );
        assert_eq!(
            PrintTransportPolicy::parse("cloud_only"),
            PrintTransportPolicy::CloudOnly
        );
        assert_eq!(
            PrintTransportPolicy::parse("try_lan_first"),
            PrintTransportPolicy::TryLanFirst
        );
    }
}
