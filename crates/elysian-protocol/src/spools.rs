//! Local `filament_inventory/spools.json` plus cloud Filament Manager v2 JSON helpers.
//!
//! Persistence is real (C++ `load`/`save` are stubs). Cloud HTTP lives on
//! [`crate::CloudApi`]; this module owns paths, serialization, parsing, and tray matching.
//! Matches ClusterM/open-bamboo-networking `src/cloud_filament.cpp` & `research/08.15-filament.md`.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::oauth::percent_encode_query;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FilamentSpool {
    #[serde(default)]
    pub spool_id: String,
    #[serde(default, alias = "setting_id")]
    pub filament_id: String,
    /// Cloud catalogue `RFID` identity — normally the printer's 32-hex `tray_uuid`, not NFC chip `tag_uid`.
    #[serde(default)]
    pub tag_uid: String,
    /// Optional explicit printer `tray_uuid` (32-hex logical spool UUID across both NFC faces).
    #[serde(default)]
    pub tray_uuid: String,
    #[serde(default)]
    pub tray_id_name: String,
    #[serde(default)]
    pub brand: String,
    #[serde(default)]
    pub material_type: String,
    #[serde(default)]
    pub series: String,
    #[serde(default)]
    pub color_name: String,
    #[serde(default)]
    pub color_code: String,
    #[serde(default)]
    pub colors: Vec<String>,
    /// 0 gradient / 1 multi / 2 single (C++ `color_type`).
    #[serde(default = "default_color_type")]
    pub color_type: i32,
    #[serde(default = "default_diameter")]
    pub diameter: f64,
    #[serde(default)]
    pub initial_weight: f64,
    #[serde(default)]
    pub spool_weight: f64,
    #[serde(default)]
    pub net_weight: f64,
    #[serde(default)]
    pub remain_percent: i32,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub entry_method: String,
    #[serde(default)]
    pub bound_dev_id: String,
    #[serde(default)]
    pub bound_ams_id: String,
    #[serde(default)]
    pub in_printer: bool,
    #[serde(default)]
    pub dev_id: String,
    #[serde(default)]
    pub ams_id: i32,
    #[serde(default = "unset_slot")]
    pub slot_id: i32,
    #[serde(default)]
    pub note: String,
    #[serde(default)]
    pub favorite: bool,
    #[serde(default)]
    pub cloud_synced: bool,
}

fn default_color_type() -> i32 {
    2
}

fn default_diameter() -> f64 {
    1.75
}

fn unset_slot() -> i32 {
    -1
}

impl Default for FilamentSpool {
    fn default() -> Self {
        Self {
            spool_id: String::new(),
            filament_id: String::new(),
            tag_uid: String::new(),
            tray_uuid: String::new(),
            tray_id_name: String::new(),
            brand: String::new(),
            material_type: String::from("PLA"),
            series: String::new(),
            color_name: String::new(),
            color_code: String::from("#FFFFFFFF"),
            colors: Vec::new(),
            color_type: 2,
            diameter: 1.75,
            initial_weight: 1000.0,
            spool_weight: 0.0,
            net_weight: 1000.0,
            remain_percent: 100,
            status: String::from("active"),
            entry_method: String::from("manual"),
            bound_dev_id: String::new(),
            bound_ams_id: String::new(),
            in_printer: false,
            dev_id: String::new(),
            ams_id: -1,
            slot_id: -1,
            note: String::new(),
            favorite: false,
            cloud_synced: false,
        }
    }
}

/// Studio `FilamentColor::ColorType` enum (`EncodedFilament.hpp:75-80`).
///
/// Note that Studio's UI enum uses the opposite order from the Bambu Cloud
/// swagger / AMS enum (`0=gradient, 1=multi, 2=single`):
/// - `Single = 0` (`SINGLE_CLR`)
/// - `Multi = 1` (`MULTI_CLR`)
/// - `Gradient = 2` (`GRADIENT_CLR`)
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(i32)]
pub enum FilamentColorType {
    #[default]
    Single = 0,
    Multi = 1,
    Gradient = 2,
}

/// Bambu Cloud swagger / AMS `DevFilaColorType` (`0=gradient, 1=multi, 2=single`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(i32)]
pub enum AmsColorType {
    Gradient = 0,
    Multi = 1,
    #[default]
    Single = 2,
}

/// Convert swagger / `FilamentSpool::color_type` (`0=gradient, 1=multi, 2=single`)
/// to Studio `FilamentColorType` (`Single=0, Multi=1, Gradient=2`). Unknown values
/// defensively map to [`FilamentColorType::Single`].
pub const fn swagger_to_filament_color_type(spool_color_type: i32) -> FilamentColorType {
    match spool_color_type {
        0 => FilamentColorType::Gradient,
        1 => FilamentColorType::Multi,
        _ => FilamentColorType::Single,
    }
}

/// Convert Studio `FilamentColorType` (`Single=0, Multi=1, Gradient=2`) to swagger
/// / `FilamentSpool::color_type` (`0=gradient, 1=multi, 2=single`).
pub const fn filament_color_type_to_swagger(fc: FilamentColorType) -> i32 {
    match fc {
        FilamentColorType::Gradient => 0,
        FilamentColorType::Multi => 1,
        FilamentColorType::Single => 2,
    }
}

/// Convert AMS `DevFilaColorType` (`0=gradient, 1=multi, 2=single`) to swagger
/// `color_type`.
pub const fn ams_to_swagger_color_type(ams: AmsColorType) -> i32 {
    ams as i32
}

impl FilamentSpool {
    /// Enforce the STUDIO-17977 / STUDIO-18355 color invariant:
    /// when `colors` is non-empty, `color_code` must equal `colors[0]`.
    pub fn normalize_color_invariant(&mut self) {
        if let Some(first) = self.colors.first() {
            if self.color_code != *first {
                self.color_code = first.clone();
            }
        }
    }

    /// Deserialize a single spool JSON object (legacy- and forward-compatible)
    /// while enforcing [`Self::normalize_color_invariant`].
    pub fn from_json_value(value: &Value) -> Result<Self, serde_json::Error> {
        let mut spool: Self = serde_json::from_value(value.clone())?;
        spool.normalize_color_invariant();
        Ok(spool)
    }

    /// Serialize to a local persistence JSON object (always includes `colors`
    /// array and `color_type`).
    pub fn to_json_value(&self) -> Value {
        serde_json::to_value(self).unwrap_or_else(|_| json!({}))
    }

    pub fn label(&self) -> String {
        let name = if self.series.is_empty() {
            self.material_type.as_str()
        } else {
            self.series.as_str()
        };
        let brand = if self.brand.is_empty() {
            "—"
        } else {
            self.brand.as_str()
        };
        format!(
            "{brand} {name} {} · {}%",
            self.color_code, self.remain_percent
        )
    }

    /// Cloud-facing RFID identity (`tray_uuid` preferred over `tag_uid`).
    pub fn cloud_rfid(&self) -> &str {
        if is_valid_tag_uid(&self.tray_uuid) {
            self.tray_uuid.trim()
        } else {
            self.tag_uid.trim()
        }
    }
}

/// In-memory spool store matching Studio's `wgtFilaManagerStore` (STUDIO-18340).
///
/// Sync weight/binding updates refresh sync-cared scalars while keeping
/// user-facing display identity (`color_code`, `colors`, `color_type`) frozen.
#[derive(Debug, Clone, Default)]
pub struct FilamentSpoolStore {
    spools: Vec<FilamentSpool>,
    next_id: u64,
}

impl FilamentSpoolStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Add a spool, minting a new `spool_id` if empty, and returning its ID.
    pub fn add_spool(&mut self, mut spool: FilamentSpool) -> String {
        spool.normalize_color_invariant();
        if spool.spool_id.is_empty() {
            self.next_id += 1;
            spool.spool_id = format!("S{}", self.next_id);
        }
        let id = spool.spool_id.clone();
        self.spools.push(spool);
        id
    }

    pub fn get_spool(&self, spool_id: &str) -> Option<&FilamentSpool> {
        self.spools.iter().find(|s| s.spool_id == spool_id)
    }

    /// Look up by RFID `tag_uid` (or `tray_uuid`), rejecting empty and all-zero
    /// placeholders (`"0000000000000000"`).
    pub fn find_by_tag_uid(&self, uid: &str) -> Option<&FilamentSpool> {
        let t = uid.trim();
        if !is_valid_tag_uid(t) {
            return None;
        }
        self.spools.iter().find(|s| {
            (is_valid_tag_uid(&s.tag_uid) && s.tag_uid.eq_ignore_ascii_case(t))
                || (is_valid_tag_uid(&s.tray_uuid) && s.tray_uuid.eq_ignore_ascii_case(t))
        })
    }

    /// Apply an AMS/cloud sync update to an existing spool if and only if at
    /// least one sync-cared field changed (STUDIO-18340).
    ///
    /// User-facing display identity (`color_code`, `colors`, `color_type`) stays
    /// strictly local/frozen and never triggers a write on its own.
    pub fn update_spool_if_changed(&mut self, incoming: &FilamentSpool) -> bool {
        let Some(cur) = self
            .spools
            .iter_mut()
            .find(|s| s.spool_id == incoming.spool_id)
        else {
            return false;
        };
        let weight_changed = (cur.net_weight - incoming.net_weight).abs() > 1e-6
            || (cur.initial_weight - incoming.initial_weight).abs() > 1e-6
            || (cur.spool_weight - incoming.spool_weight).abs() > 1e-6
            || cur.remain_percent != incoming.remain_percent;
        let binding_changed = cur.in_printer != incoming.in_printer
            || cur.dev_id != incoming.dev_id
            || cur.ams_id != incoming.ams_id
            || cur.slot_id != incoming.slot_id
            || cur.bound_dev_id != incoming.bound_dev_id
            || cur.bound_ams_id != incoming.bound_ams_id
            || cur.status != incoming.status
            || cur.tray_id_name != incoming.tray_id_name
            || cur.tray_uuid != incoming.tray_uuid;
        if !weight_changed && !binding_changed {
            return false;
        }
        cur.net_weight = incoming.net_weight;
        cur.initial_weight = incoming.initial_weight;
        cur.spool_weight = incoming.spool_weight;
        cur.remain_percent = incoming.remain_percent;
        cur.in_printer = incoming.in_printer;
        cur.dev_id = incoming.dev_id.clone();
        cur.ams_id = incoming.ams_id;
        cur.slot_id = incoming.slot_id;
        cur.bound_dev_id = incoming.bound_dev_id.clone();
        cur.bound_ams_id = incoming.bound_ams_id.clone();
        cur.status = incoming.status.clone();
        cur.tray_id_name = incoming.tray_id_name.clone();
        cur.tray_uuid = incoming.tray_uuid.clone();
        true
    }
}

pub fn inventory_dir(config_dir: impl AsRef<Path>) -> PathBuf {
    config_dir.as_ref().join("filament_inventory")
}

pub fn spools_path(config_dir: impl AsRef<Path>) -> PathBuf {
    inventory_dir(config_dir).join("spools.json")
}

pub fn load_spools(config_dir: impl AsRef<Path>) -> Result<Vec<FilamentSpool>, std::io::Error> {
    let path = spools_path(config_dir);
    if !path.is_file() {
        return Ok(Vec::new());
    }
    let text = std::fs::read_to_string(path)?;
    parse_spools_file(&text)
        .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))
}

pub fn save_spools(
    config_dir: impl AsRef<Path>,
    spools: &[FilamentSpool],
) -> Result<(), std::io::Error> {
    let dir = inventory_dir(&config_dir);
    std::fs::create_dir_all(&dir)?;
    let path = dir.join("spools.json");
    let json = serde_json::to_vec_pretty(spools)
        .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
    std::fs::write(path, json)
}

pub fn parse_spools_file(text: &str) -> Result<Vec<FilamentSpool>, serde_json::Error> {
    let value: Value = serde_json::from_str(text)?;
    let mut list = if let Ok(list) = serde_json::from_value::<Vec<FilamentSpool>>(value.clone()) {
        list
    } else if let Some(arr) = value.get("spools").cloned() {
        serde_json::from_value::<Vec<FilamentSpool>>(arr)?
    } else {
        Vec::new()
    };
    for spool in &mut list {
        spool.normalize_color_invariant();
    }
    Ok(list)
}

// ---------------------------------------------------------------------------
// Filament Manager v2 REST paths (under /v1/design-user-service)
// ---------------------------------------------------------------------------

pub fn filament_v2_path() -> &'static str {
    "/v1/design-user-service/my/filament/v2"
}

pub fn filament_v2_batch_path() -> &'static str {
    "/v1/design-user-service/my/filament/v2/batch"
}

pub fn filament_v2_ams_sync_path() -> &'static str {
    "/v1/design-user-service/my/filament/v2/ams/sync"
}

pub fn filament_config_path() -> &'static str {
    "/v1/design-user-service/filament/config"
}

pub fn filament_v2_slot_mappings_sync_path() -> &'static str {
    "/v1/design-user-service/my/filament/v2/slot-mappings/sync"
}

pub fn filament_v2_soft_match_pending_path() -> &'static str {
    "/v1/design-user-service/my/filament/v2/soft-match/pending"
}

/// Query filters for `GET /v1/design-user-service/my/filament/v2`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FilamentQueryParams {
    pub category: String,
    pub status: String,
    pub spool_id: String,
    pub rfid: String,
    pub offset: i32,
    pub limit: i32,
}

impl Default for FilamentQueryParams {
    fn default() -> Self {
        Self {
            category: String::new(),
            status: String::new(),
            spool_id: String::new(),
            rfid: String::new(),
            offset: 0,
            limit: 20,
        }
    }
}

pub fn filament_v2_list_path(params: &FilamentQueryParams) -> String {
    let mut out = format!(
        "{}?offset={}&limit={}",
        filament_v2_path(),
        params.offset,
        params.limit
    );
    if !params.category.is_empty() {
        out.push_str("&category=");
        out.push_str(&percent_encode_query(&params.category));
    }
    if !params.status.is_empty() {
        out.push_str("&status=");
        out.push_str(&percent_encode_query(&params.status));
    }
    if !params.spool_id.is_empty() {
        out.push_str("&ids=");
        out.push_str(&percent_encode_query(&params.spool_id));
    }
    if !params.rfid.is_empty() {
        out.push_str("&RFIDs=");
        out.push_str(&percent_encode_query(&params.rfid));
    }
    out
}

pub fn filament_v2_soft_match_pending_query_path(dev_id: &str, ams_sn: &str) -> String {
    let base = filament_v2_soft_match_pending_path();
    let mut query = Vec::new();
    if !dev_id.is_empty() {
        query.push(format!("devId={}", percent_encode_query(dev_id)));
    }
    if !ams_sn.is_empty() {
        query.push(format!("amsSn={}", percent_encode_query(ams_sn)));
    }
    if query.is_empty() {
        base.to_string()
    } else {
        format!("{base}?{}", query.join("&"))
    }
}

// ---------------------------------------------------------------------------
// Cloud Filament v2 JSON parsing & serialization
// ---------------------------------------------------------------------------

/// Cloud list payload: stock `{"hits":[...]}` (plus `data.hits`, `filamentV2`, `filaments`, `list`, array).
pub fn parse_cloud_filaments(v: &Value) -> Vec<FilamentSpool> {
    if let Some(obj) = v.get("filamentV2").filter(|val| val.is_object()) {
        return spool_from_cloud_json(obj).into_iter().collect();
    }
    let arrays = [
        v.get("hits"),
        v.pointer("/data/hits"),
        v.get("filaments"),
        v.pointer("/data/filaments"),
        v.get("list"),
        v.pointer("/data/list"),
        v.as_array().map(|_| v),
    ];
    for arr in arrays.into_iter().flatten() {
        if let Some(items) = arr.as_array() {
            return items.iter().filter_map(spool_from_cloud_json).collect();
        }
    }
    Vec::new()
}

#[allow(clippy::field_reassign_with_default)]
pub fn spool_from_cloud_json(v: &Value) -> Option<FilamentSpool> {
    let v = v.get("filamentV2").unwrap_or(v);
    let mut s = FilamentSpool::default();
    s.spool_id = textish(v, &["id", "spool_id"]);
    s.filament_id = textish(v, &["filamentId", "setting_id"]);
    s.tag_uid = textish(v, &["RFID", "rfid", "tag_uid", "tray_uuid", "trayUuid"]);
    s.tray_uuid = textish(v, &["tray_uuid", "trayUuid", "RFID", "rfid"]);
    s.tray_id_name = textish(v, &["trayIdName", "tray_id_name"]);
    s.brand = textish(v, &["filamentVendor", "brand"]);
    s.material_type = textish(v, &["filamentType", "material_type"]);
    s.series = textish(v, &["filamentName", "series"]);
    s.color_code = textish(v, &["color", "color_code"]);
    s.color_name = textish(v, &["color_name"]);
    s.note = textish(v, &["note"]);
    if let Some(Value::Array(colors)) = v.get("colors") {
        s.colors = colors
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect();
    }
    s.color_type = intish(v, &["colorType", "color_type"]).unwrap_or(2);
    s.diameter = numish(v, &["diameter"]).unwrap_or(1.75);
    s.initial_weight = numish(v, &["totalNetWeight", "initial_weight"]).unwrap_or(0.0);
    s.net_weight = numish(v, &["netWeight", "net_weight"]).unwrap_or(0.0);
    s.spool_weight = numish(v, &["spool_weight"]).unwrap_or(0.0);
    if s.initial_weight > 0.0 && s.net_weight >= 0.0 {
        let pct = (s.net_weight / s.initial_weight * 100.0).clamp(0.0, 100.0);
        s.remain_percent = (pct + 0.5) as i32;
    }
    if let Some(status_num) = intish(v, &["status"]) {
        s.status = match status_num {
            1 => "info_needed".into(),
            _ => "active".into(),
        };
    } else {
        let status_str = textish(v, &["status"]);
        if !status_str.is_empty() {
            s.status = status_str;
        }
    }
    s.in_printer = boolish(v, &["inPrinter", "in_printer"]);
    s.dev_id = textish(v, &["devId", "dev_id"]);
    s.ams_id = intish(v, &["amsId", "ams_id"]).unwrap_or(-1);
    s.slot_id = intish(v, &["slotId", "slot_id"]).unwrap_or(-1);
    s.cloud_synced = true;
    // STUDIO-18355 (PULL): keep color_code aligned with colors[0] when colors is non-empty.
    s.normalize_color_invariant();
    if s.spool_id.is_empty() && s.filament_id.is_empty() && s.brand.is_empty() {
        return None;
    }
    Some(s)
}

/// Apply STUDIO-18355 (PUT) color-field invariants to a cloud body object:
/// - If `color` is non-empty and `colors` is absent/empty, promote to `[color]`.
/// - If `colors` is a 1-element array disagreeing with `color`, realign to `[color]`.
/// - Multi-element `colors` arrays (gradient / multicolor) are left untouched.
fn enforce_cloud_put_colors_invariant(body: &mut Value) {
    let primary = body
        .get("color")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let Some(primary) = primary else {
        return;
    };
    let needs_align = match body.get("colors").and_then(Value::as_array) {
        None => true,
        Some(arr) if arr.is_empty() => true,
        Some(arr) if arr.len() == 1 => arr[0].as_str().is_some_and(|first| first != primary),
        Some(_) => false,
    };
    if needs_align {
        body["colors"] = json!([primary]);
    }
}

/// Build the colour-normalized cloud update patch body for `PUT /v1/design-user-service/my/filament/v2`
/// matching Studio `wgtFilaManagerCloudSync::spool_to_cloud_update_patch` (STUDIO-18355).
///
/// Patches without `color_code` do not synthesize `color` or `colors`.
pub fn spool_update_patch_to_cloud_json(patch: &Value) -> Value {
    let mut j = json!({});
    let Some(obj) = patch.as_object() else {
        return j;
    };
    if let Some(c) = obj.get("color_code").and_then(Value::as_str) {
        j["color"] = json!(c);
    }
    if let Some(colors) = obj.get("colors").filter(|v| v.is_array()) {
        j["colors"] = colors.clone();
    }
    if let Some(ct) = obj.get("color_type").and_then(Value::as_i64) {
        j["colorType"] = json!(ct);
    }
    if let Some(note) = obj.get("note").and_then(Value::as_str) {
        j["note"] = json!(note);
    }
    if let Some(mat) = obj.get("material_type").and_then(Value::as_str) {
        j["filamentType"] = json!(mat);
    }
    enforce_cloud_put_colors_invariant(&mut j);
    j
}

/// Serialize a spool for Filament Manager v2 create/update.
///
/// Emits `id` as JSON `i64` (per `design-user.api` schema) when `spool_id` parses as an integer,
/// prefers `tray_uuid` over `tag_uid` for `RFID`, and enforces STUDIO-18355 `colors[]` PUT invariants.
pub fn spool_to_cloud_json(s: &FilamentSpool) -> Value {
    let rfid = s.cloud_rfid();
    let create_type = if is_valid_tag_uid(rfid) {
        "ams"
    } else {
        "manual"
    };
    let mut body = json!({
        "createType": create_type,
        "filamentVendor": s.brand,
        "filamentType": s.material_type,
        "filamentName": s.series,
        "filamentId": s.filament_id,
        "isSupport": false,
        "color": s.color_code,
        "colorType": s.color_type,
        "trayIdName": s.tray_id_name,
        "netWeight": s.net_weight.round() as i64,
        "totalNetWeight": s.initial_weight.round() as i64,
        "inPrinter": s.in_printer,
    });
    if let Ok(id_num) = s.spool_id.trim().parse::<i64>() {
        body["id"] = json!(id_num);
    }
    if !rfid.is_empty() {
        body["RFID"] = json!(rfid);
    }
    if !s.colors.is_empty() {
        body["colors"] = json!(s.colors);
    }
    enforce_cloud_put_colors_invariant(&mut body);
    if !s.note.is_empty() {
        body["note"] = json!(s.note);
    }
    if !s.dev_id.is_empty() {
        body["devId"] = json!(s.dev_id);
    }
    if s.ams_id >= 0 {
        body["amsId"] = json!(s.ams_id);
    }
    if s.slot_id >= 0 {
        body["slotId"] = json!(s.slot_id);
    }
    body
}

pub fn batch_delete_body(ids: &[String]) -> Value {
    json!({ "ids": ids })
}

pub fn batch_delete_params_body(ids: &[String], rfids: &[String]) -> Value {
    let mut map = serde_json::Map::new();
    if !ids.is_empty() {
        map.insert("ids".into(), json!(ids));
    }
    if !rfids.is_empty() {
        map.insert("RFIDs".into(), json!(rfids));
    }
    Value::Object(map)
}

// ---------------------------------------------------------------------------
// AMS tray -> catalogue spool matching (`tray_uuid` + `tag_uid`)
// ---------------------------------------------------------------------------

/// True when an RFID / `tray_uuid` string is non-empty and not all ASCII `'0'`.
pub fn is_valid_tag_uid(uid: &str) -> bool {
    let t = uid.trim();
    !t.is_empty() && !t.bytes().all(|b| b == b'0')
}

/// Match a live AMS tray against the spool catalogue (mirrors Studio `wgtFilaManagerSync::match_tray`).
///
/// 1. Prefer `tray_uuid` (32-hex logical spool UUID across both NFC faces) matched against
///    spool `tray_uuid` or `tag_uid`.
/// 2. If `tray_uuid` is valid and misses, stop (no fuzzy match onto a manual spool!).
/// 3. Otherwise try `tag_uid` if valid; if still unmatched and no valid RFID was supplied,
///    fall back to `setting_id` + `color`.
#[allow(dead_code)]
pub fn match_tray_to_spool<'a>(
    spools: &'a [FilamentSpool],
    tray_uuid: &str,
    tag_uid: &str,
    setting_id: &str,
    color: &str,
) -> Option<&'a FilamentSpool> {
    let uuid = tray_uuid.trim();
    if is_valid_tag_uid(uuid) {
        if let Some(found) = spools.iter().find(|s| {
            s.tray_uuid.eq_ignore_ascii_case(uuid) || s.tag_uid.eq_ignore_ascii_case(uuid)
        }) {
            return Some(found);
        }
        // Valid tray_uuid that missed catalogue: never fuzzy-match onto a manual spool.
        return None;
    }

    let chip = tag_uid.trim();
    if is_valid_tag_uid(chip) {
        if let Some(found) = spools.iter().find(|s| {
            s.tag_uid.eq_ignore_ascii_case(chip) || s.tray_uuid.eq_ignore_ascii_case(chip)
        }) {
            return Some(found);
        }
        return None;
    }

    let sid = setting_id.trim();
    let col = color.trim().trim_start_matches('#');
    if sid.is_empty() {
        return None;
    }
    spools.iter().find(|s| {
        s.filament_id.eq_ignore_ascii_case(sid)
            && (col.is_empty()
                || s.color_code
                    .trim()
                    .trim_start_matches('#')
                    .eq_ignore_ascii_case(col))
    })
}

// ---------------------------------------------------------------------------
// ABI 02.08.01 ams/sync, ABI 02.08.02 slot-mappings/sync & ABI 02.08.03 soft-match/pending
// ---------------------------------------------------------------------------

/// One tray payload for `POST /v1/design-user-service/my/filament/v2/ams/sync` (`02.08.01`+).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AmsSyncItem {
    pub rfid: String,
    pub ams_id: i32,
    pub ams_sn: String,
    pub ams_type: i32,
    pub color: String,
    pub color_type: i32,
    pub colors: Vec<String>,
    pub create_new: bool,
    pub filament_id: String,
    pub filament_name: String,
    pub filament_type: String,
    pub filament_vendor: String,
    pub is_support: bool,
    pub net_weight: i64,
    pub note: String,
    pub slot_id: String,
    pub total_net_weight: i64,
    pub tray_id_name: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AmsSyncParams {
    pub dev_id: String,
    pub items: Vec<AmsSyncItem>,
}

/// Local validation matching stock `02.08.01`+: reject empty `dev_id` or empty `items` (`-32`).
pub fn ams_sync_valid(params: &AmsSyncParams) -> bool {
    !params.dev_id.is_empty() && !params.items.is_empty()
}

/// Build `POST /v1/design-user-service/my/filament/v2/ams/sync` body.
///
/// Unlike `slot-mappings/sync`, empty strings and zero integers go out verbatim
/// (never mapped to JSON `null`), matching OBN `filament_body_test.cpp`.
pub fn ams_sync_body(params: &AmsSyncParams) -> Value {
    let items: Vec<Value> = params
        .items
        .iter()
        .map(|it| {
            json!({
                "RFID": it.rfid,
                "amsId": it.ams_id,
                "amsSn": it.ams_sn,
                "amsType": it.ams_type,
                "color": it.color,
                "colorType": it.color_type,
                "colors": it.colors,
                "createNew": it.create_new,
                "filamentId": it.filament_id,
                "filamentName": it.filament_name,
                "filamentType": it.filament_type,
                "filamentVendor": it.filament_vendor,
                "isSupport": it.is_support,
                "netWeight": it.net_weight,
                "note": it.note,
                "slotId": it.slot_id,
                "totalNetWeight": it.total_net_weight,
                "trayIdName": it.tray_id_name,
            })
        })
        .collect();
    json!({
        "devId": params.dev_id,
        "items": items,
    })
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SlotMappingItem {
    pub ams_sn: String,
    pub slot_id: String,
    /// `0` serializes as JSON `null` (unbind).
    pub spool_id: i64,
    /// Empty serializes as JSON `null` (unbind).
    pub rfid: String,
    pub ams_id: i32,
    pub ams_type: i32,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SlotMappingsSyncParams {
    pub dev_id: String,
    pub mappings: Vec<SlotMappingItem>,
}

/// Local validation matching stock `02.08.02.54`: reject empty `ams_sn`/`slot_id` or negative ints.
pub fn slot_mappings_valid(params: &SlotMappingsSyncParams) -> bool {
    params.mappings.iter().all(|m| {
        !m.ams_sn.is_empty()
            && !m.slot_id.is_empty()
            && m.ams_id >= 0
            && m.ams_type >= 0
            && m.spool_id >= 0
    })
}

/// Build `POST /v1/design-user-service/my/filament/v2/slot-mappings/sync` body.
///
/// Empty `rfid` and zero `spool_id` serialize as JSON `null` (unbind semantics).
pub fn slot_mappings_sync_body(params: &SlotMappingsSyncParams) -> Value {
    let mappings: Vec<Value> = params
        .mappings
        .iter()
        .map(|m| {
            json!({
                "amsId": m.ams_id,
                "amsSn": m.ams_sn,
                "amsType": m.ams_type,
                "rfid": if m.rfid.is_empty() { Value::Null } else { json!(m.rfid) },
                "slotId": m.slot_id,
                "spoolId": if m.spool_id == 0 { Value::Null } else { json!(m.spool_id) },
            })
        })
        .collect();
    json!({
        "devId": params.dev_id,
        "mappings": mappings,
    })
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct SoftMatchPendingResponse {
    pub hits: Vec<FilamentSpool>,
    pub candidates: Vec<Value>,
}

pub fn parse_soft_match_pending(v: &Value) -> SoftMatchPendingResponse {
    let hits = parse_cloud_filaments(v);
    let candidates = v
        .get("candidates")
        .or_else(|| v.pointer("/data/candidates"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    SoftMatchPendingResponse { hits, candidates }
}

/// Build `POST /v1/design-user-service/my/filament/v2/soft-match/pending` body.
///
/// Always emits all three keys (`action`: `"accept"` | `"link_other"` | `"create_new"`,
/// `spoolId`, and `targetSpoolId` including literal `0`).
pub fn soft_match_pending_action_body(action: &str, spool_id: i64, target_spool_id: i64) -> Value {
    json!({
        "action": action,
        "spoolId": spool_id,
        "targetSpoolId": target_spool_id,
    })
}

fn textish(v: &Value, keys: &[&str]) -> String {
    for key in keys {
        match v.get(*key) {
            Some(Value::String(s)) if !s.is_empty() => return s.clone(),
            Some(Value::Number(n)) => return n.to_string(),
            _ => {}
        }
    }
    String::new()
}

fn numish(v: &Value, keys: &[&str]) -> Option<f64> {
    for key in keys {
        match v.get(*key) {
            Some(Value::Number(n)) => return n.as_f64(),
            Some(Value::String(s)) => return s.parse().ok(),
            _ => {}
        }
    }
    None
}

fn intish(v: &Value, keys: &[&str]) -> Option<i32> {
    numish(v, keys).map(|n| n.round() as i32)
}

fn boolish(v: &Value, keys: &[&str]) -> bool {
    for key in keys {
        match v.get(*key) {
            Some(Value::Bool(b)) => return *b,
            Some(Value::Number(n)) => return n.as_i64().unwrap_or(0) != 0,
            Some(Value::String(s)) => {
                return matches!(s.to_ascii_lowercase().as_str(), "1" | "true" | "yes")
            }
            _ => {}
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filament_v2_paths_use_design_user_service_prefix() {
        assert_eq!(filament_v2_path(), "/v1/design-user-service/my/filament/v2");
        assert_eq!(
            filament_v2_batch_path(),
            "/v1/design-user-service/my/filament/v2/batch"
        );
        assert_eq!(
            filament_v2_ams_sync_path(),
            "/v1/design-user-service/my/filament/v2/ams/sync"
        );
        assert_eq!(
            filament_config_path(),
            "/v1/design-user-service/filament/config"
        );
        assert_eq!(
            filament_v2_slot_mappings_sync_path(),
            "/v1/design-user-service/my/filament/v2/slot-mappings/sync"
        );
        assert_eq!(
            filament_v2_soft_match_pending_path(),
            "/v1/design-user-service/my/filament/v2/soft-match/pending"
        );
        let q = FilamentQueryParams {
            category: "PLA".into(),
            status: "0".into(),
            spool_id: "4986700".into(),
            rfid: "ABC".into(),
            offset: 0,
            limit: 50,
        };
        assert_eq!(
            filament_v2_list_path(&q),
            "/v1/design-user-service/my/filament/v2?offset=0&limit=50&category=PLA&status=0&ids=4986700&RFIDs=ABC"
        );
        assert_eq!(
            filament_v2_soft_match_pending_query_path("31B1", "19C06A"),
            "/v1/design-user-service/my/filament/v2/soft-match/pending?devId=31B1&amsSn=19C06A"
        );
        assert_eq!(
            filament_v2_soft_match_pending_query_path("", ""),
            "/v1/design-user-service/my/filament/v2/soft-match/pending"
        );
    }

    #[test]
    fn parses_hits_envelope_and_serializes_int64_id() {
        let v = json!({
            "hits": [{
                "id": 4986700,
                "createType": "ams",
                "filamentVendor": "Bambu Lab",
                "filamentType": "PETG",
                "filamentName": "PETG Basic",
                "filamentId": "GFG00",
                "RFID": "C0150FF4913D492495F86923A61F8195",
                "color": "#898989",
                "colorType": 2,
                "netWeight": 975,
                "totalNetWeight": 1000,
                "status": 0,
                "trayIdName": "S05-C0"
            }]
        });
        let list = parse_cloud_filaments(&v);
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].spool_id, "4986700");
        assert_eq!(list[0].tray_uuid, "C0150FF4913D492495F86923A61F8195");
        assert_eq!(list[0].remain_percent, 98);

        let body = spool_to_cloud_json(&list[0]);
        assert_eq!(body["id"], json!(4986700i64));
        assert!(body["id"].is_i64());
        assert_eq!(body["createType"], "ams");
        assert_eq!(body["RFID"], "C0150FF4913D492495F86923A61F8195");
    }

    #[test]
    fn cloud_roundtrip_fixture() {
        let v = json!({
            "data": {
                "filaments": [{
                    "id": "42",
                    "filamentId": "GFA00",
                    "filamentVendor": "Bambu Lab",
                    "filamentType": "PLA",
                    "filamentName": "PLA Basic",
                    "color": "#00AE42",
                    "colorType": 2,
                    "totalNetWeight": 1000,
                    "netWeight": 820,
                    "note": "kitchen"
                }]
            }
        });
        let list = parse_cloud_filaments(&v);
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].spool_id, "42");
        assert_eq!(list[0].filament_id, "GFA00");
        assert_eq!(list[0].brand, "Bambu Lab");
        assert_eq!(list[0].remain_percent, 82);
        let body = spool_to_cloud_json(&list[0]);
        assert_eq!(body["filamentVendor"], "Bambu Lab");
        assert_eq!(body["filamentId"], "GFA00");
        assert_eq!(body["id"], json!(42i64));
        assert_eq!(body["createType"], "manual");
    }

    #[test]
    fn tray_uuid_matching_prevents_fuzzy_overwrite() {
        let rfid_spool = FilamentSpool {
            spool_id: "100".into(),
            filament_id: "GFA00".into(),
            color_code: "#FF0000".into(),
            tag_uid: "C0150FF4913D492495F86923A61F8195".into(),
            ..FilamentSpool::default()
        };

        let manual_spool = FilamentSpool {
            spool_id: "101".into(),
            filament_id: "GFA00".into(),
            color_code: "#FF0000".into(),
            ..FilamentSpool::default()
        };

        let spools = vec![rfid_spool, manual_spool];
        // Matches by tray_uuid
        let hit = match_tray_to_spool(
            &spools,
            "C0150FF4913D492495F86923A61F8195",
            "0102030405060708",
            "GFA00",
            "#FF0000",
        );
        assert_eq!(hit.map(|s| s.spool_id.as_str()), Some("100"));

        // Unknown valid tray_uuid must NOT fuzzy-match manual spool 101
        let miss = match_tray_to_spool(
            &spools,
            "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
            "0102030405060708",
            "GFA00",
            "#FF0000",
        );
        assert!(miss.is_none());

        // All-zero tray_uuid + tag_uid falls back to setting_id + color
        let fallback = match_tray_to_spool(
            &spools,
            "00000000000000000000000000000000",
            "0000000000000000",
            "GFA00",
            "FF0000",
        );
        assert!(fallback.is_some());
    }

    #[test]
    fn slot_mappings_and_soft_match_bodies() {
        let bind_params = SlotMappingsSyncParams {
            dev_id: "31B1".into(),
            mappings: vec![
                SlotMappingItem {
                    ams_sn: "19C06A".into(),
                    slot_id: "1".into(),
                    spool_id: 6498430,
                    rfid: "C015".into(),
                    ams_id: 0,
                    ams_type: 3,
                },
                SlotMappingItem {
                    ams_sn: "19C06A".into(),
                    slot_id: "2".into(),
                    spool_id: 0,
                    rfid: String::new(),
                    ams_id: 0,
                    ams_type: 3,
                },
            ],
        };
        assert!(slot_mappings_valid(&bind_params));
        let body = slot_mappings_sync_body(&bind_params);
        assert_eq!(body["mappings"][0]["spoolId"], 6498430);
        assert_eq!(body["mappings"][0]["rfid"], "C015");
        assert!(body["mappings"][1]["spoolId"].is_null());
        assert!(body["mappings"][1]["rfid"].is_null());

        let act = soft_match_pending_action_body("accept", 999000001, 0);
        assert_eq!(act["action"], "accept");
        assert_eq!(act["spoolId"], 999000001);
        assert_eq!(act["targetSpoolId"], 0);
    }

    #[test]
    fn local_spools_json_roundtrip() {
        let dir = std::env::temp_dir().join(format!("bambu-rs-spools-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let spool = FilamentSpool {
            spool_id: "local-1".into(),
            filament_id: "GFA00".into(),
            brand: "Bambu Lab".into(),
            series: "PLA Basic".into(),
            ..FilamentSpool::default()
        };
        save_spools(&dir, std::slice::from_ref(&spool)).unwrap();
        let loaded = load_spools(&dir).unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].filament_id, "GFA00");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
