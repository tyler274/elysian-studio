//! Per-model & generic HMS catalog (`hms_<lang>_<prefix>.json`, `hms_action_<prefix>.json`)
//! and structured action resolution (BambuStudio `HMS.cpp` / `DeviceErrorDialog.cpp`).

use std::path::{Path, PathBuf};

use elysian_device::{HmsCode, HmsSeverity};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

use crate::https::{self, HttpsError};
use crate::mqtt;
use crate::studio_import::default_studio_data_dir;

pub const HMS_HOST: &str = "e.bambulab.com";

#[derive(Debug, Error)]
pub enum HmsError {
    #[error("hms: {0}")]
    Message(String),
    #[error(transparent)]
    Https(#[from] HttpsError),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
}

/// Action semantics mapped from BambuStudio `DeviceErrorDialog::ActionButton`.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum HmsActionKind {
    /// `print.resume` (`err`, `job_id`, `param: "reserve"`).
    Resume,
    /// `print.ignore` (`err`, `job_id`, `param: "reserve"`).
    Ignore,
    /// `print.idle_ignore` (`err`, `type: 0`).
    IdleIgnore,
    /// `print.stop` (`err`, `job_id`, `param: "reserve"`).
    Stop,
    /// `print.clean_print_error` (`subtask_id`, `print_error`).
    CleanError,
    /// `system.uiop` close dialog (`name: "print_error"`, `action: "close"`, `err`).
    UiOpClose,
    /// `print.ams_control` (`"done"`).
    AmsDone,
    /// `print.ams_control` (`"resume"`).
    AmsResume,
    /// `print.ams_control` (`"abort"`).
    AmsAbort,
    /// `print.refresh_nozzle`.
    RefreshNozzle,
    /// `print.buzzer_ctrl` (`mode: 0`).
    StopBuzzer,
    /// `print.auto_stop_ams_dry`.
    StopDrying,
    /// `print.close_air_filt`.
    DisablePurification,
    /// UI navigation: open HMS assistant / wiki.
    OpenAssistant,
    /// UI navigation: open camera liveview.
    OpenLiveview,
    /// UI navigation: open nozzle rack panel.
    OpenRack,
    /// Dismiss dialog locally without MQTT command.
    Cancel,
    /// Unknown or custom button code from `hms_action_<model>.json`.
    Other(i32),
}

/// One actionable button associated with an HMS or `print_error` entry.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HmsActionButton {
    /// Raw BambuStudio `DeviceErrorDialog::ActionButton` integer code.
    pub code: i32,
    pub label: String,
    pub kind: HmsActionKind,
}

impl HmsActionButton {
    /// Map a raw `hms_action_<prefix>.json` button integer code to its label and MQTT action.
    pub fn from_code(code: i32) -> Self {
        let (label, kind) = match code {
            1 => ("View Liveview", HmsActionKind::OpenLiveview),
            2 => ("Resume Printing", HmsActionKind::Resume),
            3 => ("Resume (defects acceptable)", HmsActionKind::Resume),
            4 => ("Resume (problem solved)", HmsActionKind::Resume),
            5 => ("Stop Printing", HmsActionKind::Stop),
            6 => ("Check Assistant", HmsActionKind::OpenAssistant),
            7 => ("Filament Extruded, Continue", HmsActionKind::AmsDone),
            8 => ("Not Extruded Yet, Retry", HmsActionKind::AmsResume),
            9 => ("Finished, Continue", HmsActionKind::AmsResume),
            10 => ("Load Filament", HmsActionKind::Other(10)),
            11 => ("OK", HmsActionKind::CleanError),
            12 => ("Filament Loaded, Resume", HmsActionKind::Resume),
            13 => ("View Liveview", HmsActionKind::OpenLiveview),
            14 => ("Format USB Drive", HmsActionKind::OpenAssistant),
            15 => ("Set Up Laser Module", HmsActionKind::OpenAssistant),
            16 => ("Calibrate Laser Focus", HmsActionKind::OpenAssistant),
            17 => ("Set Up Cutting Module", HmsActionKind::OpenAssistant),
            18 => ("Calibrate Cutting Module", HmsActionKind::OpenAssistant),
            19 => ("Calibrate BirdsEye Camera", HmsActionKind::OpenAssistant),
            20 => ("Set Up AMS", HmsActionKind::OpenAssistant),
            21 => ("View Guide", HmsActionKind::OpenAssistant),
            22 => ("OK", HmsActionKind::CleanError),
            23 => ("No Reminder Next Time", HmsActionKind::IdleIgnore),
            24 => ("Recheck", HmsActionKind::RefreshNozzle),
            25 => ("Ignore. Don't Remind Next Time", HmsActionKind::Ignore),
            27 => ("Ignore this and Resume", HmsActionKind::Ignore),
            28 => ("Problem Solved and Resume", HmsActionKind::Resume),
            29 => ("Got it, Turn off the Fire Alarm", HmsActionKind::StopBuzzer),
            32 => ("View Cleaning Guide", HmsActionKind::OpenAssistant),
            33 => ("Continue", HmsActionKind::AmsResume),
            34 => ("Retry (problem solved)", HmsActionKind::AmsResume),
            35 => ("Stop Drying", HmsActionKind::StopDrying),
            36 => ("Proceed with Drying", HmsActionKind::Resume),
            37 => ("Cancel", HmsActionKind::Cancel),
            39 => ("Acknowledge", HmsActionKind::Cancel),
            40 => ("View Fire Drill Guide", HmsActionKind::OpenAssistant),
            41 => ("Proceed", HmsActionKind::Resume),
            43 => ("Lubricate Lead Screws", HmsActionKind::OpenAssistant),
            45 => ("Lubricate Linear Rails", HmsActionKind::OpenAssistant),
            46 => (
                "Clean & Lubricate Hotend Latch",
                HmsActionKind::OpenAssistant,
            ),
            47 => ("Set Up Hotend Rack", HmsActionKind::OpenRack),
            48 => ("Replace Hotend Latch", HmsActionKind::OpenAssistant),
            49 => ("OK", HmsActionKind::OpenRack),
            50 => ("Set Up Hotend Rack", HmsActionKind::OpenRack),
            51 => ("Abort", HmsActionKind::AmsAbort),
            54 => (
                "Disable Purification for This Print",
                HmsActionKind::DisablePurification,
            ),
            57 => ("Don't Remind Me", HmsActionKind::IdleIgnore),
            10000 => ("Cancel", HmsActionKind::Cancel),
            10001 => ("Done", HmsActionKind::AmsDone),
            10002 => ("Retry", HmsActionKind::AmsResume),
            10003 => ("Resume", HmsActionKind::Resume),
            10004 => ("Confirm", HmsActionKind::UiOpClose),
            other => ("Action", HmsActionKind::Other(other)),
        };
        Self {
            code,
            label: label.to_string(),
            kind,
        }
    }

    /// Build the unsigned MQTT command JSON for this button, if it maps to a printer command.
    pub fn to_mqtt_command(
        &self,
        sequence_id: u64,
        err_code: &str,
        job_id: &str,
        subtask_id: &str,
        print_error: u32,
    ) -> Option<String> {
        match self.kind {
            HmsActionKind::Resume => Some(mqtt::hms_resume(sequence_id, err_code, job_id)),
            HmsActionKind::Ignore => Some(mqtt::hms_ignore(sequence_id, err_code, job_id)),
            HmsActionKind::IdleIgnore => Some(mqtt::hms_idle_ignore(sequence_id, err_code, 0)),
            HmsActionKind::Stop => Some(mqtt::hms_stop(sequence_id, err_code, job_id)),
            HmsActionKind::CleanError => Some(mqtt::clean_print_error(
                sequence_id,
                subtask_id,
                print_error,
            )),
            HmsActionKind::UiOpClose => {
                let err_hex = if print_error != 0 {
                    format!("{print_error:08X}")
                } else {
                    err_code.to_ascii_uppercase()
                };
                Some(mqtt::system_uiop(sequence_id, &err_hex))
            }
            HmsActionKind::AmsDone => Some(mqtt::ams_control(sequence_id, "done")),
            HmsActionKind::AmsResume => Some(mqtt::ams_control(sequence_id, "resume")),
            HmsActionKind::AmsAbort => Some(mqtt::ams_control(sequence_id, "abort")),
            HmsActionKind::RefreshNozzle => Some(mqtt::refresh_nozzle(sequence_id)),
            HmsActionKind::StopBuzzer => Some(mqtt::buzzer_ctrl(sequence_id, 0)),
            HmsActionKind::StopDrying => Some(mqtt::auto_stop_ams_dry(sequence_id)),
            HmsActionKind::DisablePurification => Some(mqtt::close_air_filt(sequence_id)),
            HmsActionKind::OpenAssistant
            | HmsActionKind::OpenLiveview
            | HmsActionKind::OpenRack
            | HmsActionKind::Cancel
            | HmsActionKind::Other(_) => None,
        }
    }
}

/// Resolved structured HMS entry ready for UI/CLI display and action dispatch.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HmsEntry {
    pub code: HmsCode,
    pub long_error_code: String,
    pub dashed_code: String,
    pub severity: HmsSeverity,
    pub message: String,
    pub wiki_url: String,
    pub image: String,
    pub actions: Vec<HmsActionButton>,
}

/// Resolved structured `print_error` dialog entry (8-hex-digit code from `device_error` + `hms_action`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PrintErrorEntry {
    pub print_error: u32,
    pub error_code: String,
    pub severity: HmsSeverity,
    pub message: String,
    pub wiki_url: String,
    pub image: String,
    pub actions: Vec<HmsActionButton>,
}

/// Loaded per-model (with generic fallback) HMS info + action catalog.
#[derive(Debug, Clone, Default)]
pub struct HmsCatalog {
    pub model_prefix: String,
    pub lang: String,
    pub info: Option<Value>,
    pub actions: Option<Value>,
}

impl HmsCatalog {
    /// Load model-specific `hms_<lang>_<prefix>.json` and `hms_action_<prefix>.json`
    /// from `<config_dir>/hms/` and `~/.config/BambuStudio/hms/`, falling back to the
    /// generic `hms_<lang>.json` catalog if no per-model file is found.
    pub fn load_for_device(
        config_dir: impl AsRef<Path>,
        serial_or_prefix: &str,
        lang: &str,
    ) -> Self {
        let lang = if lang.is_empty() { "en" } else { lang };
        let prefix = model_prefix_from_serial(serial_or_prefix)
            .unwrap_or("")
            .to_ascii_uppercase();
        let info = load_model_catalog(&config_dir, &prefix, lang);
        let actions = load_model_actions(&config_dir, &prefix);
        Self {
            model_prefix: prefix,
            lang: lang.to_string(),
            info,
            actions,
        }
    }

    /// Construct directly from parsed JSON values (useful for tests or custom loaders).
    pub fn from_values(
        model_prefix: impl Into<String>,
        lang: impl Into<String>,
        info: Option<Value>,
        actions: Option<Value>,
    ) -> Self {
        let lang = lang.into();
        Self {
            model_prefix: model_prefix.into().to_ascii_uppercase(),
            lang: if lang.is_empty() {
                "en".to_string()
            } else {
                lang
            },
            info,
            actions,
        }
    }

    /// Look up a 16-hex-char HMS code in `device_hms`.
    pub fn lookup_hms_intro(&self, long_error_code: &str) -> Option<String> {
        self.info
            .as_ref()
            .and_then(|c| lookup_hms_intro(c, long_error_code, &self.lang))
    }

    /// Look up an 8-hex-char `print_error` code in `device_error`.
    pub fn lookup_device_error_intro(&self, error_code_hex8: &str) -> Option<String> {
        self.info
            .as_ref()
            .and_then(|c| lookup_device_error_intro(c, error_code_hex8, &self.lang))
    }

    /// Look up `(image, actions)` for either a 16-char HMS code or 8-char `print_error` code
    /// from `hms_action_<prefix>.json` (`HMSQuery::_query_error_image_action`).
    pub fn lookup_actions(&self, ecode: &str) -> (String, Vec<HmsActionButton>) {
        let Some(actions_json) = self.actions.as_ref() else {
            return (String::new(), Vec::new());
        };
        lookup_action_entry(actions_json, &self.model_prefix, ecode)
    }

    /// Resolve a `print.hms` item into a structured [`HmsEntry`] with severity, text,
    /// wiki link, and actionable buttons.
    pub fn resolve_hms(&self, code: HmsCode, serial: &str) -> HmsEntry {
        let long_error_code = code.long_error_code();
        let dashed_code = code.dashed_error_code();
        let message = self
            .lookup_hms_intro(&long_error_code)
            .unwrap_or_else(|| dashed_code.clone());
        let (image, actions) = self.lookup_actions(&long_error_code);
        let wiki_url = hms_wiki_url(
            &long_error_code,
            (!serial.is_empty()).then_some(serial),
            &self.lang,
        );
        HmsEntry {
            code,
            long_error_code,
            dashed_code,
            severity: code.severity(),
            message,
            wiki_url,
            image,
            actions,
        }
    }

    /// Resolve a `print.print_error` u32 into a structured [`PrintErrorEntry`].
    /// Includes a fallback `system.uiop` close action when no explicit action buttons are listed.
    pub fn resolve_print_error(&self, print_error: u32, serial: &str) -> PrintErrorEntry {
        let error_code = format!("{print_error:08X}");
        let message = self
            .lookup_device_error_intro(&error_code)
            .unwrap_or_else(|| format!("Print error {error_code}"));
        let (image, mut actions) = self.lookup_actions(&error_code);
        if actions.is_empty() && print_error != 0 {
            actions.push(HmsActionButton {
                code: 10004,
                label: "Dismiss".to_string(),
                kind: HmsActionKind::UiOpClose,
            });
        }
        let wiki_url = hms_wiki_url(
            &error_code,
            (!serial.is_empty()).then_some(serial),
            &self.lang,
        );
        PrintErrorEntry {
            print_error,
            error_code,
            severity: HmsSeverity::from_print_error(print_error),
            message,
            wiki_url,
            image,
            actions,
        }
    }
}

/// Extract the 3-character model prefix from a printer serial (e.g. `"31B"` for H2C).
pub fn model_prefix_from_serial(serial_or_prefix: &str) -> Option<&str> {
    let trimmed = serial_or_prefix.trim();
    if trimmed.len() >= 3 {
        trimmed.get(0..3)
    } else {
        None
    }
}

/// Build the Bambu Lab HMS wiki URL (`HMS.cpp::get_hms_wiki_url`).
pub fn hms_wiki_url(error_code: &str, serial: Option<&str>, lang: &str) -> String {
    let lang = if lang.is_empty() { "en" } else { lang };
    let code = error_code.to_ascii_uppercase();
    match serial.filter(|s| !s.is_empty()) {
        Some(dev_id) => {
            format!("https://{HMS_HOST}/index.php?e={code}&d={dev_id}&s=device_hms&lang={lang}")
        }
        None => format!("https://{HMS_HOST}/index.php?e={code}&s=device_hms&lang={lang}"),
    }
}

pub fn catalog_cache_dir(config_dir: impl AsRef<Path>) -> PathBuf {
    config_dir.as_ref().join("hms")
}

pub fn catalog_cache_path(config_dir: impl AsRef<Path>, lang: &str) -> PathBuf {
    catalog_cache_dir(config_dir).join(format!("hms_{lang}.json"))
}

pub fn model_catalog_path(hms_dir: impl AsRef<Path>, lang: &str, prefix: &str) -> PathBuf {
    hms_dir.as_ref().join(format!("hms_{lang}_{prefix}.json"))
}

pub fn model_action_path(hms_dir: impl AsRef<Path>, prefix: &str) -> PathBuf {
    hms_dir.as_ref().join(format!("hms_action_{prefix}.json"))
}

/// Candidate HMS directories: `<config_dir>/hms/` first, then BambuStudio's `hms/` dir.
pub fn candidate_hms_dirs(config_dir: impl AsRef<Path>) -> Vec<PathBuf> {
    let primary = catalog_cache_dir(&config_dir);
    let mut dirs = vec![primary.clone()];
    let studio_hms = default_studio_data_dir().join("hms");
    if studio_hms != primary {
        dirs.push(studio_hms);
    }
    dirs
}

pub fn load_cached_catalog(config_dir: impl AsRef<Path>, lang: &str) -> Option<Value> {
    let path = catalog_cache_path(config_dir, lang);
    read_json_file(&path)
}

/// Load per-model `hms_<lang>_<prefix>.json` across candidate HMS directories,
/// falling back to `hms_en_<prefix>.json` and then generic `hms_<lang>.json` / `hms_en.json`.
pub fn load_model_catalog(
    config_dir: impl AsRef<Path>,
    serial_or_prefix: &str,
    lang: &str,
) -> Option<Value> {
    let lang = if lang.is_empty() { "en" } else { lang };
    let dirs = candidate_hms_dirs(&config_dir);
    if let Some(prefix) = model_prefix_from_serial(serial_or_prefix) {
        let upper = prefix.to_ascii_uppercase();
        for dir in &dirs {
            if let Some(v) = read_json_file(&model_catalog_path(dir, lang, &upper)) {
                return Some(v);
            }
            if lang != "en" {
                if let Some(v) = read_json_file(&model_catalog_path(dir, "en", &upper)) {
                    return Some(v);
                }
            }
        }
    }
    for dir in &dirs {
        if let Some(v) = read_json_file(&dir.join(format!("hms_{lang}.json"))) {
            return Some(v);
        }
        if lang != "en" {
            if let Some(v) = read_json_file(&dir.join("hms_en.json")) {
                return Some(v);
            }
        }
    }
    None
}

/// Load per-model `hms_action_<prefix>.json` across candidate HMS directories.
pub fn load_model_actions(config_dir: impl AsRef<Path>, serial_or_prefix: &str) -> Option<Value> {
    let prefix = model_prefix_from_serial(serial_or_prefix)?.to_ascii_uppercase();
    for dir in candidate_hms_dirs(&config_dir) {
        if let Some(v) = read_json_file(&model_action_path(dir, &prefix)) {
            return Some(v);
        }
    }
    None
}

fn read_json_file(path: &Path) -> Option<Value> {
    let text = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

pub fn save_cached_catalog(
    config_dir: impl AsRef<Path>,
    lang: &str,
    catalog: &Value,
) -> Result<PathBuf, HmsError> {
    let dir = catalog_cache_dir(&config_dir);
    std::fs::create_dir_all(&dir)?;
    let path = catalog_cache_path(config_dir, lang);
    std::fs::write(&path, serde_json::to_vec_pretty(catalog)?)?;
    Ok(path)
}

/// C++ `HMSQuery::_query_hms_msg`: `device_hms[lang][].ecode` → `intro`.
pub fn lookup_hms_intro(catalog: &Value, long_error_code: &str, lang: &str) -> Option<String> {
    lookup_section_intro(catalog, "device_hms", long_error_code, lang)
}

/// C++ `HMSQuery::_query_error_msg`: `device_error[lang][].ecode` → `intro`.
pub fn lookup_device_error_intro(
    catalog: &Value,
    error_code_hex8: &str,
    lang: &str,
) -> Option<String> {
    lookup_section_intro(catalog, "device_error", error_code_hex8, lang)
}

fn lookup_section_intro(
    catalog: &Value,
    section: &str,
    error_code: &str,
    lang: &str,
) -> Option<String> {
    let want = error_code.to_ascii_uppercase();
    let data = catalog.get("data").unwrap_or(catalog);
    let table = data.get(section)?;
    let langs: Vec<&Value> = if lang.is_empty() {
        match table {
            Value::Object(map) => map.values().collect(),
            _ => vec![table],
        }
    } else {
        table
            .get(lang)
            .or_else(|| table.get("en"))
            .into_iter()
            .collect()
    };
    for list in langs {
        let Some(arr) = list.as_array() else {
            continue;
        };
        for item in arr {
            let Some(code) = item.get("ecode").and_then(Value::as_str) else {
                continue;
            };
            if code.eq_ignore_ascii_case(&want) {
                if let Some(intro) = item.get("intro").and_then(Value::as_str) {
                    if !intro.is_empty() {
                        return Some(intro.to_string());
                    }
                }
            }
        }
    }
    None
}

/// C++ `HMSQuery::_query_error_image_action` on `hms_action_<prefix>.json`.
pub fn lookup_action_entry(
    actions_json: &Value,
    model_prefix: &str,
    ecode: &str,
) -> (String, Vec<HmsActionButton>) {
    let want = ecode.to_ascii_uppercase();
    let prefix = model_prefix.to_ascii_uppercase();
    let Some(arr) = actions_json.get("data").and_then(Value::as_array) else {
        return (String::new(), Vec::new());
    };
    let mut default_match: Option<(String, Vec<HmsActionButton>)> = None;
    for item in arr {
        let Some(code) = item.get("ecode").and_then(Value::as_str) else {
            continue;
        };
        if !code.eq_ignore_ascii_case(&want) {
            continue;
        }
        let dev = item.get("device").and_then(Value::as_str).unwrap_or("");
        let exact = !prefix.is_empty() && dev.eq_ignore_ascii_case(&prefix);
        let is_default = dev.eq_ignore_ascii_case("default") || dev.is_empty();
        if !exact && !is_default && !prefix.is_empty() {
            continue;
        }
        let buttons = item
            .get("actions")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_i64().map(|n| HmsActionButton::from_code(n as i32)))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let image = item
            .get("image")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if exact || prefix.is_empty() {
            return (image, buttons);
        }
        if default_match.is_none() {
            default_match = Some((image, buttons));
        }
    }
    default_match.unwrap_or_else(|| (String::new(), Vec::new()))
}

pub fn describe_hms(catalog: Option<&Value>, code: HmsCode, lang: &str) -> String {
    let long = code.long_error_code();
    catalog
        .and_then(|c| lookup_hms_intro(c, &long, lang))
        .map(|intro| format!("{intro} [{long}]"))
        .unwrap_or(long)
}

/// HTTPS GET `https://e.bambulab.com/query.php?lang=…` (C++ `HMSQuery::download_hms_related`).
pub fn fetch_catalog(lang: &str) -> Result<Value, HmsError> {
    let lang = if lang.is_empty() { "en" } else { lang };
    let path = format!("/query.php?lang={lang}");
    let resp = https::request(
        "GET",
        HMS_HOST,
        &path,
        &[("Accept", "application/json")],
        None,
    )?;
    if resp.status != 200 {
        return Err(HmsError::Message(format!("HMS HTTP {}", resp.status)));
    }
    let value: Value = serde_json::from_str(&resp.body_text())?;
    if value.get("result").and_then(Value::as_i64) == Some(0) {
        if let Some(data) = value.get("data") {
            return Ok(data.clone());
        }
    }
    Ok(value)
}

pub fn refresh_catalog(config_dir: impl AsRef<Path>, lang: &str) -> Result<Value, HmsError> {
    let catalog = fetch_catalog(lang)?;
    save_cached_catalog(config_dir, lang, &catalog)?;
    Ok(catalog)
}

/// MQTT verification-failure HMS code filtered out of report frames by OBN (`hms_filter_test.cpp`).
pub const HMS_CODE_MQTT_VERIFY_FAILED: i64 = 65543;

/// Remove objects matching `code == 65543` from the top-level `"hms":[...]` array
/// without disturbing unrelated fields, non-object entries, nested arrays, strings
/// containing `]`, or malformed/unterminated JSON (OBN `hms_filter_test.cpp`, all 9 cases).
pub fn strip_mqtt_verify_hms_json(json: &str) -> String {
    try_filter_hms_code(json, HMS_CODE_MQTT_VERIFY_FAILED)
}

/// Remove objects whose integer `"code"` field equals `target_code` from the `"hms":[...]`
/// array in a report frame. Returns the original input unchanged if malformed or unmatched.
pub fn try_filter_hms_code(json: &str, target_code: i64) -> String {
    let Ok(mut root) = serde_json::from_str::<Value>(json) else {
        return json.to_string();
    };
    let Some(arr) = root.get_mut("hms").and_then(Value::as_array_mut) else {
        return json.to_string();
    };
    let before = arr.len();
    arr.retain(|item| {
        item.as_object()
            .and_then(|obj| obj.get("code"))
            .and_then(Value::as_i64)
            != Some(target_code)
    });
    if arr.len() == before {
        return json.to_string();
    }
    serde_json::to_string(&root).unwrap_or_else(|_| json.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn looks_up_intro_from_catalog() {
        let catalog = serde_json::json!({
            "device_hms": {
                "en": [
                    {"ecode": "0700010000010001", "intro": "Filament runout"}
                ]
            }
        });
        let code = HmsCode {
            attr: 0x0700_0100,
            code: 0x0001_0001,
        };
        assert_eq!(
            describe_hms(Some(&catalog), code, "en"),
            "Filament runout [0700010000010001]"
        );
        assert_eq!(describe_hms(None, code, "en"), "0700010000010001");
    }

    #[test]
    fn cache_roundtrip() {
        let dir = std::env::temp_dir().join(format!("bambu-hms-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let catalog = serde_json::json!({"device_hms": {"en": []}});
        save_cached_catalog(&dir, "en", &catalog).unwrap();
        let loaded = load_cached_catalog(&dir, "en").unwrap();
        assert_eq!(loaded, catalog);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn per_model_31b_catalog_and_actions_resolve_structured_entries() {
        let dir = std::env::temp_dir().join(format!("bambu-hms-31b-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let hms_dir = catalog_cache_dir(&dir);
        std::fs::create_dir_all(&hms_dir).unwrap();

        let info_31b = serde_json::json!({
            "result": 0,
            "data": {
                "device_hms": {
                    "en": [
                        {
                            "ecode": "0704220000020025",
                            "intro": "AMS E slot 3 feed resistance is too high."
                        }
                    ]
                },
                "device_error": {
                    "en": [
                        {
                            "ecode": "07028011",
                            "intro": "Failed to feed the filament into the extruder."
                        }
                    ]
                }
            }
        });
        let actions_31b = serde_json::json!({
            "result": 0,
            "data": [
                {
                    "ecode": "0704220000020025",
                    "image": "ams_feed.png",
                    "actions": [4, 27, 5],
                    "device": "31B"
                },
                {
                    "ecode": "07028011",
                    "image": "cfbd7c18d8c0cede93b6eaa40ca825f0.png",
                    "actions": [4, 6, 10004],
                    "device": "31B"
                }
            ]
        });
        std::fs::write(
            model_catalog_path(&hms_dir, "en", "31B"),
            serde_json::to_vec(&info_31b).unwrap(),
        )
        .unwrap();
        std::fs::write(
            model_action_path(&hms_dir, "31B"),
            serde_json::to_vec(&actions_31b).unwrap(),
        )
        .unwrap();

        let cat = HmsCatalog::load_for_device(&dir, "31B00A000000001", "en");
        assert_eq!(cat.model_prefix, "31B");

        // Resolve 16-char HMS entry
        let hms_code = HmsCode {
            attr: 0x0704_2200,
            code: 0x0002_0025,
        };
        let entry = cat.resolve_hms(hms_code, "31B00A000000001");
        assert_eq!(entry.long_error_code, "0704220000020025");
        assert_eq!(entry.dashed_code, "0704-2200-0002-0025");
        assert_eq!(entry.severity, HmsSeverity::Serious);
        assert_eq!(entry.message, "AMS E slot 3 feed resistance is too high.");
        assert_eq!(entry.image, "ams_feed.png");
        assert_eq!(
            entry.wiki_url,
            "https://e.bambulab.com/index.php?e=0704220000020025&d=31B00A000000001&s=device_hms&lang=en"
        );
        assert_eq!(entry.actions.len(), 3);
        assert_eq!(entry.actions[0].kind, HmsActionKind::Resume);
        assert_eq!(entry.actions[1].kind, HmsActionKind::Ignore);
        assert_eq!(entry.actions[2].kind, HmsActionKind::Stop);

        // Verify action buttons produce exact MQTT payloads
        let resume_cmd: Value = serde_json::from_str(
            &entry.actions[0]
                .to_mqtt_command(101, &entry.long_error_code, "job1", "sub1", 0)
                .unwrap(),
        )
        .unwrap();
        assert_eq!(resume_cmd["print"]["command"], "resume");
        assert_eq!(resume_cmd["print"]["err"], "0704220000020025");

        let ignore_cmd: Value = serde_json::from_str(
            &entry.actions[1]
                .to_mqtt_command(102, &entry.long_error_code, "job1", "sub1", 0)
                .unwrap(),
        )
        .unwrap();
        assert_eq!(ignore_cmd["print"]["command"], "ignore");

        let stop_cmd: Value = serde_json::from_str(
            &entry.actions[2]
                .to_mqtt_command(103, &entry.long_error_code, "job1", "sub1", 0)
                .unwrap(),
        )
        .unwrap();
        assert_eq!(stop_cmd["print"]["command"], "stop");

        // Resolve 8-char print_error entry + system.uiop button
        let perr = cat.resolve_print_error(0x0702_8011, "31B00A000000001");
        assert_eq!(perr.error_code, "07028011");
        assert_eq!(perr.severity, HmsSeverity::Serious);
        assert_eq!(
            perr.message,
            "Failed to feed the filament into the extruder."
        );
        assert_eq!(perr.image, "cfbd7c18d8c0cede93b6eaa40ca825f0.png");
        assert_eq!(perr.actions[2].kind, HmsActionKind::UiOpClose);
        let uiop_cmd: Value = serde_json::from_str(
            &perr.actions[2]
                .to_mqtt_command(104, &perr.error_code, "job1", "sub1", perr.print_error)
                .unwrap(),
        )
        .unwrap();
        assert_eq!(uiop_cmd["system"]["command"], "uiop");
        assert_eq!(uiop_cmd["system"]["err"], "07028011");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn falls_back_to_generic_catalog_when_model_file_missing() {
        let dir = std::env::temp_dir().join(format!("bambu-hms-fallback-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let generic = serde_json::json!({
            "device_hms": {
                "en": [
                    {"ecode": "0300010000010001", "intro": "Generic HMS entry"}
                ]
            }
        });
        save_cached_catalog(&dir, "en", &generic).unwrap();
        let cat = HmsCatalog::load_for_device(&dir, "ZZZ00A000000001", "en");
        let entry = cat.resolve_hms(
            HmsCode {
                attr: 0x0300_0100,
                code: 0x0001_0001,
            },
            "ZZZ00A000000001",
        );
        assert_eq!(entry.message, "Generic HMS entry");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn loads_real_bambu_studio_31b_hms_if_installed() {
        let studio_hms = default_studio_data_dir().join("hms");
        if !model_catalog_path(&studio_hms, "en", "31B").exists() {
            return;
        }
        let empty_cfg =
            std::env::temp_dir().join(format!("bambu-hms-empty-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&empty_cfg);
        let cat = HmsCatalog::load_for_device(&empty_cfg, "31B00A000000001", "en");
        assert!(cat.info.is_some());
        assert!(cat.actions.is_some());
        let entry = cat.resolve_hms(
            HmsCode {
                attr: 0x0704_2200,
                code: 0x0002_0025,
            },
            "31B00A000000001",
        );
        assert!(entry.message.contains("feed resistance"));
        let perr = cat.resolve_print_error(0x0702_8011, "31B00A000000001");
        assert!(!perr.actions.is_empty());
        assert!(!perr.image.is_empty());
    }

    #[test]
    fn decodes_h2c_31b_action_codes_43_45_and_rack() {
        let a43 = HmsActionButton::from_code(43);
        assert_eq!(a43.label, "Lubricate Lead Screws");
        assert_eq!(a43.kind, HmsActionKind::OpenAssistant);

        let a45 = HmsActionButton::from_code(45);
        assert_eq!(a45.label, "Lubricate Linear Rails");
        assert_eq!(a45.kind, HmsActionKind::OpenAssistant);

        let a47 = HmsActionButton::from_code(47);
        assert_eq!(a47.label, "Set Up Hotend Rack");
        assert_eq!(a47.kind, HmsActionKind::OpenRack);

        let a50 = HmsActionButton::from_code(50);
        assert_eq!(a50.label, "Set Up Hotend Rack");
        assert_eq!(a50.kind, HmsActionKind::OpenRack);

        let a39 = HmsActionButton::from_code(39);
        assert_eq!(a39.label, "Acknowledge");
        assert_eq!(a39.kind, HmsActionKind::Cancel);
    }
}
