//! LAN/Cloud MQTT topics, H2C (`O1C2`) & legacy `push_status` parsing, incremental
//! `msg: 1` diff merging, and full Studio MQTT command builders
//! (OpenBambuAPI / open-bamboo-networking §12).

use std::sync::atomic::{AtomicU64, Ordering};

use elysian_device::{
    AirductMode, AirductPart, AirductState, AmsState, AmsTray, AmsUnit, ExtToolState, ExtruderInfo,
    ExtruderSystemState, FilaSwitchState, HmsCode, IpcamState, MachineState, ModuleVersionInfo,
    NozzleRackState, NozzleSlot, PlateState, UpgradeState, UpgradeVersionItem, XcamState,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

pub const LAN_MQTT_PORT: u16 = 8883;
pub const LAN_MQTT_USER: &str = "bblp";

/// `print.fun` bit 29 set ⇒ Developer Mode **off** (field encryption / signing required).
pub const FUN_BIT_SECURED: u32 = 29;
/// `print.fun` bit 31 set ⇒ `:6000` BRTC eMMC upload tunnel supported (`is_support_brtc`).
pub const FUN_BIT_BRTC: u32 = 31;
/// `print.fun2` bit 17 set ⇒ `:6000` internal model-cache file-read gate.
pub const FUN2_BIT_MODEL_INTERNAL_STORAGE: u32 = 17;

/// Stock plugin seeds `project_file` in 20000–29999; reusing 20001 across process
/// restarts can yield `err_code` 84033544.
pub fn next_sequence_id() -> u64 {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let mut n = SEQ.fetch_add(1, Ordering::Relaxed);
    if n == 0 {
        let seed = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(1);
        SEQ.store(seed, Ordering::Relaxed);
        n = SEQ.fetch_add(1, Ordering::Relaxed);
    }
    20_000 + (n % 10_000)
}

pub fn report_topic(serial: &str) -> String {
    format!("device/{serial}/report")
}

/// True when a MQTT report is an actual command failure.
///
/// `push_status` always includes `"print_error": 0`; treating the key as a
/// rejection made every LAN print command fail after publish.
pub fn mqtt_report_rejected(body: &str) -> bool {
    if body.contains("\"result\":\"fail\"") || body.contains("\"result\":\"failed\"") {
        return true;
    }
    let Ok(v) = serde_json::from_str::<Value>(body) else {
        return false;
    };
    let section = v
        .get("print")
        .or_else(|| v.get("upgrade"))
        .or_else(|| v.get("liveview"))
        .or_else(|| v.get("system"))
        .or_else(|| v.get("camera"))
        .or_else(|| v.get("xcam"))
        .unwrap_or(&v);
    if matches!(
        section.get("result").and_then(Value::as_str),
        Some("fail" | "failed")
    ) {
        return true;
    }
    if section
        .get("err_code")
        .and_then(Value::as_i64)
        .is_some_and(|c| c != 0)
    {
        return true;
    }
    match section.get("print_error").or_else(|| v.get("print_error")) {
        Some(Value::Number(n)) => n.as_u64().unwrap_or(0) != 0,
        Some(Value::String(s)) => {
            let t = s.trim();
            !t.is_empty() && t != "0" && t.parse::<u64>().ok().is_none_or(|n| n != 0)
        }
        _ => false,
    }
}

pub fn request_topic(serial: &str) -> String {
    format!("device/{serial}/request")
}

// ============================================================================
// Status / Info / Pushing / System Commands
// ============================================================================

/// Build a `gcode_line` request (unsigned). Sign with [`crate::signing::maybe_sign`].
pub fn gcode_line(sequence_id: u64, gcode: &str) -> String {
    serde_json::json!({
        "print": {
            "sequence_id": sequence_id.to_string(),
            "command": "gcode_line",
            "param": gcode,
        }
    })
    .to_string()
}

pub fn pushall(sequence_id: u64) -> String {
    serde_json::json!({
        "pushing": {
            "sequence_id": sequence_id.to_string(),
            "command": "pushall",
            "version": 1,
            "push_target": 1
        }
    })
    .to_string()
}

pub fn pushing_start(sequence_id: u64) -> String {
    serde_json::json!({
        "pushing": {
            "sequence_id": sequence_id.to_string(),
            "command": "start"
        }
    })
    .to_string()
}

pub fn pushing_stop(sequence_id: u64) -> String {
    serde_json::json!({
        "pushing": {
            "sequence_id": sequence_id.to_string(),
            "command": "stop"
        }
    })
    .to_string()
}

/// C++ `MachineObject::command_get_version`.
pub fn get_version(sequence_id: u64) -> String {
    serde_json::json!({
        "info": {
            "sequence_id": sequence_id.to_string(),
            "command": "get_version"
        }
    })
    .to_string()
}

/// Studio `get_ota_version`: `info.module[]` entry named `ota`.
pub fn parse_ota_version(payload: &str) -> Option<String> {
    let modules = parse_module_versions(payload)?;
    modules
        .into_iter()
        .find(|m| m.name == "ota" && !m.sw_ver.is_empty())
        .map(|m| m.sw_ver)
}

/// Parse all module firmware entries from `info.get_version` (`info.module[]`).
pub fn parse_module_versions(payload: &str) -> Option<Vec<ModuleVersionInfo>> {
    let v: Value = serde_json::from_str(payload).ok()?;
    parse_module_versions_value(&v)
}

fn parse_module_versions_value(v: &Value) -> Option<Vec<ModuleVersionInfo>> {
    let info = v.get("info")?;
    if info.get("command").and_then(Value::as_str) != Some("get_version") {
        return None;
    }
    let modules = info.get("module")?.as_array()?;
    let mut out = Vec::with_capacity(modules.len());
    for module in modules {
        let name = textish(module, "name").unwrap_or_default();
        if name.is_empty() {
            continue;
        }
        out.push(ModuleVersionInfo {
            name,
            product_name: textish(module, "product_name").unwrap_or_default(),
            sw_ver: textish(module, "sw_ver")
                .map(|s| s.trim().to_string())
                .unwrap_or_default(),
            hw_ver: textish(module, "hw_ver")
                .map(|s| s.trim().to_string())
                .unwrap_or_default(),
            sn: textish(module, "sn").unwrap_or_default(),
            visible: module
                .get("visible")
                .and_then(Value::as_bool)
                .unwrap_or(true),
        });
    }
    Some(out)
}

/// Merge an `info.get_version` reply into `MachineState` (`ota_version` + `module_versions`).
pub fn merge_get_version(state: &mut MachineState, payload: &Value) -> bool {
    let Some(modules) = parse_module_versions_value(payload) else {
        return false;
    };
    if let Some(ota) = modules
        .iter()
        .find(|m| m.name == "ota" && !m.sw_ver.is_empty())
    {
        state.ota_version = ota.sw_ver.clone();
    }
    state.module_versions = modules;
    true
}

/// C++ `MachineObject::command_get_access_code` (`system.get_access_code`).
pub fn system_get_access_code(sequence_id: u64) -> String {
    serde_json::json!({
        "system": {
            "sequence_id": sequence_id.to_string(),
            "command": "get_access_code"
        }
    })
    .to_string()
}

/// C++ `MachineObject::command_clean_print_error_uiop` (`system.uiop`).
pub fn system_uiop(sequence_id: u64, err_hex: &str) -> String {
    serde_json::json!({
        "system": {
            "sequence_id": sequence_id.to_string(),
            "command": "uiop",
            "name": "print_error",
            "action": "close",
            "source": 1,
            "type": "dialog",
            "err": err_hex
        }
    })
    .to_string()
}

/// C++ `DeviceManager.cpp` `system.set_door_stat` (`0` disabled, `1` warning, `2` pause).
pub fn system_set_door_stat(sequence_id: u64, config: u8) -> String {
    serde_json::json!({
        "system": {
            "sequence_id": sequence_id.to_string(),
            "command": "set_door_stat",
            "config": config
        }
    })
    .to_string()
}

/// C++ `DeviceManager.cpp` `system.print_cache_set` (save remote print files to storage).
pub fn system_print_cache_set(sequence_id: u64, enable: bool) -> String {
    serde_json::json!({
        "system": {
            "sequence_id": sequence_id.to_string(),
            "command": "print_cache_set",
            "config": enable
        }
    })
    .to_string()
}

fn print_command(sequence_id: u64, command: &str, param: &str) -> String {
    serde_json::json!({
        "print": {
            "sequence_id": sequence_id.to_string(),
            "command": command,
            "param": param,
        }
    })
    .to_string()
}

/// C++ `MachineObject::command_task_pause`.
pub fn pause(sequence_id: u64) -> String {
    print_command(sequence_id, "pause", "")
}

/// C++ `MachineObject::command_task_resume`.
pub fn resume(sequence_id: u64) -> String {
    print_command(sequence_id, "resume", "")
}

/// C++ `MachineObject::command_task_abort`.
pub fn stop(sequence_id: u64) -> String {
    print_command(sequence_id, "stop", "")
}

/// C++ `MachineObject::command_set_printing_speed` (`param` is the level int).
pub fn print_speed(sequence_id: u64, level: u8) -> String {
    print_command(sequence_id, "print_speed", &level.to_string())
}

/// C++ `DevLamp::command_set_chamber_light` (`led_node` = `chamber_light`).
pub fn chamber_light(sequence_id: u64, on: bool) -> String {
    chamber_light_node(sequence_id, "chamber_light", on)
}

/// C++ `DevLamp::command_set_chamber_light2` (second top bar on H2/H2C).
pub fn chamber_light2(sequence_id: u64, on: bool) -> String {
    chamber_light_node(sequence_id, "chamber_light2", on)
}

/// Studio `DevLamp::command_set_chamber_light*` (`loop_times` 1, `interval_time` 1000).
fn chamber_light_node(sequence_id: u64, node: &str, on: bool) -> String {
    serde_json::json!({
        "system": {
            "command": "ledctrl",
            "led_node": node,
            "sequence_id": sequence_id.to_string(),
            "led_mode": if on { "on" } else { "off" },
            "led_on_time": 500,
            "led_off_time": 500,
            "loop_times": 1,
            "interval_time": 1000
        }
    })
    .to_string()
}

// ============================================================================
// Dual-Nozzle, Thermal, Airduct & Nozzle Rack Commands (§12.4, §12.5, §12.14)
// ============================================================================

/// C++ `MachineObject::command_set_bed` (typed MQTT, not `gcode_line` M140).
pub fn set_bed_temp(sequence_id: u64, temp_c: u16) -> String {
    serde_json::json!({
        "print": {
            "sequence_id": sequence_id.to_string(),
            "command": "set_bed_temp",
            "temp": temp_c,
        }
    })
    .to_string()
}

/// C++ `MachineObject::command_set_nozzle_new` (compat wrapper targeting extruder 0).
pub fn set_nozzle_temp(sequence_id: u64, temp_c: u16) -> String {
    set_nozzle_temp_for(sequence_id, 0, temp_c)
}

/// C++ `MachineObject::command_set_nozzle_new` targeting a specific extruder (`0` Right, `1` Left).
pub fn set_nozzle_temp_for(sequence_id: u64, extruder_index: u8, temp_c: u16) -> String {
    serde_json::json!({
        "print": {
            "sequence_id": sequence_id.to_string(),
            "command": "set_nozzle_temp",
            "extruder_index": extruder_index,
            "target_temp": temp_c,
        }
    })
    .to_string()
}

/// C++ `DevCtrl::command_select_extruder` (`print.select_extruder`).
pub fn select_extruder(sequence_id: u64, extruder_index: u8) -> String {
    serde_json::json!({
        "print": {
            "sequence_id": sequence_id.to_string(),
            "command": "select_extruder",
            "extruder_index": extruder_index,
        }
    })
    .to_string()
}

/// C++ `MachineObject::command_set_extrusion_length` (`print.set_extrusion_length`).
pub fn set_extrusion_length(sequence_id: u64, extruder_index: u8, length_mm: i32) -> String {
    serde_json::json!({
        "print": {
            "sequence_id": sequence_id.to_string(),
            "command": "set_extrusion_length",
            "extruder_index": extruder_index,
            "length": length_mm,
        }
    })
    .to_string()
}

/// C++ `DevChamberCtrl` (`print.set_ctt` — chamber target temperature °C).
pub fn set_chamber_temp(sequence_id: u64, temp_c: u16) -> String {
    serde_json::json!({
        "print": {
            "sequence_id": sequence_id.to_string(),
            "command": "set_ctt",
            "ctt_val": temp_c,
        }
    })
    .to_string()
}

/// C++ `DevPrintOptions` (`print.set_against_continued_heating_mode`).
pub fn set_against_continued_heating_mode(sequence_id: u64, enable: bool) -> String {
    serde_json::json!({
        "print": {
            "sequence_id": sequence_id.to_string(),
            "command": "set_against_continued_heating_mode",
            "enable": enable,
        }
    })
    .to_string()
}

/// C++ `DevFan::command_control_fan_new` (`fan_index` + `speed` 0–255).
pub fn set_fan(sequence_id: u64, fan_index: u8, speed: u8) -> String {
    serde_json::json!({
        "print": {
            "sequence_id": sequence_id.to_string(),
            "command": "set_fan",
            "fan_index": fan_index,
            "speed": speed,
        }
    })
    .to_string()
}

/// C++ `DevFan::command_control_air_duct` (`print.set_airduct`).
pub fn set_airduct(sequence_id: u64, mode_id: i32, submode: i32) -> String {
    serde_json::json!({
        "print": {
            "sequence_id": sequence_id.to_string(),
            "command": "set_airduct",
            "modeId": mode_id,
            "submode": submode,
        }
    })
    .to_string()
}

/// C++ `MachineObject::command_refresh_nozzle` (`print.refresh_nozzle`).
pub fn refresh_nozzle(sequence_id: u64) -> String {
    serde_json::json!({
        "print": {
            "sequence_id": sequence_id.to_string(),
            "command": "refresh_nozzle",
        }
    })
    .to_string()
}

/// Physical nozzle/extruder position ID constants matching BambuStudio `DevDefs.h:98-106`.
///
/// IMPORTANT: Hardware/wire IDs are opposite of logical slicer IDs (`LOGIC_L=0, LOGIC_R=1`):
/// - `0` (`MAIN_EXTRUDER_ID`) = Physical **Right** (`R`)
/// - `1` (`DEPUTY_EXTRUDER_ID`) = Physical **Left** (`L`)
/// - `0x10 + slot_id` (`16..=21`) = H2C Vortex induction rack slots **R1..R6**
pub const PHYSICAL_EXTRUDER_RIGHT: i32 = 0;
pub const PHYSICAL_EXTRUDER_LEFT: i32 = 1;
pub const VORTEX_RACK_POS_BASE: i32 = 0x10;

/// One logical nozzle group for `print.get_auto_nozzle_mapping` (V1).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AutoNozzleGroup {
    pub id: i32,
    /// 1-based extruder id (`1` = logical left, `2` = logical right).
    pub ext: i32,
    pub dia: f32,
    /// Volume / flow type label (`"Standard"`, `"High Flow"`, `"TPU Flow"`).
    pub vol: String,
}

/// One filament entry in `print.get_auto_nozzle_mapping` (V0, `DevMappingNozzle.cpp:122-133`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AutoNozzleFilaInfo {
    /// 1-based filament index (`fila.id + 1`).
    pub id: i32,
    /// `1` = logical left, `2` = logical right.
    pub direction: i32,
    pub group: i32,
    /// Nozzle diameter formatted with 2 decimals (e.g. `"0.40"`).
    pub nozzle_d: String,
    /// `"Standard"` or `"High Flow"`.
    pub nozzle_v: String,
    /// Filament ID/category (e.g. `"GFA00"`).
    pub cate: String,
    /// RGBA/RGB hex color (e.g. `"#00AE42"`).
    pub color: String,
}

/// One physical nozzle entry in `print.get_auto_nozzle_mapping` (V0, `DevMappingNozzle.cpp:138-174`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AutoNozzlePhysicalInfo {
    /// `0` = Right (or `replace_nozzle_tar`), `1` = Left, `0x10 + rack_id` = Vortex rack R1..R6.
    pub pos: i32,
    /// Diameter formatted with 2 decimals (e.g. `"0.40"`).
    pub nozzle_d: String,
    /// `"Standard"` or `"High Flow"`.
    pub nozzle_v: String,
    pub wear: f32,
    pub cate: String,
    pub color: String,
}

/// Parameters for `print.get_auto_nozzle_mapping` V0 (`DevMappingNozzle::CtrlGetAutoNozzleMappingV0`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AutoNozzleMappingV0Params {
    pub calibration: i32,
    pub extrude_cali_manual_mode: i32,
    /// First-use order per 1-based filament slot (`-1` for unused slots).
    pub filament_seq: Vec<i32>,
    /// Packed `(ams_id << 8) | slot_id` pairs keyed by 0-based filament index (padded to 33 with `0xFFFF`).
    pub ams_slots: Vec<(usize, u16)>,
    pub fila_info: Vec<AutoNozzleFilaInfo>,
    pub nozzle_info: Vec<AutoNozzlePhysicalInfo>,
}

/// Parsed reply from `print.get_auto_nozzle_mapping` (`DevMappingNozzle::ParseAutoNozzleMapping`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AutoNozzleMappingReply {
    pub sequence_id: String,
    pub result: String,
    pub reason: String,
    pub errno: i32,
    pub version: i32,
    pub mapping_type: String,
    /// Physical nozzle position IDs indexed by filament/group (`0=R, 1=L, 16..=21=R1..R6`).
    pub mapping: Vec<i32>,
    pub detail: Value,
}

impl AutoNozzleMappingReply {
    pub fn is_ok(&self) -> bool {
        self.errno == 0
            && (self.result.eq_ignore_ascii_case("success")
                || self.result.eq_ignore_ascii_case("ok")
                || (!self.mapping.is_empty() && !self.result.eq_ignore_ascii_case("fail")))
    }
}

/// C++ `DevMappingNozzle::CtrlGetAutoNozzleMappingV1` (`print.get_auto_nozzle_mapping`, V1 shape).
pub fn get_auto_nozzle_mapping(sequence_id: u64, groups: &[AutoNozzleGroup]) -> String {
    serde_json::json!({
        "print": {
            "sequence_id": sequence_id.to_string(),
            "command": "get_auto_nozzle_mapping",
            "group_info": groups,
            "version": 1,
        }
    })
    .to_string()
}

/// C++ `DevMappingNozzle::CtrlGetAutoNozzleMappingV0` (`print.get_auto_nozzle_mapping`, V0 shape).
pub fn get_auto_nozzle_mapping_v0(sequence_id: u64, params: &AutoNozzleMappingV0Params) -> String {
    let mut ams_mapping = vec![0xFFFFi32; 33];
    for &(fila_idx, packed) in &params.ams_slots {
        if let Some(slot) = ams_mapping.get_mut(fila_idx + 1) {
            *slot = i32::from(packed);
        }
    }
    serde_json::json!({
        "print": {
            "sequence_id": sequence_id.to_string(),
            "command": "get_auto_nozzle_mapping",
            "calibration": params.calibration,
            "extrude_cali_manual_mode": params.extrude_cali_manual_mode,
            "filament_seq": params.filament_seq,
            "ams_mapping": ams_mapping,
            "fila_info": params.fila_info,
            "nozzle_info": params.nozzle_info,
        }
    })
    .to_string()
}

/// Parse an MQTT reply to `print.get_auto_nozzle_mapping` (`DevMappingNozzle.cpp:244-268`).
pub fn parse_auto_nozzle_mapping_reply(payload: &str) -> Option<AutoNozzleMappingReply> {
    let v: Value = serde_json::from_str(payload).ok()?;
    let print = v.get("print").unwrap_or(&v);
    if print.get("command").and_then(Value::as_str) != Some("get_auto_nozzle_mapping") {
        return None;
    }
    let mapping = print
        .get("mapping")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|x| x.as_i64().map(|n| n as i32))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    Some(AutoNozzleMappingReply {
        sequence_id: textish(print, "sequence_id").unwrap_or_default(),
        result: textish(print, "result").unwrap_or_default(),
        reason: textish(print, "reason").unwrap_or_default(),
        errno: optional_i32(print, "errno").unwrap_or(0),
        version: optional_i32(print, "version").unwrap_or(0),
        mapping_type: textish(print, "type").unwrap_or_default(),
        mapping,
        detail: print.get("detail").cloned().unwrap_or(Value::Null),
    })
}

// ============================================================================
// AMS Commands (§12.7)
// ============================================================================

/// C++ `MachineObject::command_ams_change_filament` (`load` vs unload `target`/`slot_id` 255).
pub fn ams_change_filament(
    sequence_id: u64,
    load: bool,
    ams_id: u8,
    slot_id: u8,
    old_temp: u16,
    new_temp: u16,
) -> String {
    ams_change_filament_extruder(sequence_id, load, ams_id, slot_id, old_temp, new_temp, None)
}

/// Dual-extruder variant of `print.ams_change_filament` supporting optional `extruder_id`.
#[allow(clippy::too_many_arguments)]
pub fn ams_change_filament_extruder(
    sequence_id: u64,
    load: bool,
    ams_id: u8,
    slot_id: u8,
    old_temp: u16,
    new_temp: u16,
    extruder_id: Option<u8>,
) -> String {
    let tray_id = if ams_id < 16 {
        u16::from(ams_id) * 4 + u16::from(slot_id)
    } else {
        0
    };
    let (target, slot) = if load {
        let target = if tray_id == 0 {
            u16::from(ams_id)
        } else {
            tray_id
        };
        (target, u16::from(slot_id))
    } else {
        (255, 255)
    };
    let mut print = Map::new();
    print.insert("command".into(), "ams_change_filament".into());
    print.insert("sequence_id".into(), sequence_id.to_string().into());
    print.insert("curr_temp".into(), old_temp.into());
    print.insert("tar_temp".into(), new_temp.into());
    print.insert("ams_id".into(), ams_id.into());
    print.insert("target".into(), target.into());
    print.insert("slot_id".into(), slot.into());
    if let Some(ext) = extruder_id {
        print.insert("extruder_id".into(), ext.into());
    }
    Value::Object(Map::from_iter([("print".into(), Value::Object(print))])).to_string()
}

/// Parameters for `print.ams_filament_setting` (OBN §12.7).
#[derive(Debug, Clone, Default)]
pub struct AmsFilamentSetting {
    pub ams_id: u8,
    pub slot_id: u8,
    /// Optional explicit `tray_id`. When `None`, derived per Studio rules:
    /// `254` for virtual external spools (`ams_id >= 254`), else `slot_id`.
    pub tray_id: Option<u8>,
    pub tray_info_idx: String,
    pub setting_id: String,
    /// RGBA hex without `#` (e.g. `"FFFFFFFF"`).
    pub tray_color: String,
    pub nozzle_temp_min: u16,
    pub nozzle_temp_max: u16,
    pub tray_type: String,
    /// Optional multicolor RGBA list (`cols`).
    pub cols: Vec<String>,
    /// Optional color type code (`ctype`).
    pub ctype: Option<u8>,
}

/// C++ `MachineObject::command_ams_filament_settings` (`print.ams_filament_setting`).
pub fn ams_filament_setting(sequence_id: u64, setting: &AmsFilamentSetting) -> String {
    let tray_id = setting.tray_id.unwrap_or(if setting.ams_id >= 254 {
        254
    } else {
        setting.slot_id
    });
    let mut print = Map::new();
    print.insert("sequence_id".into(), sequence_id.to_string().into());
    print.insert("command".into(), "ams_filament_setting".into());
    print.insert("ams_id".into(), setting.ams_id.into());
    print.insert("slot_id".into(), setting.slot_id.into());
    print.insert("tray_id".into(), tray_id.into());
    print.insert("tray_info_idx".into(), setting.tray_info_idx.clone().into());
    print.insert("setting_id".into(), setting.setting_id.clone().into());
    print.insert("tray_color".into(), setting.tray_color.clone().into());
    print.insert("nozzle_temp_min".into(), setting.nozzle_temp_min.into());
    print.insert("nozzle_temp_max".into(), setting.nozzle_temp_max.into());
    print.insert("tray_type".into(), setting.tray_type.clone().into());
    if !setting.cols.is_empty() {
        print.insert(
            "cols".into(),
            Value::Array(setting.cols.iter().cloned().map(Value::String).collect()),
        );
    }
    if let Some(ctype) = setting.ctype {
        print.insert("ctype".into(), ctype.into());
    }
    Value::Object(Map::from_iter([("print".into(), Value::Object(print))])).to_string()
}

/// C++ `MachineObject::command_ams_user_settings` (`ams_id: -1` applies to all units).
pub fn ams_user_setting(
    sequence_id: u64,
    ams_id: i32,
    startup_read_option: bool,
    tray_read_option: bool,
    calibrate_remain_flag: bool,
) -> String {
    serde_json::json!({
        "print": {
            "sequence_id": sequence_id.to_string(),
            "command": "ams_user_setting",
            "ams_id": ams_id,
            "startup_read_option": startup_read_option,
            "tray_read_option": tray_read_option,
            "calibrate_remain_flag": calibrate_remain_flag,
        }
    })
    .to_string()
}

/// C++ `MachineObject::command_ams_refresh_rfid2` (`print.ams_get_rfid`).
pub fn ams_get_rfid(sequence_id: u64, ams_id: u8, slot_id: u8) -> String {
    serde_json::json!({
        "print": {
            "sequence_id": sequence_id.to_string(),
            "command": "ams_get_rfid",
            "ams_id": ams_id,
            "slot_id": slot_id,
        }
    })
    .to_string()
}

/// C++ `MachineObject::command_ams_control` (`param`: `"resume"`, `"reset"`, `"pause"`, `"done"`, `"abort"`).
pub fn ams_control(sequence_id: u64, param: &str) -> String {
    serde_json::json!({
        "print": {
            "sequence_id": sequence_id.to_string(),
            "command": "ams_control",
            "param": param,
        }
    })
    .to_string()
}

/// C++ `DevFilaSystemCtrl` (`print.ams_reset`).
pub fn ams_reset(sequence_id: u64) -> String {
    serde_json::json!({
        "print": {
            "sequence_id": sequence_id.to_string(),
            "command": "ams_reset",
        }
    })
    .to_string()
}

// ============================================================================
// Motion & Calibration Commands (§12.6, §12.8, §12.9, §12.10)
// ============================================================================

/// C++ `DevAxisCtrl` (`print.back_to_center` — structured MQTT homing).
pub fn back_to_center(sequence_id: u64) -> String {
    serde_json::json!({
        "print": {
            "sequence_id": sequence_id.to_string(),
            "command": "back_to_center",
        }
    })
    .to_string()
}

/// C++ `DevAxisCtrl` (`print.xyz_ctrl` — `axis`: `"X"|"Y"|"Z"`, `dir`: `-1|1`, `mode`: `0|1`).
pub fn xyz_ctrl(sequence_id: u64, axis: &str, dir: i8, mode: u8) -> String {
    serde_json::json!({
        "print": {
            "sequence_id": sequence_id.to_string(),
            "command": "xyz_ctrl",
            "axis": axis,
            "dir": dir,
            "mode": mode,
        }
    })
    .to_string()
}

/// C++ `MachineObject::command_calibration` (`option_mask` bits 0..6: xcam, bed-level,
/// vibration, motor-noise, nozzle, bed, clump-position).
pub fn calibration(sequence_id: u64, option_mask: u32) -> String {
    serde_json::json!({
        "print": {
            "sequence_id": sequence_id.to_string(),
            "command": "calibration",
            "option": option_mask,
        }
    })
    .to_string()
}

/// Query parameters for `print.extrusion_cali_get` (OBN §12.8).
#[derive(Debug, Clone, Default)]
pub struct ExtrusionCaliGet {
    pub filament_id: String,
    pub nozzle_diameter: String,
    pub extruder_id: Option<u8>,
    pub nozzle_id: Option<String>,
    pub nozzle_pos: Option<i32>,
    pub nozzle_sn: Option<String>,
}

/// C++ `MachineObject::command_get_pa_calibration` (`print.extrusion_cali_get`).
pub fn extrusion_cali_get(sequence_id: u64, req: &ExtrusionCaliGet) -> String {
    let mut print = Map::new();
    print.insert("sequence_id".into(), sequence_id.to_string().into());
    print.insert("command".into(), "extrusion_cali_get".into());
    print.insert("filament_id".into(), req.filament_id.clone().into());
    print.insert("nozzle_diameter".into(), req.nozzle_diameter.clone().into());
    if let Some(ext) = req.extruder_id {
        print.insert("extruder_id".into(), ext.into());
    }
    if let Some(nid) = &req.nozzle_id {
        print.insert("nozzle_id".into(), nid.clone().into());
    }
    if let Some(pos) = req.nozzle_pos {
        print.insert("nozzle_pos".into(), pos.into());
    }
    if let Some(sn) = &req.nozzle_sn {
        print.insert("nozzle_sn".into(), sn.clone().into());
    }
    Value::Object(Map::from_iter([("print".into(), Value::Object(print))])).to_string()
}

/// Fetch ephemeral auto-PA run output (`print.extrusion_cali_get_result`).
pub fn extrusion_cali_get_result(sequence_id: u64, nozzle_diameter: &str) -> String {
    serde_json::json!({
        "print": {
            "sequence_id": sequence_id.to_string(),
            "command": "extrusion_cali_get_result",
            "nozzle_diameter": nozzle_diameter,
        }
    })
    .to_string()
}

/// Selection parameters for `print.extrusion_cali_sel` (OBN §12.8).
#[derive(Debug, Clone, Default)]
pub struct ExtrusionCaliSel {
    pub tray_id: i32,
    pub ams_id: u8,
    pub slot_id: u8,
    /// Active profile index (`-1` selects factory default).
    pub cali_idx: i32,
    pub filament_id: String,
    pub nozzle_diameter: String,
    pub nozzle_pos: Option<i32>,
    pub nozzle_sn: Option<String>,
}

/// C++ `MachineObject::commnad_select_pa_calibration` (`print.extrusion_cali_sel`).
pub fn extrusion_cali_sel(sequence_id: u64, req: &ExtrusionCaliSel) -> String {
    let mut print = Map::new();
    print.insert("sequence_id".into(), sequence_id.to_string().into());
    print.insert("command".into(), "extrusion_cali_sel".into());
    print.insert("tray_id".into(), req.tray_id.into());
    print.insert("ams_id".into(), req.ams_id.into());
    print.insert("slot_id".into(), req.slot_id.into());
    print.insert("cali_idx".into(), req.cali_idx.into());
    print.insert("filament_id".into(), req.filament_id.clone().into());
    print.insert("nozzle_diameter".into(), req.nozzle_diameter.clone().into());
    if let Some(pos) = req.nozzle_pos {
        print.insert("nozzle_pos".into(), pos.into());
    }
    if let Some(sn) = &req.nozzle_sn {
        print.insert("nozzle_sn".into(), sn.clone().into());
    }
    Value::Object(Map::from_iter([("print".into(), Value::Object(print))])).to_string()
}

/// One profile entry in modern batch `print.extrusion_cali_set` (OBN §12.8).
#[derive(Debug, Clone, Default)]
pub struct ExtrusionCaliSetItem {
    pub tray_id: i32,
    pub extruder_id: u8,
    pub nozzle_id: String,
    pub nozzle_diameter: String,
    pub ams_id: u8,
    pub slot_id: u8,
    pub filament_id: String,
    pub setting_id: String,
    pub name: String,
    pub k_value: String,
    pub n_coef: String,
    /// Included only when `Some(idx)` with `idx >= 0`.
    pub cali_idx: Option<i32>,
    pub nozzle_pos: Option<i32>,
    pub nozzle_sn: Option<String>,
}

/// Modern batch `print.extrusion_cali_set` (`filaments[]` shape).
pub fn extrusion_cali_set(
    sequence_id: u64,
    nozzle_diameter: &str,
    filaments: &[ExtrusionCaliSetItem],
) -> String {
    let items: Vec<Value> = filaments
        .iter()
        .map(|f| {
            let mut m = Map::new();
            m.insert("tray_id".into(), f.tray_id.into());
            m.insert("extruder_id".into(), f.extruder_id.into());
            m.insert("nozzle_id".into(), f.nozzle_id.clone().into());
            m.insert("nozzle_diameter".into(), f.nozzle_diameter.clone().into());
            m.insert("ams_id".into(), f.ams_id.into());
            m.insert("slot_id".into(), f.slot_id.into());
            m.insert("filament_id".into(), f.filament_id.clone().into());
            m.insert("setting_id".into(), f.setting_id.clone().into());
            m.insert("name".into(), f.name.clone().into());
            m.insert("k_value".into(), f.k_value.clone().into());
            m.insert("n_coef".into(), f.n_coef.clone().into());
            if let Some(idx) = f.cali_idx.filter(|&i| i >= 0) {
                m.insert("cali_idx".into(), idx.into());
            }
            if let Some(pos) = f.nozzle_pos {
                m.insert("nozzle_pos".into(), pos.into());
            }
            if let Some(sn) = &f.nozzle_sn {
                m.insert("nozzle_sn".into(), sn.clone().into());
            }
            Value::Object(m)
        })
        .collect();
    serde_json::json!({
        "print": {
            "sequence_id": sequence_id.to_string(),
            "command": "extrusion_cali_set",
            "nozzle_diameter": nozzle_diameter,
            "filaments": items,
        }
    })
    .to_string()
}

/// Legacy single-tray `print.extrusion_cali_set` (firmware without `cali_version`).
pub fn extrusion_cali_set_legacy(
    sequence_id: u64,
    tray_id: i32,
    k_value: f64,
    n_coef: f64,
    temps: Option<(i32, i32, f64)>,
) -> String {
    let mut print = Map::new();
    print.insert("sequence_id".into(), sequence_id.to_string().into());
    print.insert("command".into(), "extrusion_cali_set".into());
    print.insert("tray_id".into(), tray_id.into());
    print.insert("k_value".into(), serde_json::json!(k_value));
    print.insert("n_coef".into(), serde_json::json!(n_coef));
    if let Some((bed_temp, nozzle_temp, max_vol_speed)) = temps {
        if bed_temp >= 0 && nozzle_temp >= 0 && max_vol_speed >= 0.0 {
            print.insert("bed_temp".into(), bed_temp.into());
            print.insert("nozzle_temp".into(), nozzle_temp.into());
            print.insert(
                "max_volumetric_speed".into(),
                serde_json::json!(max_vol_speed),
            );
        }
    }
    Value::Object(Map::from_iter([("print".into(), Value::Object(print))])).to_string()
}

/// Parameters for `print.extrusion_cali_del` (OBN §12.8).
#[derive(Debug, Clone, Default)]
pub struct ExtrusionCaliDel {
    pub extruder_id: u8,
    pub nozzle_id: String,
    pub filament_id: String,
    pub cali_idx: i32,
    pub nozzle_diameter: String,
    pub nozzle_pos: Option<i32>,
    pub nozzle_sn: Option<String>,
}

/// Delete a stored PA profile (`print.extrusion_cali_del`).
pub fn extrusion_cali_del(sequence_id: u64, req: &ExtrusionCaliDel) -> String {
    let mut print = Map::new();
    print.insert("sequence_id".into(), sequence_id.to_string().into());
    print.insert("command".into(), "extrusion_cali_del".into());
    print.insert("extruder_id".into(), req.extruder_id.into());
    print.insert("nozzle_id".into(), req.nozzle_id.clone().into());
    print.insert("filament_id".into(), req.filament_id.clone().into());
    print.insert("cali_idx".into(), req.cali_idx.into());
    print.insert("nozzle_diameter".into(), req.nozzle_diameter.clone().into());
    if let Some(pos) = req.nozzle_pos {
        print.insert("nozzle_pos".into(), pos.into());
    }
    if let Some(sn) = &req.nozzle_sn {
        print.insert("nozzle_sn".into(), sn.clone().into());
    }
    Value::Object(Map::from_iter([("print".into(), Value::Object(print))])).to_string()
}

/// One filament entry for `print.flowrate_cali` (OBN §12.9).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FlowrateCaliItem {
    pub tray_id: i32,
    pub bed_temp: i32,
    pub filament_id: String,
    pub setting_id: String,
    pub nozzle_temp: i32,
    pub def_flow_ratio: String,
    pub max_volumetric_speed: String,
    pub extruder_id: u8,
    pub ams_id: u8,
    pub slot_id: u8,
    #[serde(skip_serializing)]
    pub nozzle_diameter: String,
}

/// Start automatic flow-ratio calibration (`print.flowrate_cali`).
pub fn flowrate_cali(sequence_id: u64, filaments: &[FlowrateCaliItem]) -> String {
    let first_tray = filaments.first().map(|f| f.tray_id).unwrap_or(0);
    let first_dia = filaments
        .first()
        .map(|f| f.nozzle_diameter.as_str())
        .unwrap_or("0.4");
    serde_json::json!({
        "print": {
            "sequence_id": sequence_id.to_string(),
            "command": "flowrate_cali",
            "tray_id": first_tray,
            "nozzle_diameter": first_dia,
            "filaments": filaments,
        }
    })
    .to_string()
}

/// Fetch flow-ratio calibration results (`print.flowrate_get_result`).
pub fn flowrate_get_result(sequence_id: u64, nozzle_diameter: &str) -> String {
    serde_json::json!({
        "print": {
            "sequence_id": sequence_id.to_string(),
            "command": "flowrate_get_result",
            "nozzle_diameter": nozzle_diameter,
        }
    })
    .to_string()
}

// ============================================================================
// Print Options, AI / XCam, Camera, Liveview & OTA Commands (§12.10–§12.13)
// ============================================================================

/// Fields for `print.print_option` — only populated (`Some`) fields are serialized.
#[derive(Debug, Clone, Default)]
pub struct PrintOptionCmd {
    pub option: Option<i32>,
    pub auto_recovery: Option<bool>,
    pub auto_switch_filament: Option<bool>,
    pub air_print_detect: Option<bool>,
    pub nozzle_blob_detect: Option<bool>,
    pub sound_enable: Option<bool>,
    pub filament_tangle_detect: Option<bool>,
    /// `0` off, `1` inside, `2` outside.
    pub air_purification: Option<i32>,
    /// `0` off, `1` on, `2` auto.
    pub nozzle_blob_detect_v2: Option<i32>,
}

/// C++ `DevPrintOptions` (`print.print_option`).
pub fn print_option(sequence_id: u64, opts: &PrintOptionCmd) -> String {
    let mut print = Map::new();
    print.insert("sequence_id".into(), sequence_id.to_string().into());
    print.insert("command".into(), "print_option".into());
    if let Some(v) = opts.option {
        print.insert("option".into(), v.into());
    }
    if let Some(v) = opts.auto_recovery {
        print.insert("auto_recovery".into(), v.into());
    }
    if let Some(v) = opts.auto_switch_filament {
        print.insert("auto_switch_filament".into(), v.into());
    }
    if let Some(v) = opts.air_print_detect {
        print.insert("air_print_detect".into(), v.into());
    }
    if let Some(v) = opts.nozzle_blob_detect {
        print.insert("nozzle_blob_detect".into(), v.into());
    }
    if let Some(v) = opts.sound_enable {
        print.insert("sound_enable".into(), v.into());
    }
    if let Some(v) = opts.filament_tangle_detect {
        print.insert("filament_tangle_detect".into(), v.into());
    }
    if let Some(v) = opts.air_purification {
        print.insert("air_purification".into(), v.into());
    }
    if let Some(v) = opts.nozzle_blob_detect_v2 {
        print.insert("nozzle_blob_detect_v2".into(), v.into());
    }
    Value::Object(Map::from_iter([("print".into(), Value::Object(print))])).to_string()
}

/// C++ `DevPrintOptions` (`xcam.xcam_control_set`).
pub fn xcam_control_set(
    sequence_id: u64,
    module_name: &str,
    enable: bool,
    print_halt: bool,
    sensitivity: Option<&str>,
) -> String {
    let mut xcam = Map::new();
    xcam.insert("sequence_id".into(), sequence_id.to_string().into());
    xcam.insert("command".into(), "xcam_control_set".into());
    xcam.insert("module_name".into(), module_name.into());
    xcam.insert("control".into(), enable.into());
    xcam.insert("enable".into(), enable.into());
    xcam.insert("print_halt".into(), print_halt.into());
    if let Some(sens) = sensitivity {
        xcam.insert("halt_print_sensitivity".into(), sens.into());
    }
    Value::Object(Map::from_iter([("xcam".into(), Value::Object(xcam))])).to_string()
}

/// C++ `camera.ipcam_record_set` (`control`: `"enable"` / `"disable"`).
pub fn ipcam_record_set(sequence_id: u64, enable: bool) -> String {
    serde_json::json!({
        "camera": {
            "sequence_id": sequence_id.to_string(),
            "command": "ipcam_record_set",
            "control": if enable { "enable" } else { "disable" },
        }
    })
    .to_string()
}

/// C++ `camera.ipcam_timelapse` (`control`: `"enable"` / `"disable"`).
pub fn ipcam_timelapse(sequence_id: u64, enable: bool) -> String {
    serde_json::json!({
        "camera": {
            "sequence_id": sequence_id.to_string(),
            "command": "ipcam_timelapse",
            "control": if enable { "enable" } else { "disable" },
        }
    })
    .to_string()
}

/// C++ `camera.ipcam_resolution_set` (e.g. `"1080p"`, `"720p"`).
pub fn ipcam_resolution_set(sequence_id: u64, resolution: &str) -> String {
    serde_json::json!({
        "camera": {
            "sequence_id": sequence_id.to_string(),
            "command": "ipcam_resolution_set",
            "resolution": resolution,
        }
    })
    .to_string()
}

/// C++ `MachineObject::command_ipcam_check_timelapse_storage` (`camera.ipcam_get_media_info`).
pub fn ipcam_get_media_info(sequence_id: u64, storage: &str, total_layer: u32) -> String {
    serde_json::json!({
        "camera": {
            "sequence_id": sequence_id.to_string(),
            "command": "ipcam_get_media_info",
            "sub_command": "is_timelapse_storage_enough",
            "storage": storage,
            "total_layer": total_layer,
        }
    })
    .to_string()
}

/// C++ `camera.ipcam_cap_pic_set` (`control`: `"enable"` / `"disable"`).
pub fn ipcam_cap_pic_set(sequence_id: u64, enable: bool) -> String {
    serde_json::json!({
        "camera": {
            "sequence_id": sequence_id.to_string(),
            "command": "ipcam_cap_pic_set",
            "control": if enable { "enable" } else { "disable" },
        }
    })
    .to_string()
}

/// `liveview.prepare` command (OBN §10.3). When `encrypted` is true, emits `ttcode_enc`
/// (ciphertext) without cleartext `ttcode`; otherwise emits cleartext `ttcode`.
pub fn liveview_prepare(
    sequence_id: u64,
    authkey: &str,
    passwd: &str,
    region: &str,
    ttcode: &str,
    encrypted: bool,
) -> String {
    let mut lv = Map::new();
    lv.insert("sequence_id".into(), sequence_id.to_string().into());
    lv.insert("command".into(), "prepare".into());
    lv.insert("authkey".into(), authkey.into());
    lv.insert("passwd".into(), passwd.into());
    lv.insert("region".into(), region.into());
    if encrypted {
        lv.insert("ttcode_enc".into(), ttcode.into());
    } else {
        lv.insert("ttcode".into(), ttcode.into());
    }
    Value::Object(Map::from_iter([("liveview".into(), Value::Object(lv))])).to_string()
}

/// Query firmware upgrade history (`upgrade.get_history`).
pub fn upgrade_get_history(sequence_id: u64) -> String {
    serde_json::json!({
        "upgrade": {
            "sequence_id": sequence_id.to_string(),
            "command": "get_history",
        }
    })
    .to_string()
}

/// C++ `DevUpgrade::CtrlUpgradeConfirm` (`upgrade.upgrade_confirm`).
pub fn upgrade_confirm(sequence_id: u64) -> String {
    serde_json::json!({
        "upgrade": {
            "sequence_id": sequence_id.to_string(),
            "command": "upgrade_confirm",
            "src_id": 1,
        }
    })
    .to_string()
}

/// C++ `DevUpgrade::CtrlUpgradeConsistencyConfirm` (`upgrade.consistency_confirm`).
pub fn upgrade_consistency_confirm(sequence_id: u64) -> String {
    serde_json::json!({
        "upgrade": {
            "sequence_id": sequence_id.to_string(),
            "command": "consistency_confirm",
            "src_id": 1,
        }
    })
    .to_string()
}

/// C++ `DevUpgrade::CtrlUpgradeFirmware` (`upgrade.start`).
pub fn upgrade_start(sequence_id: u64, url: &str, module: &str, version: &str) -> String {
    serde_json::json!({
        "upgrade": {
            "sequence_id": sequence_id.to_string(),
            "command": "start",
            "url": url,
            "module": module,
            "version": version,
            "src_id": 1,
        }
    })
    .to_string()
}

/// C++ `DevNozzleRackCtrl` (`upgrade.wtm_upgrade`: `module` = `"wtm"`, `"wtm/<rack-id>"`, `"wtm_all"`).
pub fn upgrade_wtm(sequence_id: u64, module: &str) -> String {
    serde_json::json!({
        "upgrade": {
            "sequence_id": sequence_id.to_string(),
            "command": "wtm_upgrade",
            "module": module,
            "src_id": 1,
        }
    })
    .to_string()
}

// ============================================================================
// HMS & Job Dismiss Commands (§12.3)
// ============================================================================

/// C++ `MachineObject::command_hms_resume`.
pub fn hms_resume(sequence_id: u64, err: &str, job_id: &str) -> String {
    hms_dismiss(sequence_id, "resume", err, job_id)
}

/// C++ `MachineObject::command_hms_ignore`.
pub fn hms_ignore(sequence_id: u64, err: &str, job_id: &str) -> String {
    hms_dismiss(sequence_id, "ignore", err, job_id)
}

/// C++ `MachineObject::command_hms_stop`.
pub fn hms_stop(sequence_id: u64, err: &str, job_id: &str) -> String {
    hms_dismiss(sequence_id, "stop", err, job_id)
}

fn hms_dismiss(sequence_id: u64, command: &str, err: &str, job_id: &str) -> String {
    serde_json::json!({
        "print": {
            "command": command,
            "err": err,
            "param": "reserve",
            "job_id": job_id,
            "sequence_id": sequence_id.to_string(),
        }
    })
    .to_string()
}

/// C++ `MachineObject::command_clean_print_error` (`print.clean_print_error`).
pub fn clean_print_error(sequence_id: u64, subtask_id: &str, print_error: u32) -> String {
    serde_json::json!({
        "print": {
            "sequence_id": sequence_id.to_string(),
            "command": "clean_print_error",
            "subtask_id": subtask_id,
            "print_error": print_error,
        }
    })
    .to_string()
}

/// C++ `MachineObject::command_hms_idle_ignore` (`print.idle_ignore`).
pub fn hms_idle_ignore(sequence_id: u64, err: &str, ignore_type: i32) -> String {
    serde_json::json!({
        "print": {
            "sequence_id": sequence_id.to_string(),
            "command": "idle_ignore",
            "err": err,
            "type": ignore_type,
        }
    })
    .to_string()
}

/// C++ `MachineObject::command_stop_buzzer` (`print.buzzer_ctrl`, `mode: 0` stops buzzer).
pub fn buzzer_ctrl(sequence_id: u64, mode: i32) -> String {
    serde_json::json!({
        "print": {
            "sequence_id": sequence_id.to_string(),
            "command": "buzzer_ctrl",
            "mode": mode,
        }
    })
    .to_string()
}

/// C++ `MachineObject::command_purification_disable` (`print.close_air_filt`).
pub fn close_air_filt(sequence_id: u64) -> String {
    serde_json::json!({
        "print": {
            "sequence_id": sequence_id.to_string(),
            "command": "close_air_filt",
        }
    })
    .to_string()
}

/// C++ `MachineObject::command_task_partskip`.
pub fn skip_objects(sequence_id: u64, obj_list: &[u32]) -> String {
    serde_json::json!({
        "print": {
            "command": "skip_objects",
            "obj_list": obj_list,
            "sequence_id": sequence_id.to_string(),
        }
    })
    .to_string()
}

/// Studio `DevAms::DryCtrlMode`.
pub const AMS_DRY_MODE_OFF: i32 = 0;
pub const AMS_DRY_MODE_ON_TIME: i32 = 1;
pub const AMS_DRY_MODE_ON_HUMIDITY: i32 = 2;

/// Studio `DevFilaSystem::CtrlAmsStartDryingHour` / `CtrlAmsStopDrying`.
#[allow(clippy::too_many_arguments)]
pub fn ams_filament_drying(
    sequence_id: u64,
    ams_id: u8,
    mode: i32,
    filament: &str,
    temp_c: u16,
    duration_h: u16,
    rotate_tray: bool,
    cooling_temp: u16,
) -> String {
    serde_json::json!({
        "print": {
            "command": "ams_filament_drying",
            "sequence_id": sequence_id.to_string(),
            "ams_id": ams_id,
            "mode": mode,
            "filament": filament,
            "temp": temp_c,
            "duration": duration_h,
            "humidity": 0,
            "rotate_tray": rotate_tray,
            "cooling_temp": cooling_temp,
            "close_power_conflict": false,
        }
    })
    .to_string()
}

/// Studio `MachineObject::command_ams_drying_stop`.
pub fn auto_stop_ams_dry(sequence_id: u64) -> String {
    serde_json::json!({
        "print": {
            "command": "auto_stop_ams_dry",
            "sequence_id": sequence_id.to_string(),
        }
    })
    .to_string()
}

/// Studio `DevNozzleRack::CtrlRackPosGoHome` / `CtrlRackPosMove` (`action` 0/1/2).
pub fn nozzle_holder_ctrl(sequence_id: u64, action: u8) -> String {
    serde_json::json!({
        "print": {
            "command": "nozzle_holder_ctrl",
            "sequence_id": sequence_id.to_string(),
            "action": action,
        }
    })
    .to_string()
}

/// Studio `DevNozzleRack::CrtlRackReadNozzle` (`id` = slot+16 or `0xff`).
pub fn holder_nozzle_refresh(sequence_id: u64, id: u32) -> String {
    serde_json::json!({
        "print": {
            "command": "holder_nozzle_refresh",
            "sequence_id": sequence_id.to_string(),
            "id": id,
        }
    })
    .to_string()
}

/// Studio `DevNozzleRack::CtrlRackConfirmNozzle` / `CtrlRackConfirmAll`.
pub fn nozzle_info_confirm(sequence_id: u64, id: u32) -> String {
    serde_json::json!({
        "print": {
            "command": "nozzle_info_confirm",
            "sequence_id": sequence_id.to_string(),
            "id": id,
        }
    })
    .to_string()
}

// ============================================================================
// `project_file` Builders (Compat + Extended H2C / Multi-AMS / BRTC)
// ============================================================================

/// Calibration flags on MQTT `project_file`. Defaults are all false (cube-safe LAN).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ProjectFileOpts {
    pub bed_leveling: bool,
    pub flow_cali: bool,
    pub vibration_cali: bool,
    pub layer_inspect: bool,
    pub timelapse: bool,
}

/// Multi-AMS mapping entry for `project_file.ams_mapping2` (`255/255` = external spool).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct AmsMapping2Entry {
    pub ams_id: u8,
    pub slot_id: u8,
}

/// Extended `print.project_file` builder parameters (OBN §8.8.1).
///
/// Supports `ams_mapping2`, `nozzle_mapping` (multi-extruder / H2C), `bed_type`,
/// `cfg` bitmask (`bit 0 = ext_change_assist`, `bit 2 = timelapse_use_internal`),
/// `extrude_cali_flag`, `extrude_cali_manual_mode` (omitted when `None` or `< 0`),
/// and all URL schemes (`ftp://`, `brtc://emmc/`, `file:///`, `https://`).
#[derive(Debug, Clone)]
pub struct ProjectFileParams {
    pub filename: String,
    pub subtask_name: String,
    pub plate: u32,
    pub url: String,
    pub md5: String,
    pub project_id: String,
    pub profile_id: String,
    pub task_id: String,
    pub subtask_id: String,
    pub bed_type: String,
    pub opts: ProjectFileOpts,
    /// When `None`, derived as `!ams_mapping.is_empty() || !ams_mapping2.is_empty()`.
    pub use_ams: Option<bool>,
    pub ams_mapping: Vec<i32>,
    pub ams_mapping2: Vec<AmsMapping2Entry>,
    /// Multi-extruder nozzle mapping (omitted entirely on single-nozzle printers when `None`).
    pub nozzle_mapping: Option<Vec<i32>>,
    pub auto_bed_leveling: u8,
    pub nozzle_offset_cali: u8,
    /// PA cali flag enum (`0` = off, `1` = requested, `2` = auto).
    pub extrude_cali_flag: u8,
    /// PA manual mode (`0` = auto, `1` = manual); omitted when `None` or `< 0`.
    pub extrude_cali_manual_mode: Option<i32>,
    /// `cfg` bit 0 (`0x1`): external-spool change assist.
    pub ext_change_assist: bool,
    /// `cfg` bit 2 (`0x4`): store timelapse on internal storage.
    pub timelapse_use_internal: bool,
    /// Explicit `cfg` bitmask override (takes precedence over the two booleans above).
    pub cfg_override: Option<u32>,
    /// Optional `slicer_uid` (emitted only when `Some` and non-empty).
    pub slicer_uid: Option<String>,
}

impl Default for ProjectFileParams {
    fn default() -> Self {
        Self {
            filename: String::new(),
            subtask_name: String::new(),
            plate: 1,
            url: String::new(),
            md5: "from_sd_card".to_string(),
            project_id: "0".to_string(),
            profile_id: "0".to_string(),
            task_id: "0".to_string(),
            subtask_id: "0".to_string(),
            bed_type: "auto".to_string(),
            opts: ProjectFileOpts::default(),
            use_ams: None,
            ams_mapping: Vec::new(),
            ams_mapping2: Vec::new(),
            nozzle_mapping: None,
            auto_bed_leveling: 0,
            nozzle_offset_cali: 2,
            extrude_cali_flag: 0,
            extrude_cali_manual_mode: None,
            ext_change_assist: false,
            timelapse_use_internal: false,
            cfg_override: None,
            slicer_uid: None,
        }
    }
}

impl ProjectFileParams {
    /// LAN FTPS print (`url = "ftp://{filename}"`).
    pub fn lan_ftp(
        filename: impl Into<String>,
        subtask_name: impl Into<String>,
        plate: u32,
    ) -> Self {
        let filename = filename.into();
        let url = format!("ftp://{filename}");
        Self {
            filename,
            subtask_name: subtask_name.into(),
            plate,
            url,
            ..Default::default()
        }
    }

    /// LAN `:6000` BRTC eMMC/cache print (`url = "brtc://emmc/{filename}"`).
    pub fn lan_brtc(
        filename: impl Into<String>,
        subtask_name: impl Into<String>,
        plate: u32,
    ) -> Self {
        let filename = filename.into();
        let url = format!("brtc://emmc/{filename}");
        Self {
            filename,
            subtask_name: subtask_name.into(),
            plate,
            url,
            ..Default::default()
        }
    }

    /// Print an existing file on SD/USB storage (`url = "file:///{path}"`).
    pub fn sdcard_file(
        remote_path: impl AsRef<str>,
        filename: impl Into<String>,
        subtask_name: impl Into<String>,
        plate: u32,
    ) -> Self {
        let path = remote_path.as_ref().trim_start_matches('/');
        let url = format!("file:///{path}");
        Self {
            filename: filename.into(),
            subtask_name: subtask_name.into(),
            plate,
            url,
            ..Default::default()
        }
    }

    /// Compute the decimal `cfg` bitmask string (`0x1` ext_change_assist, `0x4` timelapse_use_internal).
    pub fn cfg_bits(&self) -> u32 {
        if let Some(v) = self.cfg_override {
            return v;
        }
        u32::from(self.ext_change_assist) | (u32::from(self.timelapse_use_internal) << 2)
    }
}

/// Build an extended `print.project_file` JSON payload.
pub fn project_file_extended(sequence_id: u64, params: &ProjectFileParams) -> String {
    let use_ams = params
        .use_ams
        .unwrap_or(!params.ams_mapping.is_empty() || !params.ams_mapping2.is_empty());
    let mut print = Map::new();
    print.insert("sequence_id".into(), sequence_id.to_string().into());
    print.insert("command".into(), "project_file".into());
    print.insert(
        "param".into(),
        format!("Metadata/plate_{}.gcode", params.plate).into(),
    );
    print.insert("project_id".into(), params.project_id.clone().into());
    print.insert("profile_id".into(), params.profile_id.clone().into());
    print.insert("task_id".into(), params.task_id.clone().into());
    print.insert("subtask_id".into(), params.subtask_id.clone().into());
    print.insert("subtask_name".into(), params.subtask_name.clone().into());
    print.insert("file".into(), params.filename.clone().into());
    print.insert("url".into(), params.url.clone().into());
    print.insert("md5".into(), params.md5.clone().into());
    print.insert("bed_type".into(), params.bed_type.clone().into());
    print.insert("bed_leveling".into(), params.opts.bed_leveling.into());
    print.insert("flow_cali".into(), params.opts.flow_cali.into());
    print.insert("vibration_cali".into(), params.opts.vibration_cali.into());
    print.insert("layer_inspect".into(), params.opts.layer_inspect.into());
    print.insert("timelapse".into(), params.opts.timelapse.into());
    print.insert("use_ams".into(), use_ams.into());
    print.insert(
        "ams_mapping".into(),
        serde_json::to_value(&params.ams_mapping).unwrap_or_else(|_| Value::Array(Vec::new())),
    );
    print.insert(
        "ams_mapping2".into(),
        serde_json::to_value(&params.ams_mapping2).unwrap_or_else(|_| Value::Array(Vec::new())),
    );
    if let Some(nm) = &params.nozzle_mapping {
        print.insert(
            "nozzle_mapping".into(),
            serde_json::to_value(nm).unwrap_or_else(|_| Value::Array(Vec::new())),
        );
    }
    print.insert("auto_bed_leveling".into(), params.auto_bed_leveling.into());
    print.insert("cfg".into(), params.cfg_bits().to_string().into());
    print.insert("extrude_cali_flag".into(), params.extrude_cali_flag.into());
    if let Some(mode) = params.extrude_cali_manual_mode.filter(|&m| m >= 0) {
        print.insert("extrude_cali_manual_mode".into(), mode.into());
    }
    print.insert(
        "nozzle_offset_cali".into(),
        params.nozzle_offset_cali.into(),
    );
    if let Some(uid) = params.slicer_uid.as_deref().filter(|s| !s.is_empty()) {
        print.insert("slicer_uid".into(), uid.into());
    }
    Value::Object(Map::from_iter([("print".into(), Value::Object(print))])).to_string()
}

/// LAN `project_file` after an FTPS upload. Developer Mode requires cleartext `url`;
/// secured firmware (`fun` bit 29) gets `url_enc` in [`crate::signing::maybe_sign_ex`].
pub fn project_file(sequence_id: u64, filename: &str, subtask_name: &str, plate: u32) -> String {
    project_file_with_ams(sequence_id, filename, subtask_name, plate, &[])
}

pub fn project_file_with_ams(
    sequence_id: u64,
    filename: &str,
    subtask_name: &str,
    plate: u32,
    ams_mapping: &[i32],
) -> String {
    project_file_with_ams_opts(
        sequence_id,
        filename,
        subtask_name,
        plate,
        ams_mapping,
        ProjectFileOpts::default(),
    )
}

pub fn project_file_with_ams_opts(
    sequence_id: u64,
    filename: &str,
    subtask_name: &str,
    plate: u32,
    ams_mapping: &[i32],
    opts: ProjectFileOpts,
) -> String {
    project_file_body(
        sequence_id,
        filename,
        subtask_name,
        plate,
        &format!("ftp://{filename}"),
        "from_sd_card",
        ams_mapping,
        opts,
    )
}

/// Cloud `project_file` after an HTTPS upload (`url` is `https://…`, not `ftp://`).
pub fn project_file_cloud(
    sequence_id: u64,
    filename: &str,
    subtask_name: &str,
    plate: u32,
    url: &str,
    md5: &str,
    ams_mapping: &[i32],
) -> String {
    project_file_cloud_opts(
        sequence_id,
        filename,
        subtask_name,
        plate,
        url,
        md5,
        ams_mapping,
        ProjectFileOpts::default(),
    )
}

#[allow(clippy::too_many_arguments)]
pub fn project_file_cloud_opts(
    sequence_id: u64,
    filename: &str,
    subtask_name: &str,
    plate: u32,
    url: &str,
    md5: &str,
    ams_mapping: &[i32],
    opts: ProjectFileOpts,
) -> String {
    project_file_body(
        sequence_id,
        filename,
        subtask_name,
        plate,
        url,
        md5,
        ams_mapping,
        opts,
    )
}

#[allow(clippy::too_many_arguments)]
fn project_file_body(
    sequence_id: u64,
    filename: &str,
    subtask_name: &str,
    plate: u32,
    url: &str,
    md5: &str,
    ams_mapping: &[i32],
    opts: ProjectFileOpts,
) -> String {
    serde_json::json!({
        "print": {
            "sequence_id": sequence_id.to_string(),
            "command": "project_file",
            "param": format!("Metadata/plate_{plate}.gcode"),
            "project_id": "0",
            "profile_id": "0",
            "task_id": "0",
            "subtask_id": "0",
            "subtask_name": subtask_name,
            "file": filename,
            "url": url,
            "md5": md5,
            "bed_type": "auto",
            "bed_leveling": opts.bed_leveling,
            "flow_cali": opts.flow_cali,
            "vibration_cali": opts.vibration_cali,
            "layer_inspect": opts.layer_inspect,
            "timelapse": opts.timelapse,
            "use_ams": !ams_mapping.is_empty(),
            "ams_mapping": ams_mapping,
            "auto_bed_leveling": 0,
            "cfg": "0",
            "extrude_cali_flag": 0,
            "nozzle_offset_cali": 2
        }
    })
    .to_string()
}

// ============================================================================
// Security / Capability Bit Helpers
// ============================================================================

pub fn parse_fun(v: &Value) -> u64 {
    if let Some(n) = v.as_u64() {
        return n;
    }
    if let Some(s) = v.as_str() {
        let s = s.trim();
        let hex = s.trim_start_matches("0x").trim_start_matches("0X");
        // For variable-length hex strings (like `fun2` > 16 hex chars), take the low 16 hex digits.
        let low = if hex.len() > 16 {
            &hex[hex.len() - 16..]
        } else {
            hex
        };
        if let Ok(n) = u64::from_str_radix(low, 16) {
            return n;
        }
        if let Ok(n) = s.parse::<u64>() {
            return n;
        }
    }
    0
}

pub fn developer_mode_from_fun(fun: u64) -> bool {
    (fun & (1u64 << FUN_BIT_SECURED)) == 0
}

/// Unpack a Bambu NP packed temperature word (`lo16` = actual °C, `hi16` = target °C).
/// Matches `DevChamber::ParseChamberV2_0`, `DevBed::ParseV2_0`, and `ExtderSystemParser::ParseV2_0`.
pub fn unpack_packed_temp(raw: u32) -> (f32, f32) {
    let actual = (raw & 0xFFFF) as f32;
    let target = ((raw >> 16) & 0xFFFF) as f32;
    (actual, target)
}

/// Decode a little-endian IPv4 integer (`print.net.info[].ip`) into dotted quad.
pub fn ipv4_from_le_u32(raw: u32) -> String {
    format!(
        "{}.{}.{}.{}",
        raw & 0xFF,
        (raw >> 8) & 0xFF,
        (raw >> 16) & 0xFF,
        (raw >> 24) & 0xFF
    )
}

pub fn app_cert_install(sequence_id: u64, app_cert_pem: &str, crl_pem: &str) -> String {
    serde_json::json!({
        "security": {
            "command": "app_cert_install",
            "sequence_id": sequence_id.to_string(),
            "app_cert": app_cert_pem,
            "crl": crl_pem
        }
    })
    .to_string()
}

pub fn parse_printer_cert(payload: &str) -> Option<String> {
    let v: Value = serde_json::from_str(payload).ok()?;
    let sec = v.get("security")?;
    let cert = sec.get("printer_cert")?.as_str()?;
    if cert.contains("BEGIN CERTIFICATE") {
        Some(cert.to_string())
    } else {
        None
    }
}

// ============================================================================
// `push_status` Parsing & Incremental Diff Merge (`msg: 0` / `msg: 1`)
// ============================================================================

/// Parse a `print.push_status` JSON string into a fresh `MachineState`.
pub fn parse_push_status(payload: &str) -> Option<MachineState> {
    let v: Value = serde_json::from_str(payload).ok()?;
    let mut state = MachineState::default();
    if merge_push_status(&mut state, &v) {
        Some(state)
    } else {
        None
    }
}

/// Merge a `print.push_status` JSON string incrementally into `state`.
pub fn merge_push_status_str(state: &mut MachineState, payload: &str) -> bool {
    let Ok(v) = serde_json::from_str::<Value>(payload) else {
        return false;
    };
    merge_push_status(state, &v)
}

/// Merge a `print.push_status` (full `msg: 0` or incremental diff `msg: 1`) JSON value
/// into `state`, updating **only** fields present in the payload without zeroing absent fields.
///
/// Returns `true` if the payload was a `push_status` (or command-less status object) and was applied.
pub fn merge_push_status(state: &mut MachineState, payload: &Value) -> bool {
    let print = payload.get("print").unwrap_or(payload);
    if !print.is_object() {
        return false;
    }
    let command = print.get("command").and_then(Value::as_str);
    if command.is_some() && command != Some("push_status") {
        return false;
    }

    let is_full_snapshot = print.get("msg").and_then(Value::as_i64) == Some(0);
    state.online = true;

    if let Some(serial) = textish(print, "dev_id").or_else(|| textish(payload, "dev_id")) {
        state.serial = serial;
    }
    if let Some(dev_name) = textish(print, "dev_name").or_else(|| textish(payload, "dev_name")) {
        if !dev_name.is_empty() {
            state.name = dev_name;
        }
    }
    if let Some(subtask) = textish(print, "subtask_name") {
        state.subtask_name = subtask;
    }
    if let Some(s_obj) = print.get("s_obj").and_then(Value::as_array) {
        state.skipped_objects = s_obj
            .iter()
            .filter_map(|v| {
                v.as_u64()
                    .map(|n| n as u32)
                    .or_else(|| v.as_str().and_then(|s| s.trim().parse::<u32>().ok()))
            })
            .collect();
    }
    if let Some(plate_idx) = optional_u32(print, "plate_idx") {
        if plate_idx > 0 {
            state.plate_idx = Some(plate_idx);
        }
    }
    if let Some(mapping) = print.get("mapping").and_then(Value::as_array) {
        state.print_job_filament_mapping = mapping
            .iter()
            .filter_map(|v| {
                v.as_u64()
                    .map(|n| n as u16)
                    .or_else(|| v.as_str().and_then(|s| s.trim().parse::<u16>().ok()))
            })
            .collect();
    }

    // Legacy flat temperatures (keep fractional precision when present)
    let has_flat_nozzle = print.get("nozzle_temper").is_some();
    let has_flat_nozzle_target = print.get("nozzle_target_temper").is_some();
    let has_flat_bed = print.get("bed_temper").is_some();
    let has_flat_bed_target = print.get("bed_target_temper").is_some();

    if let Some(t) = optional_f32(print, "nozzle_temper") {
        state.nozzle_temp_c = t;
    }
    if let Some(t) = optional_f32(print, "nozzle_target_temper") {
        state.nozzle_target_c = t;
    }
    if let Some(t) = optional_f32(print, "bed_temper") {
        state.bed_temp_c = t;
    }
    if let Some(t) = optional_f32(print, "bed_target_temper") {
        state.bed_target_c = t;
    }
    if let Some(t) = optional_f32(print, "chamber_temper") {
        state.chamber_temp_c = t;
    }
    if let Some(t) = optional_f32(print, "ctt") {
        state.chamber_target_c = t;
    }

    // Fans
    if let Some(v) = optional_u32(print, "cooling_fan_speed") {
        state.cooling_fan = v as u8;
    }
    if let Some(v) = optional_u32(print, "big_fan1_speed") {
        state.aux_fan = v as u8;
    }
    if let Some(v) = optional_u32(print, "big_fan2_speed") {
        state.chamber_fan = v as u8;
    }
    if let Some(v) = optional_u32(print, "heatbreak_fan_speed") {
        state.heatbreak_fan = v as u8;
    }
    if print.get("cooling_fan_speed").is_none()
        && print.get("big_fan1_speed").is_none()
        && print.get("big_fan2_speed").is_none()
    {
        if let Some(gear) = optional_u32(print, "fan_gear") {
            state.cooling_fan = (gear & 0xFF) as u8;
            state.aux_fan = ((gear >> 8) & 0xFF) as u8;
            state.chamber_fan = ((gear >> 16) & 0xFF) as u8;
        }
    }

    // Job / progress / misc
    if let Some(v) = optional_u32(print, "spd_lvl") {
        state.spd_lvl = v as u8;
    }
    if let Some(v) = optional_u32(print, "spd_mag") {
        state.spd_mag = v as u16;
    }
    if let Some(v) = optional_u32(print, "print_error") {
        state.print_error = v;
    }
    if let Some(s) = textish(print, "mc_print_stage") {
        state.mc_print_stage = s;
    }
    if let Some(s) = textish(print, "gcode_file") {
        state.gcode_file = s;
    }
    if let Some(s) = textish(print, "job_id") {
        state.job_id = s;
    }
    if let Some(s) = textish(print, "subtask_id") {
        state.subtask_id = s;
    }
    if let Some(s) = textish(print, "task_id") {
        state.task_id = s;
    }
    if let Some(s) = textish(print, "fail_reason") {
        state.fail_reason = s;
    }
    if let Some(s) = textish(print, "nozzle_diameter") {
        state.nozzle_diameter = s;
    }
    if let Some(s) = textish(print, "nozzle_type") {
        state.nozzle_type = s;
    }
    if let Some(v) = optional_u32(print, "mc_percent") {
        state.mc_percent = v as u8;
    }
    if let Some(v) = optional_u32(print, "layer_num") {
        state.layer_num = v;
    }
    if let Some(v) = optional_u32(print, "total_layer_num") {
        state.total_layer_num = v;
    }
    if let Some(v) = optional_u32(print, "mc_remaining_time") {
        state.mc_remaining_time_min = v;
    }
    if let Some(s) = textish(print, "gcode_state") {
        state.gcode_state = s;
    }
    if let Some(s) = textish(print, "wifi_signal") {
        state.wifi_signal = s;
    }

    // Capability & NP status bitfields (`fun`, `fun2`, `cfg`, `aux`, `stat`, `flag3`, `home_flag`)
    if let Some(fun_val) = print.get("fun") {
        state.fun = parse_fun(fun_val);
        state.developer_mode = developer_mode_from_fun(state.fun);
    }
    if let Some(fun2_val) = print.get("fun2") {
        state.fun2 = parse_fun(fun2_val);
        if let Some(s) = fun2_val.as_str() {
            state.fun2_hex = s.trim().to_string();
        } else {
            state.fun2_hex = format!("{:X}", state.fun2);
        }
    }
    if let Some(cfg_val) = print.get("cfg") {
        state.cfg = parse_fun(cfg_val);
        if state.cfg_bit(2) {
            state.upgrade_state.force_upgrade = true;
        }
        if state.cfg_bit(42) {
            state.ipcam.liveview_preview = true;
        }
    }
    if let Some(aux_val) = print.get("aux") {
        state.aux = parse_fun(aux_val);
        if state.aux_bit(29) {
            state.fila_switch.installed = true;
        }
    }
    if let Some(stat_val) = print.get("stat") {
        state.stat = parse_fun(stat_val);
    }
    if print.get("cfg").is_some()
        && print.get("fun").is_some()
        && print.get("aux").is_some()
        && print.get("stat").is_some()
    {
        state.is_np = true;
    }
    if let Some(v) = optional_u32(print, "flag3") {
        state.flag3 = v;
    }
    if let Some(v) = optional_u32(print, "home_flag") {
        state.home_flag = v;
        state.print_options.parsed = true;
        state.print_options.auto_recovery = (v & (1 << 4)) != 0;
        state.print_options.auto_switch_filament = (v & (1 << 10)) != 0;
        state.print_options.sound_enable = (v & (1 << 17)) != 0;
        state.print_options.filament_tangle_detect = (v & (1 << 20)) != 0;
        state.print_options.nozzle_blob_detect = (v & (1 << 24)) != 0;
    }
    if let Some(b) = print.get("auto_recovery").and_then(Value::as_bool) {
        state.print_options.parsed = true;
        state.print_options.auto_recovery = b;
    }
    if let Some(b) = print.get("auto_switch_filament").and_then(Value::as_bool) {
        state.print_options.parsed = true;
        state.print_options.auto_switch_filament = b;
    }
    if let Some(b) = print.get("sound_enable").and_then(Value::as_bool) {
        state.print_options.parsed = true;
        state.print_options.sound_enable = b;
    }
    if let Some(b) = print.get("filament_tangle_detect").and_then(Value::as_bool) {
        state.print_options.parsed = true;
        state.print_options.filament_tangle_detect = b;
    }
    if let Some(b) = print.get("nozzle_blob_detect").and_then(Value::as_bool) {
        state.print_options.parsed = true;
        state.print_options.nozzle_blob_detect = b;
    }
    if let Some(b) = print.get("air_print_detect").and_then(Value::as_bool) {
        state.print_options.parsed = true;
        state.print_options.air_print_detect = b;
    }
    if let Some(v) = optional_i32(print, "cali_version") {
        state.cali_version = Some(v);
    }

    // Lights
    if let Some(lights) = print.get("lights_report") {
        let (bar1, bar2) = chamber_lights_from_report(Some(lights));
        match (bar1, bar2) {
            (Some(b1), Some(b2)) => {
                state.chamber_light_on = b1;
                state.chamber_light2_on = b2;
            }
            (Some(b1), None) => {
                state.chamber_light_on = b1;
            }
            (None, Some(b2)) => {
                state.chamber_light2_on = b2;
                state.chamber_light_on = b2;
            }
            (None, None) => {
                state.chamber_light_on = chamber_light_from_report(Some(lights));
            }
        }
    } else if state.is_np && print.get("cfg").is_some() {
        state.chamber_light_on = state.cfg_bit(7);
    }

    // HMS
    if let Some(hms) = print.get("hms") {
        state.hms = parse_hms_items(Some(hms));
    }

    // `print.device` hardware tree (H2C / NP: ctc, bed, extruder, nozzle, holder, airduct, fila_switch, plate, ext_tool)
    if let Some(device) = print.get("device") {
        merge_device_tree(
            state,
            device,
            is_full_snapshot,
            has_flat_nozzle,
            has_flat_nozzle_target,
            has_flat_bed,
            has_flat_bed_target,
        );
    }

    // Camera / AI / Upgrade telemetry
    if let Some(ipcam) = print.get("ipcam") {
        merge_ipcam(&mut state.ipcam, ipcam);
    }
    if let Some(status) = textish(print, "xcam_status") {
        state.xcam.xcam_status = status;
    }
    if let Some(xcam) = print.get("xcam") {
        merge_xcam(&mut state.xcam, xcam);
        if state.xcam.cfg_present {
            let v = state.xcam.cfg;
            state.print_options.parsed = true;
            state.print_options.purge_chute_pileup_detect = state.xcam.purge_chute_pileup_detector;
            state.print_options.nozzle_blob_detect = state.xcam.nozzle_clumping_detector;
            state.print_options.air_print_detect = state.xcam.air_printing_detector;
            state.print_options.buildplate_align = (v & (1 << 20)) != 0;
            state.print_options.fod_check = (v & (1 << 21)) != 0;
            state.print_options.displacement_detect = (v & (1 << 22)) != 0;
        }
    }
    if let Some(force) = print.get("force_upgrade").and_then(Value::as_bool) {
        state.upgrade_state.force_upgrade = force;
    }
    if let Some(upgrade) = print.get("upgrade_state") {
        merge_upgrade_state(&mut state.upgrade_state, upgrade);
    }

    // LAN IP extraction from `print.net.info[].ip` (LE int) or `ipcam.rtsp_url`
    if let Some(ip) = extract_lan_ip(print) {
        state.lan_ip = ip;
    }

    true
}

fn merge_device_tree(
    state: &mut MachineState,
    device: &Value,
    is_full_snapshot: bool,
    has_flat_nozzle: bool,
    has_flat_nozzle_target: bool,
    has_flat_bed: bool,
    has_flat_bed_target: bool,
) {
    // 1. Chamber CTC (`device.ctc.info.temp`: lo16 = actual °C, hi16 = target °C)
    if let Some(ctc) = device.get("ctc") {
        if let Some(st) = optional_u32(ctc, "state") {
            state.chamber_ctc_state = (st & 0xF) as u8;
        }
        if let Some(raw_temp) = ctc.get("info").and_then(|i| optional_u32(i, "temp")) {
            let (actual, target) = unpack_packed_temp(raw_temp);
            state.chamber_temp_c = actual;
            state.chamber_target_c = target;
        }
    }

    // 2. Bed fallback (`device.bed.info.temp` or `device.bed_temp`)
    if let Some(bed) = device.get("bed") {
        if let Some(st) = optional_i32(bed, "state") {
            state.bed_state = st;
        }
        if let Some(raw_temp) = bed.get("info").and_then(|i| optional_u32(i, "temp")) {
            let (actual, target) = unpack_packed_temp(raw_temp);
            if !has_flat_bed {
                state.bed_temp_c = actual;
            }
            if !has_flat_bed_target {
                state.bed_target_c = target;
            }
        }
    }
    if let Some(raw_temp) = optional_u32(device, "bed_temp") {
        let (actual, target) = unpack_packed_temp(raw_temp);
        if !has_flat_bed && device.get("bed").and_then(|b| b.get("info")).is_none() {
            state.bed_temp_c = actual;
        }
        if !has_flat_bed_target && device.get("bed").and_then(|b| b.get("info")).is_none() {
            state.bed_target_c = target;
        }
    }

    // 3. Dual / multi-extruder (`device.extruder`)
    if let Some(extruder) = device.get("extruder") {
        merge_extruder_system(&mut state.extruders, extruder, is_full_snapshot);
        if let Some(active) = state.extruders.active() {
            if !has_flat_nozzle {
                state.nozzle_temp_c = active.temp_c;
            }
            if !has_flat_nozzle_target {
                state.nozzle_target_c = active.target_temp_c;
            }
        }
    }

    // 4. Nozzle & holder rack (`device.holder` + `device.nozzle`)
    if device.get("holder").is_some() || device.get("nozzle").is_some() {
        merge_nozzle_rack(&mut state.nozzle_rack, device);
    }

    // 5. Airduct (`device.airduct`)
    if let Some(airduct) = device.get("airduct") {
        merge_airduct(&mut state.airduct, airduct);
    }

    // 6. Filament Track Switch (`device.fila_switch`)
    if let Some(fs) = device.get("fila_switch") {
        merge_fila_switch(&mut state.fila_switch, fs);
    }

    // 7. Build plate (`device.plate`)
    if let Some(plate) = device.get("plate") {
        merge_plate(&mut state.plate, plate);
    }

    // 8. Extension toolhead (`device.ext_tool` + `device.laser`)
    if let Some(ext_tool) = device.get("ext_tool") {
        merge_ext_tool(&mut state.ext_tool, ext_tool);
    }
    if let Some(laser) = device.get("laser") {
        if let Some(power) = optional_i32(laser, "power") {
            state.ext_tool.laser_power = Some(power);
        }
    }
}

fn merge_extruder_system(sys: &mut ExtruderSystemState, extruder: &Value, is_full_snapshot: bool) {
    if let Some(raw_state) = optional_u32(extruder, "state") {
        sys.raw_state = raw_state;
        sys.total_count = (raw_state & 0xF) as u8;
        sys.current_extruder = ((raw_state >> 4) & 0xF) as u8;
        sys.target_extruder = ((raw_state >> 8) & 0xF) as u8;
        sys.switch_state = ((raw_state >> 12) & 0x7) as u8;
        sys.loading_extruder = ((raw_state >> 15) & 0xF) as u8;
        sys.busy_loading = ((raw_state >> 19) & 1) != 0;
    }

    if let Some(arr) = extruder.get("info").and_then(Value::as_array) {
        if is_full_snapshot {
            sys.extruders.clear();
        }
        for item in arr {
            let Some(id) = optional_u32(item, "id").map(|v| v as u8) else {
                continue;
            };
            let entry = if let Some(existing) = sys.extruders.iter_mut().find(|e| e.id == id) {
                existing
            } else {
                sys.extruders.push(ExtruderInfo {
                    id,
                    snow: 0xFFFF,
                    spre: 0xFFFF,
                    star: 0xFFFF,
                    ..Default::default()
                });
                sys.extruders.last_mut().expect("just pushed")
            };

            if let Some(raw_temp) = optional_u32(item, "temp") {
                let (actual, target) = unpack_packed_temp(raw_temp);
                entry.temp_c = actual;
                entry.target_temp_c = target;
            }
            if let Some(info_bits) = optional_u32(item, "info") {
                entry.has_filament = ((info_bits >> 1) & 1) != 0;
                entry.buffer_has_filament = ((info_bits >> 2) & 1) != 0;
                entry.has_nozzle = ((info_bits >> 3) & 1) != 0;
            }
            if let Some(stat_bits) = optional_u32(item, "stat") {
                entry.ams_stat = (stat_bits & 0xFFFF) as u16;
                entry.rfid_stat = ((stat_bits >> 16) & 0xFFFF) as u16;
            }
            if let Some(v) = optional_i32(item, "hnow") {
                entry.hnow = v;
            }
            if let Some(v) = optional_i32(item, "hpre") {
                entry.hpre = v;
            }
            if let Some(v) = optional_i32(item, "htar") {
                entry.htar = v;
            }
            if let Some(v) = optional_u32(item, "snow") {
                entry.snow = (v & 0xFFFF) as u16;
            }
            if let Some(v) = optional_u32(item, "spre") {
                entry.spre = (v & 0xFFFF) as u16;
            }
            if let Some(v) = optional_u32(item, "star") {
                entry.star = (v & 0xFFFF) as u16;
            }
            if let Some(v) = optional_f32(item, "z_bias") {
                entry.z_bias = v;
            }
            if let Some(bak) = item.get("filam_bak").and_then(Value::as_array) {
                entry.filam_bak = bak
                    .iter()
                    .filter_map(|x| x.as_u64().map(|n| n as u32))
                    .collect();
            }
        }
        sys.extruders.sort_by_key(|e| e.id);
    }
}

/// C++ `DevNozzleSystemParser` + `DevNozzleRack::ParseRackInfo` on `print.device`.
pub fn parse_nozzle_rack(device: Option<&Value>) -> NozzleRackState {
    let mut state = NozzleRackState::default();
    if let Some(device) = device {
        merge_nozzle_rack(&mut state, device);
    }
    state
}

fn merge_nozzle_rack(state: &mut NozzleRackState, device: &Value) {
    let holder = device.get("holder").filter(|v| !v.is_null());
    let nozzle = device.get("nozzle").filter(|v| !v.is_null());
    if holder.is_none() && nozzle.is_none() {
        return;
    }

    let had_holder_before = state.supported;
    state.supported = true;

    if let Some(h) = holder {
        if let Some(v) = optional_i32(h, "stat") {
            state.status = v;
        } else if !had_holder_before {
            state.status = -1;
        }
        if let Some(v) = optional_i32(h, "pos") {
            state.position = v;
        } else if !had_holder_before {
            state.position = -1;
        }
        if let Some(v) = optional_i32(h, "info") {
            state.cali = v;
        }
    } else if !had_holder_before {
        state.status = -1;
        state.position = -1;
    }

    if let Some(n) = nozzle {
        if let Some(v) = optional_u32(n, "exist") {
            state.exist_mask = v;
        }
        if let Some(v) = optional_i32(n, "state") {
            state.nozzle_state = v;
        }
        if let Some(v) = optional_i32(n, "src_id") {
            state.src_id = v;
        }
        if let Some(v) = optional_i32(n, "tar_id") {
            state.tar_id = v;
        }
        if let Some(arr) = n.get("info").and_then(Value::as_array) {
            let mut toolhead = Vec::new();
            let mut rack = Vec::new();
            for item in arr {
                let raw_id = optional_i32(item, "id").unwrap_or(0);
                let diameter = optional_f32(item, "diameter").unwrap_or(0.0);
                let slot = NozzleSlot {
                    id: hex_nibble(raw_id, 0),
                    diameter,
                    nozzle_type: textish(item, "type").unwrap_or_default(),
                    color: textish(item, "color_m")
                        .or_else(|| textish(item, "color"))
                        .unwrap_or_default(),
                    empty: optional_i32(item, "stat").unwrap_or(0) != 0 || diameter <= 0.0,
                    sn: textish(item, "sn").unwrap_or_default(),
                    wear: optional_f32(item, "wear").unwrap_or(0.0),
                    fila_id: textish(item, "fila_id").unwrap_or_default(),
                };
                if hex_nibble(raw_id, 1) == 1 {
                    rack.push(slot);
                } else {
                    toolhead.push(slot);
                }
            }
            rack.sort_by_key(|s| s.id);
            toolhead.sort_by_key(|s| s.id);
            state.toolhead = toolhead;
            state.rack = rack;
        }
    }
}

fn merge_airduct(state: &mut AirductState, airduct: &Value) {
    state.supported = true;
    if let Some(v) = optional_i32(airduct, "version") {
        state.version = v;
    }
    if let Some(v) = optional_i32(airduct, "modeCur") {
        state.mode_cur = v;
    }
    if let Some(v) = optional_i32(airduct, "modeFunc") {
        state.mode_func = v;
    }
    if let Some(v) = optional_u32(airduct, "modeVisable") {
        state.mode_visible = v;
    }
    if let Some(v) = optional_i32(airduct, "subMode") {
        state.sub_mode = v;
    }
    if let Some(v) = optional_i32(airduct, "subFunc") {
        state.sub_func = v;
    }
    if let Some(v) = optional_u32(airduct, "subVisable") {
        state.sub_visible = v;
    }
    if let Some(list) = airduct.get("modeList").and_then(Value::as_array) {
        state.modes = list
            .iter()
            .map(|m| AirductMode {
                mode_id: optional_i32(m, "modeId").unwrap_or(0),
                ctrl: m
                    .get("ctrl")
                    .and_then(Value::as_array)
                    .map(|a| {
                        a.iter()
                            .filter_map(|x| x.as_i64().map(|n| (n as i32) >> 4))
                            .collect()
                    })
                    .unwrap_or_default(),
                off: m
                    .get("off")
                    .and_then(Value::as_array)
                    .map(|a| {
                        a.iter()
                            .filter_map(|x| x.as_i64().map(|n| (n as i32) >> 4))
                            .collect()
                    })
                    .unwrap_or_default(),
            })
            .collect();
    }
    if let Some(parts) = airduct.get("parts").and_then(Value::as_array) {
        state.parts = parts
            .iter()
            .map(|p| {
                let raw_id = optional_i32(p, "id").unwrap_or(0);
                let raw_state = optional_u32(p, "state").unwrap_or(0);
                let raw_tar = optional_u32(p, "tar_state").unwrap_or(0);
                let range = optional_u32(p, "range").unwrap_or(0);
                AirductPart {
                    id: ((raw_id >> 4) & 0xFF) as u8,
                    part_type: (raw_id & 0xF) as u8,
                    raw_id,
                    func: optional_i32(p, "func").unwrap_or(0),
                    state: (raw_state & 0xFF) as u8,
                    tar_state: (raw_tar & 0xFF) as u8,
                    range_start: (range & 0xFFFF) as u16,
                    range_end: ((range >> 16) & 0xFFFF) as u16,
                }
            })
            .collect();
    }
}

fn merge_fila_switch(state: &mut FilaSwitchState, fs: &Value) {
    state.installed = true;
    if let Some(arr) = fs.get("in").and_then(Value::as_array) {
        if arr.len() >= 2 {
            let decode_in = |v: &Value| -> Option<(u8, u8)> {
                let n = v.as_i64()? as i32;
                if n < 0 {
                    None
                } else {
                    Some((((n >> 8) & 0xFF) as u8, (n & 0xFF) as u8))
                }
            };
            state.in_b = decode_in(&arr[0]);
            state.in_a = decode_in(&arr[1]);
        }
    }
    if let Some(arr) = fs.get("out").and_then(Value::as_array) {
        if arr.len() >= 2 {
            let decode_out = |v: &Value| -> Option<u8> {
                let n = v.as_i64()? as i32;
                if n < 0 || n == 0xE {
                    None
                } else {
                    Some(n as u8)
                }
            };
            state.out_b_extruder = decode_out(&arr[0]);
            state.out_a_extruder = decode_out(&arr[1]);
        }
    }
    if let Some(v) = optional_i32(fs, "stat") {
        state.stat = v;
    }
    if let Some(v) = optional_u32(fs, "info") {
        state.info_bits = v;
    }
}

fn merge_plate(state: &mut PlateState, plate: &Value) {
    if let Some(v) = optional_i32(plate, "base") {
        state.base = v;
    }
    if let Some(v) = optional_i32(plate, "mat") {
        state.mat = v;
    }
    if let Some(s) = textish(plate, "cur_id") {
        state.cur_id = s;
    }
    if let Some(s) = textish(plate, "tar_id") {
        state.tar_id = s;
    }
    if let Some(s) = textish(plate, "cali2d_id") {
        state.cali2d_id = s;
    }
}

fn merge_ext_tool(state: &mut ExtToolState, ext: &Value) {
    if let Some(s) = textish(ext, "type") {
        state.tool_type = s;
    }
    if let Some(v) = optional_i32(ext, "mount") {
        state.mount = v;
    }
    if let Some(v) = optional_i32(ext, "mount_3d") {
        state.mount_3d = v;
    }
    if let Some(v) = optional_i32(ext, "calib") {
        state.calib = v;
    }
    if let Some(b) = ext.get("low_prec").and_then(Value::as_bool) {
        state.low_prec = b;
    }
    if let Some(v) = optional_i32(ext, "th_temp") {
        state.th_temp = v;
    }
}

fn merge_ipcam(state: &mut IpcamState, ipcam: &Value) {
    if let Some(s) = textish(ipcam, "ipcam_dev") {
        state.ipcam_dev = s;
    }
    if let Some(s) = textish(ipcam, "ipcam_record") {
        state.ipcam_record = s;
    }
    if let Some(s) = textish(ipcam, "timelapse") {
        state.timelapse = s;
    }
    if let Some(s) = textish(ipcam, "resolution") {
        state.resolution = s;
    }
    if let Some(s) = textish(ipcam, "rtsp_url") {
        state.rtsp_url = s;
    }
    if let Some(b) = ipcam.get("liveview_preview").and_then(Value::as_bool) {
        state.liveview_preview = b;
    }
    if let Some(s) = textish(ipcam, "cap_pic_enable") {
        state.cap_pic_enable = s;
    }
    if let Some(s) = textish(ipcam, "agora_service") {
        state.agora_service = s;
    }
    if let Some(s) = textish(ipcam, "tutk_server") {
        state.tutk_server = s;
    }
    if let Some(s) = textish(ipcam, "brtc_service") {
        state.brtc_service = s;
    }
    if let Some(v) = optional_u32(ipcam, "mode_bits") {
        state.mode_bits = v;
    }
    if let Some(v) = optional_i32(ipcam, "tl_store_path_type") {
        state.tl_store_path_type = v;
    }
    if let Some(v) = optional_u64(ipcam, "tl_internal_free_kb") {
        state.tl_internal_free_kb = v;
    }
    if let Some(v) = optional_u64(ipcam, "tl_internal_total_kb") {
        state.tl_internal_total_kb = v;
    }
    if let Some(v) = optional_u64(ipcam, "tl_external_free_kb") {
        state.tl_external_free_kb = v;
    }
    if let Some(v) = optional_u64(ipcam, "tl_external_total_kb") {
        state.tl_external_total_kb = v;
    }
    if let Some(arr) = ipcam.get("resolution_supported").and_then(Value::as_array) {
        state.resolution_supported = arr
            .iter()
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect();
    }
}

fn merge_xcam(state: &mut XcamState, xcam: &Value) {
    if let Some(v) = optional_u32(xcam, "cfg") {
        state.cfg = v;
        state.cfg_present = true;
        // H2C / DevPrintOptions `xcam.cfg` bitfield (BambuStudio DevPrintOptions.cpp)
        state.spaghetti_detector = (v & (1 << 7)) != 0;
        state.halt_print_sensitivity = match (v >> 8) & 0x3 {
            0 => "low".to_string(),
            1 => "medium".to_string(),
            2 => "high".to_string(),
            _ => state.halt_print_sensitivity.clone(),
        };
        state.purge_chute_pileup_detector = (v & (1 << 10)) != 0;
        state.nozzle_clumping_detector = (v & (1 << 13)) != 0;
        state.air_printing_detector = (v & (1 << 16)) != 0;
        state.buildplate_marker_detector = (v & (1 << 20)) != 0;
    }
    if let Some(b) = xcam.get("spaghetti_detector").and_then(Value::as_bool) {
        state.spaghetti_detector = b;
    }
    if let Some(b) = xcam.get("printing_monitor").and_then(Value::as_bool) {
        state.printing_monitor = b;
    }
    if let Some(b) = xcam.get("print_halt").and_then(Value::as_bool) {
        state.print_halt = b;
    }
    if let Some(b) = xcam.get("first_layer_inspector").and_then(Value::as_bool) {
        state.first_layer_inspector = b;
    }
    if let Some(b) = xcam
        .get("buildplate_marker_detector")
        .and_then(Value::as_bool)
    {
        state.buildplate_marker_detector = b;
    }
    if let Some(b) = xcam
        .get("nozzle_clumping_detector")
        .and_then(Value::as_bool)
    {
        state.nozzle_clumping_detector = b;
    }
    if let Some(b) = xcam.get("air_printing_detector").and_then(Value::as_bool) {
        state.air_printing_detector = b;
    }
    if let Some(b) = xcam
        .get("purge_chute_pileup_detector")
        .and_then(Value::as_bool)
    {
        state.purge_chute_pileup_detector = b;
    }
    if let Some(s) = textish(xcam, "halt_print_sensitivity") {
        state.halt_print_sensitivity = s;
    }
    if let Some(b) = xcam.get("allow_skip_parts").and_then(Value::as_bool) {
        state.allow_skip_parts = b;
    }
}

fn merge_upgrade_state(state: &mut UpgradeState, upg: &Value) {
    if let Some(s) = textish(upg, "status") {
        state.status = s;
    }
    if let Some(s) = textish(upg, "progress") {
        state.progress = s.trim().parse::<u8>().unwrap_or(state.progress);
        state.progress_raw = s;
    }
    if let Some(s) = textish(upg, "message") {
        state.message = s;
    }
    if let Some(s) = textish(upg, "module") {
        state.module = s;
    }
    if let Some(s) = textish(upg, "sn") {
        state.sn = s;
    }
    if let Some(v) = optional_i32(upg, "err_code") {
        state.err_code = v;
    }
    if let Some(b) = upg.get("consistency_request").and_then(Value::as_bool) {
        state.consistency_request = b;
    }
    if let Some(b) = upg.get("force_upgrade").and_then(Value::as_bool) {
        state.force_upgrade = b;
    }
    if let Some(v) = optional_i32(upg, "dis_state") {
        state.dis_state = v;
    }
    if let Some(v) = optional_i32(upg, "new_version_state") {
        state.new_version_state = v;
    }
    if let Some(s) = textish(upg, "ota_new_version_number") {
        state.ota_new_version_number = s;
    }
    if let Some(s) = textish(upg, "ams_new_version_number") {
        state.ams_new_version_number = s;
    }
    if let Some(s) = textish(upg, "ahb_new_version_number") {
        state.ahb_new_version_number = s;
    }
    if let Some(s) = textish(upg, "ext_new_version_number") {
        state.ext_new_version_number = s;
    }
    if let Some(s) = textish(upg, "lower_limit") {
        state.lower_limit = s;
    }
    if let Some(arr) = upg.get("new_ver_list").and_then(Value::as_array) {
        state.new_ver_list = arr
            .iter()
            .map(|item| {
                let ver = UpgradeVersionItem {
                    name: textish(item, "name").unwrap_or_default(),
                    cur_ver: textish(item, "cur_ver").unwrap_or_default(),
                    new_ver: textish(item, "new_ver").unwrap_or_default(),
                };
                if ver.name == "ota"
                    && state.ota_new_version_number.is_empty()
                    && !ver.new_ver.is_empty()
                {
                    state.ota_new_version_number = ver.new_ver.clone();
                }
                ver
            })
            .collect();
    }
}

fn extract_lan_ip(print: &Value) -> Option<String> {
    if let Some(rtsp) = print
        .get("ipcam")
        .and_then(|c| c.get("rtsp_url"))
        .and_then(Value::as_str)
    {
        if let Some(ip) = ipv4_host_of_url(rtsp) {
            return Some(ip);
        }
    }
    if let Some(infos) = print
        .get("net")
        .and_then(|n| n.get("info"))
        .and_then(Value::as_array)
    {
        for entry in infos {
            if let Some(raw) = optional_u32(entry, "ip").filter(|&v| v > 0) {
                return Some(ipv4_from_le_u32(raw));
            }
        }
    }
    None
}

fn ipv4_host_of_url(url: &str) -> Option<String> {
    let (_, rest) = url.split_once("://")?;
    let authority = rest.split('/').next()?;
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    let host = host_port.split(':').next()?;
    let parts: Vec<&str> = host.split('.').collect();
    if parts.len() == 4 && parts.iter().all(|p| p.parse::<u8>().is_ok()) {
        Some(host.to_string())
    } else {
        None
    }
}

/// C++ `DevHMS::ParseHMSItems` on `print.hms`.
pub fn parse_hms_items(hms: Option<&Value>) -> Vec<HmsCode> {
    let Some(arr) = hms.and_then(Value::as_array) else {
        return Vec::new();
    };
    arr.iter()
        .filter_map(|item| {
            let attr = uint(item, "attr");
            let code = uint(item, "code");
            if attr == 0 && code == 0 && item.get("attr").is_none() {
                return None;
            }
            Some(HmsCode { attr, code })
        })
        .collect()
}

// ============================================================================
// AMS & Virtual / External Spool Parsing & Merge
// ============================================================================

pub fn parse_ams(payload: &str) -> Option<AmsState> {
    let v: Value = serde_json::from_str(payload).ok()?;
    let mut state = AmsState::default();
    if merge_ams(&mut state, &v) && state.reports_hardware() {
        Some(state)
    } else {
        None
    }
}

pub fn merge_ams_str(state: &mut AmsState, payload: &str) -> bool {
    let Ok(v) = serde_json::from_str::<Value>(payload) else {
        return false;
    };
    merge_ams(state, &v)
}

/// Merge AMS + `vt_tray` + `vir_slot[]` fields from a `push_status` JSON value into `state`.
/// Returns `true` if any AMS or external spool key was present in the payload.
pub fn merge_ams(state: &mut AmsState, payload: &Value) -> bool {
    let Some(print) = payload.get("print") else {
        return false;
    };
    let has_ams = print.get("ams").is_some();
    let has_vt = print.get("vt_tray").is_some();
    let has_vir = print.get("vir_slot").is_some();
    let has_top_ams = print.get("ams_status").is_some()
        || print.get("ams_rfid_status").is_some()
        || print.get("hw_switch_state").is_some();
    if !has_ams && !has_vt && !has_vir && !has_top_ams {
        return false;
    }

    if let Some(v) = optional_u32(print, "ams_status") {
        state.ams_status = Some(v);
    }
    if let Some(v) = optional_u32(print, "ams_rfid_status") {
        state.ams_rfid_status = Some(v);
    }
    if let Some(v) = optional_i32(print, "hw_switch_state") {
        state.hw_switch_state = Some(v);
    }

    if let Some(ams) = print.get("ams") {
        if let Some(active) = optional_u8(ams, "tray_now") {
            state.active_slot = Some(active);
        }
        if let Some(tar) = optional_u8(ams, "tray_tar") {
            state.tray_tar = Some(tar);
        }
        if let Some(pre) = optional_u8(ams, "tray_pre") {
            state.tray_pre = Some(pre);
        }
        if let Some(v) = ams.get("ams_exist_bits") {
            state.ams_exist_bits = parse_fun(v) as u32;
        }
        if let Some(v) = ams.get("tray_exist_bits") {
            state.tray_exist_bits = parse_fun(v) as u32;
        }
        if let Some(v) = ams.get("tray_reading_bits") {
            state.tray_reading_bits = parse_fun(v) as u32;
        }
        if let Some(v) = ams.get("tray_read_done_bits") {
            state.tray_read_done_bits = parse_fun(v) as u32;
        }
        if let Some(v) = ams.get("tray_is_bbl_bits") {
            state.tray_is_bbl_bits = parse_fun(v) as u32;
        }
        if let Some(b) = ams.get("insert_flag").and_then(Value::as_bool) {
            state.insert_flag = b;
            state.tray_read_option = Some(b);
        }
        if let Some(b) = ams.get("power_on_flag").and_then(Value::as_bool) {
            state.power_on_flag = b;
            state.startup_read_option = Some(b);
        }
        if let Some(b) = ams.get("tray_read_option").and_then(Value::as_bool) {
            state.tray_read_option = Some(b);
            state.insert_flag = b;
        }
        if let Some(b) = ams.get("startup_read_option").and_then(Value::as_bool) {
            state.startup_read_option = Some(b);
            state.power_on_flag = b;
        }
        if let Some(b) = ams.get("calibrate_remain_flag").and_then(Value::as_bool) {
            state.calibrate_remain_flag = b;
        }
        if let Some(v) = optional_i32(ams, "cali_id") {
            state.cali_id = Some(v);
        }
        if let Some(v) = optional_i32(ams, "cali_stat") {
            state.cali_stat = Some(v);
        }

        if let Some(slots) = ams.get("ams").and_then(Value::as_array) {
            if !slots.is_empty() {
                let mut trays = Vec::new();
                let mut units = Vec::new();
                let mut unit_temp = None;
                for unit in slots {
                    let ams_id = unit.get("id").and_then(as_u8).unwrap_or(0);
                    let humidity = optional_u8(unit, "humidity");
                    let temp = optional_f32(unit, "temp");
                    if unit_temp.is_none() {
                        unit_temp = temp;
                    }
                    let info = textish(unit, "info").unwrap_or_default();
                    let dry_setting = unit.get("dry_setting");
                    units.push(AmsUnit {
                        id: ams_id,
                        ams_type: flag_bits_hex(&info, 0, 4),
                        ams_sn: textish(unit, "sn").unwrap_or_default(),
                        humidity,
                        humidity_percent: optional_u8(unit, "humidity_raw"),
                        temp,
                        dry_time_min: optional_u32(unit, "dry_time"),
                        dry_status: flag_bits_hex(&info, 4, 4),
                        dry_sub_status: flag_bits_hex(&info, 22, 2),
                        bound_extruder: flag_bits_hex(&info, 8, 4),
                        dry_fan_status: flag_bits_hex(&info, 18, 4),
                        switch_input: flag_bits_hex(&info, 24, 4),
                        remain_version: flag_bits_hex(&info, 30, 2),
                        dry_filament: dry_setting
                            .and_then(|d| textish(d, "dry_filament"))
                            .unwrap_or_default(),
                        dry_temperature: dry_setting
                            .and_then(|d| optional_i32(d, "dry_temperature")),
                        dry_duration: dry_setting.and_then(|d| optional_i32(d, "dry_duration")),
                    });
                    if let Some(tray_list) = unit.get("tray").and_then(Value::as_array) {
                        for tray in tray_list {
                            trays.push(parse_tray(tray, trays.len() as u8, ams_id));
                        }
                    }
                }
                state.slot_count = trays.len().max(slots.len()) as u8;
                state.trays = trays;
                state.units = units;
                if unit_temp.is_some() {
                    state.unit_temp = unit_temp;
                }
                let hum = slots
                    .iter()
                    .find_map(|unit| optional_u8(unit, "humidity"))
                    .or_else(|| optional_u8(ams, "humidity"));
                if hum.is_some() {
                    state.humidity = hum;
                }
            }
        } else if let Some(hum) = optional_u8(ams, "humidity") {
            state.humidity = Some(hum);
        }

        if let Some(arr) = ams.get("ams_mapping").and_then(Value::as_array) {
            state.mapping = arr
                .iter()
                .filter_map(|x| {
                    x.as_i64()
                        .map(|n| n as i32)
                        .or_else(|| x.as_str().and_then(|s| s.parse().ok()))
                })
                .collect();
        }
    }

    if let Some(vir) = print.get("vir_slot").and_then(Value::as_array) {
        let mut vir_slots = Vec::with_capacity(vir.len());
        for (idx, item) in vir.iter().enumerate() {
            let fallback = if idx == 0 { 255 } else { 254 };
            let id = item.get("id").and_then(as_u8).unwrap_or(fallback);
            vir_slots.push(parse_tray(item, id, id));
        }
        if !vir_slots.is_empty() && print.get("vt_tray").is_none() {
            let primary = vir_slots
                .iter()
                .find(|s| s.id == 255)
                .or_else(|| vir_slots.first())
                .cloned();
            if primary.is_some() {
                state.vt_tray = primary;
            }
        }
        state.vir_slots = vir_slots;
    }

    if let Some(vt) = print.get("vt_tray") {
        state.vt_tray = Some(parse_tray(vt, 254, 254));
    }

    true
}

fn parse_tray(tray: &Value, fallback_id: u8, ams_id: u8) -> AmsTray {
    let id = tray.get("id").and_then(as_u8).unwrap_or(fallback_id);
    let remain =
        optional_i32(tray, "remain").and_then(|r| (0..=100).contains(&r).then_some(r as u8));
    let cols = tray
        .get("cols")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    AmsTray {
        id,
        ams_id,
        filament_type: textish(tray, "tray_type").unwrap_or_default(),
        color: textish(tray, "tray_color").unwrap_or_default(),
        remain,
        humidity: optional_u8(tray, "humidity"),
        tray_info_idx: textish(tray, "tray_info_idx").unwrap_or_default(),
        temp: optional_f32(tray, "temp"),
        tag_uid: textish(tray, "tag_uid").unwrap_or_default(),
        tray_uuid: textish(tray, "tray_uuid").unwrap_or_default(),
        cali_idx: optional_i32(tray, "cali_idx"),
        k: optional_f32(tray, "k"),
        n: optional_f32(tray, "n"),
        nozzle_temp_min: optional_u16(tray, "nozzle_temp_min"),
        nozzle_temp_max: optional_u16(tray, "nozzle_temp_max"),
        bed_temp: optional_u16(tray, "bed_temp"),
        drying_temp: optional_u16(tray, "drying_temp"),
        drying_time: optional_u16(tray, "drying_time"),
        tray_sub_brands: textish(tray, "tray_sub_brands").unwrap_or_default(),
        tray_id_name: textish(tray, "tray_id_name").unwrap_or_default(),
        cols,
        ctype: optional_u8(tray, "ctype"),
        state: optional_u32(tray, "state"),
        remain_g: optional_i32(tray, "remain_g"),
        total_len: optional_u32(tray, "total_len"),
    }
}

fn chamber_lights_from_report(lights: Option<&Value>) -> (Option<bool>, Option<bool>) {
    let Some(arr) = lights.and_then(Value::as_array) else {
        return (None, None);
    };
    let mut bar1 = None;
    let mut bar2 = None;
    for item in arr {
        let on = item
            .get("mode")
            .and_then(Value::as_str)
            .is_some_and(|m| m.eq_ignore_ascii_case("on"));
        match item.get("node").and_then(Value::as_str) {
            Some("chamber_light") => bar1 = Some(on),
            Some("chamber_light2") => bar2 = Some(on),
            _ => {}
        }
    }
    (bar1, bar2)
}

fn chamber_light_from_report(lights: Option<&Value>) -> bool {
    let Some(arr) = lights.and_then(Value::as_array) else {
        return false;
    };
    arr.iter().any(|item| {
        matches!(
            item.get("node").and_then(Value::as_str),
            Some("chamber_light" | "chamber_light2")
        ) && item
            .get("mode")
            .and_then(Value::as_str)
            .is_some_and(|m| m.eq_ignore_ascii_case("on"))
    })
}

fn as_u8(v: &Value) -> Option<u8> {
    v.as_u64()
        .map(|n| n as u8)
        .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
}

fn textish(v: &Value, key: &str) -> Option<String> {
    v.get(key).and_then(|n| {
        n.as_str()
            .map(str::to_string)
            .or_else(|| n.as_i64().map(|i| i.to_string()))
            .or_else(|| n.as_u64().map(|i| i.to_string()))
    })
}

fn optional_f32(v: &Value, key: &str) -> Option<f32> {
    v.get(key).and_then(|n| {
        n.as_f64()
            .map(|n| n as f32)
            .or_else(|| n.as_str().and_then(|s| s.parse().ok()))
    })
}

fn optional_u8(v: &Value, key: &str) -> Option<u8> {
    v.get(key).and_then(|n| {
        n.as_u64()
            .map(|n| n as u8)
            .or_else(|| n.as_str().and_then(|s| s.parse().ok()))
    })
}

fn optional_u16(v: &Value, key: &str) -> Option<u16> {
    v.get(key).and_then(|n| {
        n.as_u64()
            .map(|n| n as u16)
            .or_else(|| n.as_str().and_then(|s| s.parse().ok()))
    })
}

fn optional_u32(v: &Value, key: &str) -> Option<u32> {
    v.get(key).and_then(|n| {
        n.as_u64()
            .map(|n| n as u32)
            .or_else(|| n.as_str().and_then(|s| s.parse().ok()))
    })
}

fn optional_u64(v: &Value, key: &str) -> Option<u64> {
    v.get(key).and_then(|n| {
        n.as_u64()
            .or_else(|| n.as_str().and_then(|s| s.parse().ok()))
    })
}

fn optional_i32(v: &Value, key: &str) -> Option<i32> {
    v.get(key).and_then(|n| {
        n.as_i64()
            .map(|n| n as i32)
            .or_else(|| n.as_u64().map(|n| n as i32))
            .or_else(|| n.as_str().and_then(|s| s.parse().ok()))
    })
}

fn hex_nibble(num: i32, pos: u32) -> i32 {
    (num >> (pos * 4)) & 0xF
}

fn flag_bits_hex(info: &str, start: u32, count: u32) -> u8 {
    let trimmed = info.trim();
    if trimmed.is_empty() || count == 0 || count > 16 {
        return 0;
    }
    let val = u64::from_str_radix(
        trimmed.trim_start_matches("0x").trim_start_matches("0X"),
        16,
    )
    .unwrap_or(0);
    ((val >> start) & ((1u64 << count) - 1)) as u8
}

fn uint(v: &Value, key: &str) -> u32 {
    v.get(key)
        .and_then(|n| {
            n.as_u64()
                .or_else(|| n.as_i64().map(|i| i.max(0) as u64))
                .or_else(|| n.as_str().and_then(|s| s.parse().ok()))
        })
        .unwrap_or(0) as u32
}

#[cfg(test)]
mod tests {
    use super::*;
    use elysian_device::SdcardState;

    #[test]
    fn parses_push_status() {
        let json = r#"{
            "print": {
                "command": "push_status",
                "nozzle_temper": 215.25,
                "bed_temper": 60,
                "subtask_name": "cube"
            }
        }"#;
        let st = parse_push_status(json).unwrap();
        assert!((st.nozzle_temp_c - 215.25).abs() < 0.01);
        assert!((st.bed_temp_c - 60.0).abs() < 0.01);
        assert_eq!(st.subtask_name, "cube");
        assert!(st.name.is_empty());
    }

    #[test]
    fn parses_s_obj_home_flag_xcam_cfg_light2_and_ams_options() {
        let home_flag = (1u32 << 4) | (1u32 << 10) | (1u32 << 17) | (1u32 << 20);
        let xcam_cfg = (1u32 << 7)
            | (2u32 << 8)
            | (1u32 << 10)
            | (1u32 << 13)
            | (1u32 << 16)
            | (1u32 << 20)
            | (1u32 << 21)
            | (1u32 << 22);
        let json = serde_json::json!({
            "print": {
                "command": "push_status",
                "dev_name": "3DP-31B-705",
                "subtask_name": "benchy_plate_1",
                "s_obj": [12, 34],
                "home_flag": home_flag,
                "lights_report": [
                    {"node": "chamber_light", "mode": "on"},
                    {"node": "chamber_light2", "mode": "off"}
                ],
                "xcam": {
                    "cfg": xcam_cfg
                },
                "ams": {
                    "insert_flag": true,
                    "power_on_flag": false,
                    "calibrate_remain_flag": true,
                    "ams": [
                        {"id": "0", "sn": "03919A0001", "humidity": "3", "tray": []}
                    ]
                }
            }
        })
        .to_string();
        let st = parse_push_status(&json).unwrap();
        assert_eq!(st.name, "3DP-31B-705");
        assert_eq!(st.subtask_name, "benchy_plate_1");
        assert_eq!(st.skipped_objects, vec![12, 34]);
        assert!(st.chamber_light_on);
        assert!(!st.chamber_light2_on);
        assert!(st.print_options.parsed);
        assert!(st.print_options.auto_recovery);
        assert!(st.print_options.auto_switch_filament);
        assert!(st.print_options.sound_enable);
        assert!(st.print_options.filament_tangle_detect);
        assert!(st.print_options.nozzle_blob_detect);
        assert!(st.print_options.air_print_detect);
        assert!(st.print_options.purge_chute_pileup_detect);
        assert!(st.print_options.buildplate_align);
        assert!(st.print_options.fod_check);
        assert!(st.print_options.displacement_detect);
        assert!(st.xcam.cfg_present);
        assert!(st.xcam.spaghetti_detector);
        assert_eq!(st.xcam.halt_print_sensitivity, "high");
        assert!(st.xcam.nozzle_clumping_detector);
        assert!(st.xcam.air_printing_detector);
        assert!(st.xcam.purge_chute_pileup_detector);

        let ams = parse_ams(&json).unwrap();
        assert_eq!(ams.tray_read_option, Some(true));
        assert_eq!(ams.startup_read_option, Some(false));
        assert!(ams.calibrate_remain_flag);
        assert_eq!(ams.units[0].ams_sn, "03919A0001");
    }

    #[test]
    fn project_file_has_lan_url() {
        let json = project_file(20042, "cube.gcode.3mf", "cube", 1);
        let v: Value = serde_json::from_str(&json).unwrap();
        assert_eq!(v["print"]["command"], "project_file");
        assert_eq!(v["print"]["url"], "ftp://cube.gcode.3mf");
        assert_eq!(v["print"]["param"], "Metadata/plate_1.gcode");
        assert_eq!(v["print"]["md5"], "from_sd_card");
        assert_eq!(v["print"]["sequence_id"], "20042");
        assert_eq!(v["print"]["use_ams"], false);
        assert_eq!(v["print"]["bed_leveling"], false);
        assert_eq!(v["print"]["timelapse"], false);
    }

    #[test]
    fn project_file_with_ams_mapping_enables_use_ams() {
        let json = project_file_with_ams(20042, "cube.gcode.3mf", "cube", 1, &[0, 1, 2]);
        let v: Value = serde_json::from_str(&json).unwrap();
        assert_eq!(v["print"]["use_ams"], true);
        assert_eq!(
            v["print"]["ams_mapping"].as_array().map(|a| a.len()),
            Some(3)
        );
    }

    #[test]
    fn project_file_cloud_uses_https_url() {
        let json = project_file_cloud(
            9,
            "cube.gcode.3mf",
            "cube",
            1,
            "https://cdn.example/cube.gcode.3mf",
            "d41d8cd98f00b204e9800998ecf8427e",
            &[0],
        );
        let v: Value = serde_json::from_str(&json).unwrap();
        assert_eq!(v["print"]["command"], "project_file");
        assert_eq!(v["print"]["url"], "https://cdn.example/cube.gcode.3mf");
        assert!(!v["print"]["url"].as_str().unwrap().starts_with("ftp://"));
        assert_eq!(v["print"]["md5"], "d41d8cd98f00b204e9800998ecf8427e");
        assert_eq!(v["print"]["use_ams"], true);
    }

    #[test]
    fn project_file_extended_supports_h2c_fields_and_urls() {
        let mut p = ProjectFileParams::lan_brtc("benchy.gcode.3mf", "benchy", 2);
        p.bed_type = "textured_plate".into();
        p.ams_mapping = vec![3, -1];
        p.ams_mapping2 = vec![
            AmsMapping2Entry {
                ams_id: 0,
                slot_id: 3,
            },
            AmsMapping2Entry {
                ams_id: 255,
                slot_id: 255,
            },
        ];
        p.nozzle_mapping = Some(vec![0, 1]);
        p.ext_change_assist = true;
        p.timelapse_use_internal = true;
        p.extrude_cali_flag = 2;
        p.extrude_cali_manual_mode = Some(1);
        p.slicer_uid = Some("uid-123".into());

        let v: Value = serde_json::from_str(&project_file_extended(20100, &p)).unwrap();
        assert_eq!(v["print"]["url"], "brtc://emmc/benchy.gcode.3mf");
        assert_eq!(v["print"]["param"], "Metadata/plate_2.gcode");
        assert_eq!(v["print"]["bed_type"], "textured_plate");
        assert_eq!(v["print"]["cfg"], "5");
        assert_eq!(v["print"]["use_ams"], true);
        assert_eq!(v["print"]["ams_mapping2"][0]["ams_id"], 0);
        assert_eq!(v["print"]["ams_mapping2"][0]["slot_id"], 3);
        assert_eq!(v["print"]["ams_mapping2"][1]["ams_id"], 255);
        assert_eq!(v["print"]["nozzle_mapping"], serde_json::json!([0, 1]));
        assert_eq!(v["print"]["extrude_cali_flag"], 2);
        assert_eq!(v["print"]["extrude_cali_manual_mode"], 1);
        assert_eq!(v["print"]["slicer_uid"], "uid-123");

        // sdcard_file omits nozzle_mapping and extrude_cali_manual_mode when unset / -1
        let mut sd = ProjectFileParams::sdcard_file(
            "/media/usb0/cache/part.gcode.3mf",
            "part.gcode.3mf",
            "part",
            1,
        );
        sd.extrude_cali_manual_mode = Some(-1);
        let sv: Value = serde_json::from_str(&project_file_extended(20101, &sd)).unwrap();
        assert_eq!(
            sv["print"]["url"],
            "file:///media/usb0/cache/part.gcode.3mf"
        );
        assert_eq!(sv["print"]["cfg"], "0");
        assert!(sv["print"].get("nozzle_mapping").is_none());
        assert!(sv["print"].get("extrude_cali_manual_mode").is_none());
    }

    #[test]
    fn parse_ams_reads_trays() {
        let json = r#"{
            "print": {
                "ams": {
                    "tray_now": "1",
                    "ams": [{
                        "id": "0",
                        "tray": [
                            {"id": "0", "tray_type": "PLA", "tray_color": "FFFFFFFF", "remain": 80},
                            {"id": "1", "tray_type": "PETG", "tray_color": "000000FF", "remain": 10}
                        ]
                    }]
                }
            }
        }"#;
        let ams = parse_ams(json).unwrap();
        assert_eq!(ams.active_slot, Some(1));
        assert_eq!(ams.trays.len(), 2);
        assert_eq!(ams.trays[0].filament_type, "PLA");
        assert_eq!(ams.trays[1].filament_type, "PETG");
    }

    #[test]
    fn get_version_parses_ota_and_all_modules() {
        let req: Value = serde_json::from_str(&get_version(20001)).unwrap();
        assert_eq!(req["info"]["command"], "get_version");
        let json = r#"{
            "info": {
                "command": "get_version",
                "module": [
                    {"name": "esp32", "sw_ver": "00.00.00.00", "hw_ver": "AP05"},
                    {"name": "ota", "product_name": "Bambu Lab H2C", "sw_ver": "01.02.00.00", "sn": "31B00A000001", "visible": true},
                    {"name": "n3f/0", "product_name": "AMS 2 Pro (1)", "sw_ver": "04.00.21.87", "visible": true}
                ]
            }
        }"#;
        assert_eq!(parse_ota_version(json).as_deref(), Some("01.02.00.00"));
        assert!(parse_ota_version(r#"{"print":{"command":"push_status"}}"#).is_none());

        let mut st = MachineState::default();
        let val: Value = serde_json::from_str(json).unwrap();
        assert!(merge_get_version(&mut st, &val));
        assert_eq!(st.ota_version, "01.02.00.00");
        assert_eq!(st.module_versions.len(), 3);
        assert_eq!(st.module_versions[2].product_name, "AMS 2 Pro (1)");
    }

    #[test]
    fn fun_bit_29_is_developer_mode() {
        // ClusterM P2S toggle: …193FF9CB7 (DM on) ↔ …1B3FF9CB7 (secured).
        assert!(developer_mode_from_fun(0x193F_F9CB7));
        assert!(!developer_mode_from_fun(0x1B3F_F9CB7));
        assert_eq!(parse_fun(&Value::String("1B3FF9CB7".into())), 0x1B3F_F9CB7);
        let json = r#"{
            "print": {
                "command": "push_status",
                "fun": "1B3FF9CB7",
                "nozzle_temper": 0,
                "bed_temper": 0
            }
        }"#;
        let st = parse_push_status(json).unwrap();
        assert!(!st.developer_mode);
        assert_eq!(st.fun, 0x1B3F_F9CB7);
    }

    #[test]
    fn parses_h2c_full_telemetry_ctc_dual_extruder_rack_airduct_bits() {
        // Realistic H2C (O1C2) full `msg: 0` push_status:
        // - ctc.info.temp = 0x003C_003B = 3932219 => actual 59°C, target 60°C (no flat chamber_temper!)
        // - bed.info.temp = 0x0064_0064 = 6553700 => actual 100°C, target 100°C
        // - extruder.state = 0x8112 = 33042 => count=2, current=1 (left), target=1, loading=1
        // - extruder 0 (Right): 0x0019_0032 => actual 50°C, target 25°C, snow=0xffff
        // - extruder 1 (Left):  0x00FF_00FF => actual 255°C, target 255°C, snow=1 (AMS 0 slot 1)
        // - fun: bit 29 (secured) + bit 31 (brtc) + bit 60 (nozzle rack) = 0x1000_0000_A000_0000
        // - fun2: "2011FF" (H2C: bit 17 clear, bit 0/5 set)
        // - net.info[0].ip: 192.168.1.165 LE = (165<<24)|(1<<16)|(168<<8)|192 = 2768349376
        let h2c_json = r#"{
            "print": {
                "command": "push_status",
                "msg": 0,
                "dev_id": "31B00A000000001",
                "gcode_state": "RUNNING",
                "mc_percent": 37,
                "layer_num": 15,
                "total_layer_num": 120,
                "mc_remaining_time": 45,
                "fun": "10000000A0000000",
                "fun2": "2011FF",
                "cfg": "80",
                "aux": "20001000",
                "stat": "80",
                "flag3": 140296,
                "cali_version": 4,
                "net": {
                    "conf": 0,
                    "info": [{"ip": 2768349376, "mask": 16777215}]
                },
                "device": {
                    "ctc": { "state": 2, "info": { "temp": 3932219 } },
                    "bed": { "state": 1, "info": { "temp": 6553700 } },
                    "extruder": {
                        "state": 33042,
                        "info": [
                            {
                                "id": 0,
                                "temp": 1638450,
                                "info": 8,
                                "stat": 0,
                                "hnow": 0, "hpre": 0, "htar": 0,
                                "snow": 65535, "spre": 65535, "star": 65535,
                                "z_bias": 0.05,
                                "filam_bak": [3]
                            },
                            {
                                "id": 1,
                                "temp": 16711935,
                                "info": 14,
                                "stat": 65538,
                                "hnow": 1, "hpre": 1, "htar": 1,
                                "snow": 1, "spre": 0, "star": 1,
                                "z_bias": -0.02,
                                "filam_bak": []
                            }
                        ]
                    },
                    "holder": { "stat": 0, "pos": 1, "info": 3 },
                    "nozzle": {
                        "exist": 3,
                        "state": 0,
                        "src_id": 0,
                        "tar_id": 16,
                        "info": [
                            {"id": 0, "diameter": 0.4, "type": "HS01", "sn": "NZ001", "wear": 12.5, "fila_id": "GFA00", "stat": 0},
                            {"id": 16, "diameter": 0.2, "type": "HS01", "sn": "NZ016", "wear": 0.0, "stat": 0}
                        ]
                    },
                    "airduct": {
                        "version": 1,
                        "modeCur": 1,
                        "modeFunc": 3,
                        "modeVisable": 3,
                        "subMode": 0,
                        "modeList": [{"modeId": 0, "ctrl": [16], "off": [32]}, {"modeId": 1, "ctrl": [32], "off": []}],
                        "parts": [{"id": 17, "func": 1, "state": 80, "tar_state": 100, "range": 6553600}]
                    },
                    "fila_switch": {
                        "in": [-1, 1],
                        "out": [0, 1],
                        "stat": 2,
                        "info": 1
                    },
                    "plate": {
                        "base": 1,
                        "mat": 2,
                        "cur_id": "textured_pei",
                        "tar_id": "textured_pei",
                        "cali2d_id": "c2d-1"
                    },
                    "ext_tool": {
                        "type": "LB00",
                        "mount": 1,
                        "mount_3d": 0,
                        "calib": 1,
                        "low_prec": false,
                        "th_temp": 31
                    },
                    "laser": { "power": 40 }
                },
                "ipcam": {
                    "ipcam_dev": "1",
                    "ipcam_record": "enable",
                    "timelapse": "enable",
                    "resolution": "1080p",
                    "rtsp_url": "disable",
                    "tutk_server": "enable",
                    "brtc_service": "enable",
                    "tl_internal_free_kb": 1048576,
                    "tl_internal_total_kb": 2097152,
                    "resolution_supported": ["720p", "1080p"]
                },
                "xcam_status": "1",
                "xcam": {
                    "cfg": 256,
                    "spaghetti_detector": true,
                    "printing_monitor": true,
                    "print_halt": true,
                    "first_layer_inspector": true,
                    "buildplate_marker_detector": true,
                    "halt_print_sensitivity": "medium",
                    "allow_skip_parts": true
                },
                "upgrade_state": {
                    "status": "IDLE",
                    "progress": "0",
                    "new_version_state": 1,
                    "ota_new_version_number": "01.03.00.00",
                    "consistency_request": false,
                    "new_ver_list": [
                        {"name": "ota", "cur_ver": "01.02.00.00", "new_ver": "01.03.00.00"},
                        {"name": "ams/0", "cur_ver": "04.00.21.87", "new_ver": "04.00.22.00"}
                    ]
                },
                "ams": {
                    "ams_exist_bits": "3",
                    "tray_exist_bits": "F",
                    "tray_reading_bits": "0",
                    "tray_read_done_bits": "F",
                    "tray_is_bbl_bits": "5",
                    "tray_now": "1",
                    "tray_tar": "1",
                    "tray_pre": "0",
                    "insert_flag": true,
                    "power_on_flag": true,
                    "calibrate_remain_flag": true,
                    "cali_id": 1,
                    "cali_stat": 0,
                    "ams": [{
                        "id": "0",
                        "humidity": "2",
                        "humidity_raw": "24",
                        "temp": "29.5",
                        "info": "11942E23",
                        "dry_time": 120,
                        "dry_setting": {"dry_duration": 6, "dry_filament": "PETG", "dry_temperature": 65},
                        "tray": [
                            {
                                "id": "1",
                                "state": 11,
                                "tray_type": "PETG",
                                "tray_info_idx": "GFG00",
                                "tray_color": "00FF00FF",
                                "tag_uid": "AABBCCDDEEFF0011",
                                "tray_uuid": "00112233445566778899AABBCCDDEEFF",
                                "cali_idx": 1,
                                "remain": 75,
                                "remain_g": 750,
                                "nozzle_temp_min": "240",
                                "nozzle_temp_max": "270"
                            }
                        ]
                    }]
                },
                "vir_slot": [
                    {"id": "255", "tray_type": "TPU", "tray_color": "FF0000FF", "tray_info_idx": "GFU01", "cali_idx": 2},
                    {"id": "254", "tray_type": "PLA", "tray_color": "FFFFFFFF", "tray_info_idx": "GFA00", "cali_idx": -1}
                ]
            }
        }"#;

        let st = parse_push_status(h2c_json).unwrap();
        // Chamber CTC packed temp
        assert!((st.chamber_temp_c - 59.0).abs() < 0.01);
        assert!((st.chamber_target_c - 60.0).abs() < 0.01);
        assert_eq!(st.chamber_ctc_state, 2);

        // Bed fallback packed temp
        assert!((st.bed_temp_c - 100.0).abs() < 0.01);
        assert!((st.bed_target_c - 100.0).abs() < 0.01);
        assert_eq!(st.bed_state, 1);

        // Dual extruder
        assert!(st.extruders.is_dual());
        assert_eq!(st.extruders.total_count, 2);
        assert_eq!(st.extruders.current_extruder, 1);
        assert_eq!(st.extruders.target_extruder, 1);
        assert_eq!(st.extruders.loading_extruder, 1);
        let right = st.extruders.right().unwrap();
        assert!((right.temp_c - 50.0).abs() < 0.01);
        assert!((right.target_temp_c - 25.0).abs() < 0.01);
        assert!(right.has_nozzle && !right.has_filament);
        assert_eq!(right.snow_slot(), None);
        assert!((right.z_bias - 0.05).abs() < 0.001);
        let left = st.extruders.left().unwrap();
        assert!((left.temp_c - 255.0).abs() < 0.01);
        assert!((left.target_temp_c - 255.0).abs() < 0.01);
        assert!(left.has_nozzle && left.has_filament && left.buffer_has_filament);
        assert_eq!(left.snow_slot(), Some((0, 1)));
        assert_eq!(left.hnow, 1);
        assert_eq!(left.ams_stat, 2);
        assert_eq!(left.rfid_stat, 1);
        // Active nozzle temp propagated to legacy top-level fields
        assert!((st.nozzle_temp_c - 255.0).abs() < 0.01);
        assert!((st.nozzle_target_c - 255.0).abs() < 0.01);

        // Capability bitfields
        assert!(st.is_np);
        assert!(!st.developer_mode);
        assert!(st.is_secured());
        assert!(st.supports_brtc());
        assert!(st.supports_nozzle_rack());
        assert!(!st.supports_model_internal_storage());
        assert!(st.supports_emmc_print());
        assert!(st.supports_remote_dry());
        assert!(st.supports_fila_switch());
        assert_eq!(st.sdcard_state(), SdcardState::Normal);
        assert!(st.chamber_light_on); // cfg bit 7
        assert_eq!(st.cali_version, Some(4));
        assert_eq!(st.lan_ip, "192.168.1.165");

        // Rack / nozzle details
        assert_eq!(st.nozzle_rack.exist_mask, 3);
        assert_eq!(st.nozzle_rack.tar_id, 16);
        assert_eq!(st.nozzle_rack.toolhead[0].sn, "NZ001");
        assert!((st.nozzle_rack.toolhead[0].wear - 12.5).abs() < 0.01);

        // Airduct, FilaSwitch, Plate, ExtTool
        assert!(st.airduct.supported);
        assert_eq!(st.airduct.mode_cur, 1);
        assert_eq!(st.airduct.modes.len(), 2);
        assert_eq!(st.airduct.parts[0].id, 1);
        assert_eq!(st.airduct.parts[0].part_type, 1);
        assert_eq!(st.airduct.parts[0].state, 80);
        assert_eq!(st.airduct.parts[0].range_end, 100);

        assert!(st.fila_switch.installed);
        assert_eq!(st.fila_switch.in_b, None);
        assert_eq!(st.fila_switch.in_a, Some((0, 1)));
        assert_eq!(st.fila_switch.out_b_extruder, Some(0));
        assert_eq!(st.fila_switch.out_a_extruder, Some(1));

        assert_eq!(st.plate.cur_id, "textured_pei");
        assert_eq!(st.ext_tool.tool_type, "LB00");
        assert_eq!(st.ext_tool.laser_power, Some(40));

        // Camera / AI / Upgrade
        assert!(st.ipcam.tutk_ready());
        assert!(st.ipcam.is_recording());
        assert!(st.ipcam.is_timelapse_enabled());
        assert_eq!(st.ipcam.tl_internal_free_kb, 1_048_576);
        assert!(st.xcam.spaghetti_detector);
        assert_eq!(st.xcam.halt_print_sensitivity, "medium");
        assert!(st.upgrade_state.has_new_version());
        assert_eq!(st.upgrade_state.new_ver_list.len(), 2);
        assert_eq!(st.upgrade_state.new_ver_list[0].new_ver, "01.03.00.00");

        // AMS + vir_slot + AMS 2 Pro bits
        let ams = parse_ams(h2c_json).unwrap();
        assert_eq!(ams.tray_exist_bits, 0xF);
        assert!(ams.is_tray_present(0, 0));
        assert!(ams.is_tray_present(0, 3));
        assert!(!ams.is_tray_present(1, 0));
        assert_eq!(ams.units[0].ams_type, 3);
        assert_eq!(ams.units[0].bound_extruder, 0xE);
        assert_eq!(ams.units[0].switch_input, 1);
        assert_eq!(ams.units[0].dry_filament, "PETG");
        assert_eq!(ams.units[0].dry_temperature, Some(65));
        assert_eq!(ams.trays[0].tray_uuid, "00112233445566778899AABBCCDDEEFF");
        assert_eq!(ams.trays[0].tag_uid, "AABBCCDDEEFF0011");
        assert_eq!(ams.trays[0].cali_idx, Some(1));
        assert_eq!(ams.trays[0].remain, Some(75));
        assert_eq!(ams.trays[0].remain_g, Some(750));
        assert_eq!(ams.vir_slots.len(), 2);
        assert_eq!(ams.vir_slots[0].id, 255);
        assert_eq!(ams.vir_slots[0].filament_type, "TPU");
        assert_eq!(ams.vir_slots[1].id, 254);
        assert_eq!(ams.vt_tray.as_ref().unwrap().filament_type, "TPU");
    }

    #[test]
    fn incremental_msg1_diff_merge_preserves_absent_fields() {
        let full = serde_json::json!({
            "print": {
                "command": "push_status",
                "msg": 0,
                "dev_id": "31B00A000000001",
                "gcode_state": "RUNNING",
                "mc_percent": 10,
                "layer_num": 5,
                "total_layer_num": 100,
                "fun": "10000000A0000000",
                "fun2": "2011FF",
                "device": {
                    "ctc": { "state": 2, "info": { "temp": 3932219 } },
                    "extruder": {
                        "state": 33042,
                        "info": [
                            { "id": 0, "temp": 1638450, "hnow": 0, "snow": 65535 },
                            { "id": 1, "temp": 16711935, "hnow": 1, "snow": 1 }
                        ]
                    }
                },
                "ipcam": { "tutk_server": "disable", "resolution": "1080p" }
            }
        });
        let mut st = MachineState::default();
        assert!(merge_push_status(&mut st, &full));
        assert_eq!(st.mc_percent, 10);
        assert!((st.chamber_temp_c - 59.0).abs() < 0.01);
        assert_eq!(st.extruders.extruders.len(), 2);
        assert!(!st.ipcam.tutk_ready());

        // Partial `msg: 1` diff updating only progress, extruder 0 temp, and tutk_server
        let delta = serde_json::json!({
            "print": {
                "command": "push_status",
                "msg": 1,
                "mc_percent": 25,
                "layer_num": 25,
                "device": {
                    "extruder": {
                        "info": [
                            { "id": 0, "temp": 14418140 }
                        ]
                    }
                },
                "ipcam": { "tutk_server": "enable" }
            }
        });
        assert!(merge_push_status(&mut st, &delta));
        // Updated fields changed:
        assert_eq!(st.mc_percent, 25);
        assert_eq!(st.layer_num, 25);
        assert!(st.ipcam.tutk_ready());
        // 14418140 = 0x00DC_00DC = 220/220°C on extruder 0:
        assert!((st.extruders.right().unwrap().temp_c - 220.0).abs() < 0.01);
        assert!((st.extruders.right().unwrap().target_temp_c - 220.0).abs() < 0.01);
        // Absent fields preserved (NOT zeroed!):
        assert_eq!(st.serial, "31B00A000000001");
        assert_eq!(st.gcode_state, "RUNNING");
        assert_eq!(st.total_layer_num, 100);
        assert!((st.chamber_temp_c - 59.0).abs() < 0.01);
        assert!((st.chamber_target_c - 60.0).abs() < 0.01);
        assert!(st.is_secured());
        assert!(st.supports_brtc());
        assert_eq!(st.ipcam.resolution, "1080p");
        assert_eq!(st.extruders.extruders.len(), 2);
        assert!((st.extruders.left().unwrap().temp_c - 255.0).abs() < 0.01);
    }

    #[test]
    fn all_new_command_builders_match_studio_protocol() {
        // Dual-nozzle & thermal
        let n1: Value = serde_json::from_str(&set_nozzle_temp_for(1, 1, 245)).unwrap();
        assert_eq!(n1["print"]["command"], "set_nozzle_temp");
        assert_eq!(n1["print"]["extruder_index"], 1);
        assert_eq!(n1["print"]["target_temp"], 245);

        let sel: Value = serde_json::from_str(&select_extruder(2, 1)).unwrap();
        assert_eq!(sel["print"]["command"], "select_extruder");
        assert_eq!(sel["print"]["extruder_index"], 1);

        let ext_len: Value = serde_json::from_str(&set_extrusion_length(3, 0, -15)).unwrap();
        assert_eq!(ext_len["print"]["command"], "set_extrusion_length");
        assert_eq!(ext_len["print"]["length"], -15);

        let ctt: Value = serde_json::from_str(&set_chamber_temp(4, 55)).unwrap();
        assert_eq!(ctt["print"]["command"], "set_ctt");
        assert_eq!(ctt["print"]["ctt_val"], 55);

        let duct: Value = serde_json::from_str(&set_airduct(5, 1, 0)).unwrap();
        assert_eq!(duct["print"]["command"], "set_airduct");
        assert_eq!(duct["print"]["modeId"], 1);
        assert_eq!(duct["print"]["submode"], 0);

        let rn: Value = serde_json::from_str(&refresh_nozzle(6)).unwrap();
        assert_eq!(rn["print"]["command"], "refresh_nozzle");

        let nm: Value = serde_json::from_str(&get_auto_nozzle_mapping(
            7,
            &[AutoNozzleGroup {
                id: 0,
                ext: 1,
                dia: 0.4,
                vol: "Standard".into(),
            }],
        ))
        .unwrap();
        assert_eq!(nm["print"]["command"], "get_auto_nozzle_mapping");
        assert_eq!(nm["print"]["version"], 1);
        assert_eq!(nm["print"]["group_info"][0]["vol"], "Standard");

        // AMS
        let chg: Value = serde_json::from_str(&ams_change_filament_extruder(
            8,
            true,
            0,
            2,
            220,
            230,
            Some(1),
        ))
        .unwrap();
        assert_eq!(chg["print"]["command"], "ams_change_filament");
        assert_eq!(chg["print"]["extruder_id"], 1);
        assert_eq!(chg["print"]["target"], 2);

        let fset: Value = serde_json::from_str(&ams_filament_setting(
            9,
            &AmsFilamentSetting {
                ams_id: 255,
                slot_id: 0,
                tray_info_idx: "GFA00".into(),
                setting_id: "GFSA00".into(),
                tray_color: "FFFFFFFF".into(),
                nozzle_temp_min: 190,
                nozzle_temp_max: 230,
                tray_type: "PLA".into(),
                ..Default::default()
            },
        ))
        .unwrap();
        assert_eq!(fset["print"]["command"], "ams_filament_setting");
        assert_eq!(fset["print"]["ams_id"], 255);
        assert_eq!(fset["print"]["tray_id"], 254); // Studio virtual-spool rule

        let uset: Value =
            serde_json::from_str(&ams_user_setting(10, -1, true, true, false)).unwrap();
        assert_eq!(uset["print"]["command"], "ams_user_setting");
        assert_eq!(uset["print"]["ams_id"], -1);

        let rfid: Value = serde_json::from_str(&ams_get_rfid(11, 1, 2)).unwrap();
        assert_eq!(rfid["print"]["command"], "ams_get_rfid");
        assert_eq!(rfid["print"]["slot_id"], 2);

        let ctrl: Value = serde_json::from_str(&ams_control(12, "abort")).unwrap();
        assert_eq!(ctrl["print"]["command"], "ams_control");
        assert_eq!(ctrl["print"]["param"], "abort");

        let rst: Value = serde_json::from_str(&ams_reset(13)).unwrap();
        assert_eq!(rst["print"]["command"], "ams_reset");

        // Motion & calibration
        let home: Value = serde_json::from_str(&back_to_center(14)).unwrap();
        assert_eq!(home["print"]["command"], "back_to_center");

        let jog: Value = serde_json::from_str(&xyz_ctrl(15, "X", -1, 1)).unwrap();
        assert_eq!(jog["print"]["command"], "xyz_ctrl");
        assert_eq!(jog["print"]["axis"], "X");
        assert_eq!(jog["print"]["dir"], -1);

        let cal: Value = serde_json::from_str(&calibration(16, 15)).unwrap();
        assert_eq!(cal["print"]["command"], "calibration");
        assert_eq!(cal["print"]["option"], 15);

        let cget: Value = serde_json::from_str(&extrusion_cali_get(
            17,
            &ExtrusionCaliGet {
                filament_id: "GFA00".into(),
                nozzle_diameter: "0.4".into(),
                extruder_id: Some(1),
                nozzle_id: Some("HS00-0.4".into()),
                ..Default::default()
            },
        ))
        .unwrap();
        assert_eq!(cget["print"]["command"], "extrusion_cali_get");
        assert_eq!(cget["print"]["extruder_id"], 1);

        let csel: Value = serde_json::from_str(&extrusion_cali_sel(
            18,
            &ExtrusionCaliSel {
                tray_id: 5,
                ams_id: 1,
                slot_id: 1,
                cali_idx: 2,
                filament_id: "GFA00".into(),
                nozzle_diameter: "0.4".into(),
                ..Default::default()
            },
        ))
        .unwrap();
        assert_eq!(csel["print"]["command"], "extrusion_cali_sel");
        assert_eq!(csel["print"]["cali_idx"], 2);

        let cset: Value = serde_json::from_str(&extrusion_cali_set(
            19,
            "0.4",
            &[ExtrusionCaliSetItem {
                tray_id: 5,
                extruder_id: 0,
                nozzle_id: "HS00-0.4".into(),
                nozzle_diameter: "0.4".into(),
                ams_id: 1,
                slot_id: 1,
                filament_id: "GFA00".into(),
                setting_id: "GFSA00".into(),
                name: "PLA".into(),
                k_value: "0.025".into(),
                n_coef: "0.0".into(),
                cali_idx: Some(1),
                ..Default::default()
            }],
        ))
        .unwrap();
        assert_eq!(cset["print"]["command"], "extrusion_cali_set");
        assert_eq!(cset["print"]["filaments"][0]["k_value"], "0.025");

        let cdel: Value = serde_json::from_str(&extrusion_cali_del(
            20,
            &ExtrusionCaliDel {
                extruder_id: 0,
                nozzle_id: "HS00-0.4".into(),
                filament_id: "GFA00".into(),
                cali_idx: 1,
                nozzle_diameter: "0.4".into(),
                ..Default::default()
            },
        ))
        .unwrap();
        assert_eq!(cdel["print"]["command"], "extrusion_cali_del");
        assert_eq!(cdel["print"]["cali_idx"], 1);

        let fcali: Value = serde_json::from_str(&flowrate_cali(
            21,
            &[FlowrateCaliItem {
                tray_id: 0,
                bed_temp: 60,
                filament_id: "GFA00".into(),
                setting_id: "GFSA00".into(),
                nozzle_temp: 220,
                def_flow_ratio: "0.98".into(),
                max_volumetric_speed: "12.0".into(),
                extruder_id: 0,
                ams_id: 0,
                slot_id: 0,
                nozzle_diameter: "0.4".into(),
            }],
        ))
        .unwrap();
        assert_eq!(fcali["print"]["command"], "flowrate_cali");
        assert_eq!(fcali["print"]["nozzle_diameter"], "0.4");

        let fget: Value = serde_json::from_str(&flowrate_get_result(22, "0.4")).unwrap();
        assert_eq!(fget["print"]["command"], "flowrate_get_result");

        // Options, AI, camera, liveview, upgrade, system
        let popt: Value = serde_json::from_str(&print_option(
            23,
            &PrintOptionCmd {
                auto_switch_filament: Some(true),
                ..Default::default()
            },
        ))
        .unwrap();
        assert_eq!(popt["print"]["command"], "print_option");
        assert_eq!(popt["print"]["auto_switch_filament"], true);
        assert!(popt["print"].get("sound_enable").is_none());

        let xcam: Value = serde_json::from_str(&xcam_control_set(
            24,
            "printing_monitor",
            true,
            true,
            Some("medium"),
        ))
        .unwrap();
        assert_eq!(xcam["xcam"]["command"], "xcam_control_set");
        assert_eq!(xcam["xcam"]["control"], true);
        assert_eq!(xcam["xcam"]["enable"], true);
        assert_eq!(xcam["xcam"]["halt_print_sensitivity"], "medium");

        let rec: Value = serde_json::from_str(&ipcam_record_set(25, true)).unwrap();
        assert_eq!(rec["camera"]["command"], "ipcam_record_set");
        assert_eq!(rec["camera"]["control"], "enable");

        let tl: Value = serde_json::from_str(&ipcam_timelapse(26, false)).unwrap();
        assert_eq!(tl["camera"]["command"], "ipcam_timelapse");
        assert_eq!(tl["camera"]["control"], "disable");

        let res: Value = serde_json::from_str(&ipcam_resolution_set(27, "1080p")).unwrap();
        assert_eq!(res["camera"]["command"], "ipcam_resolution_set");
        assert_eq!(res["camera"]["resolution"], "1080p");

        let media: Value =
            serde_json::from_str(&ipcam_get_media_info(28, "internal", 150)).unwrap();
        assert_eq!(media["camera"]["command"], "ipcam_get_media_info");
        assert_eq!(
            media["camera"]["sub_command"],
            "is_timelapse_storage_enough"
        );
        assert_eq!(media["camera"]["total_layer"], 150);

        let lv: Value = serde_json::from_str(&liveview_prepare(
            29, "auth1", "pass1", "us", "enc_blob", true,
        ))
        .unwrap();
        assert_eq!(lv["liveview"]["command"], "prepare");
        assert_eq!(lv["liveview"]["ttcode_enc"], "enc_blob");
        assert!(lv["liveview"].get("ttcode").is_none());

        let hist: Value = serde_json::from_str(&upgrade_get_history(30)).unwrap();
        assert_eq!(hist["upgrade"]["command"], "get_history");

        let uconf: Value = serde_json::from_str(&upgrade_confirm(31)).unwrap();
        assert_eq!(uconf["upgrade"]["command"], "upgrade_confirm");
        assert_eq!(uconf["upgrade"]["src_id"], 1);

        let ucons: Value = serde_json::from_str(&upgrade_consistency_confirm(32)).unwrap();
        assert_eq!(ucons["upgrade"]["command"], "consistency_confirm");

        let ustart: Value = serde_json::from_str(&upgrade_start(
            33,
            "https://example.invalid/fw.sig",
            "ota",
            "01.03.00.00",
        ))
        .unwrap();
        assert_eq!(ustart["upgrade"]["command"], "start");
        assert_eq!(ustart["upgrade"]["module"], "ota");

        let uwtm: Value = serde_json::from_str(&upgrade_wtm(34, "wtm_all")).unwrap();
        assert_eq!(uwtm["upgrade"]["command"], "wtm_upgrade");
        assert_eq!(uwtm["upgrade"]["module"], "wtm_all");

        let ac: Value = serde_json::from_str(&system_get_access_code(35)).unwrap();
        assert_eq!(ac["system"]["command"], "get_access_code");

        let uiop: Value = serde_json::from_str(&system_uiop(36, "03008011")).unwrap();
        assert_eq!(uiop["system"]["command"], "uiop");
        assert_eq!(uiop["system"]["name"], "print_error");
        assert_eq!(uiop["system"]["action"], "close");
        assert_eq!(uiop["system"]["err"], "03008011");

        let door: Value = serde_json::from_str(&system_set_door_stat(37, 2)).unwrap();
        assert_eq!(door["system"]["command"], "set_door_stat");
        assert_eq!(door["system"]["config"], 2);

        let cache: Value = serde_json::from_str(&system_print_cache_set(38, true)).unwrap();
        assert_eq!(cache["system"]["command"], "print_cache_set");
        assert_eq!(cache["system"]["config"], true);
    }

    #[test]
    fn pause_resume_stop_match_studio() {
        for (builder, cmd) in [
            (pause as fn(u64) -> String, "pause"),
            (resume, "resume"),
            (stop, "stop"),
        ] {
            let v: Value = serde_json::from_str(&builder(20001)).unwrap();
            assert_eq!(v["print"]["command"], cmd);
            assert_eq!(v["print"]["param"], "");
            assert_eq!(v["print"]["sequence_id"], "20001");
        }
        let speed: Value = serde_json::from_str(&print_speed(20002, 2)).unwrap();
        assert_eq!(speed["print"]["command"], "print_speed");
        assert_eq!(speed["print"]["param"], "2");
        let light: Value = serde_json::from_str(&chamber_light(20003, true)).unwrap();
        assert_eq!(light["system"]["command"], "ledctrl");
        assert_eq!(light["system"]["led_node"], "chamber_light");
        assert_eq!(light["system"]["led_mode"], "on");
        assert_eq!(light["system"]["loop_times"], 1);
        assert_eq!(light["system"]["interval_time"], 1000);
        let light2: Value = serde_json::from_str(&chamber_light2(20004, false)).unwrap();
        assert_eq!(light2["system"]["led_node"], "chamber_light2");
        assert_eq!(light2["system"]["led_mode"], "off");
    }

    #[test]
    fn lights_report_second_bar_counts_as_on() {
        let json = r#"{
            "print": {
                "command": "push_status",
                "lights_report": [{"node": "chamber_light2", "mode": "on"}]
            }
        }"#;
        assert!(parse_push_status(json).unwrap().chamber_light_on);
    }

    #[test]
    fn parses_progress_and_hms() {
        let json = r#"{
            "print": {
                "command": "push_status",
                "nozzle_temper": 0,
                "bed_temper": 0,
                "mc_percent": 42,
                "layer_num": 12,
                "total_layer_num": 80,
                "mc_remaining_time": 35,
                "gcode_state": "RUNNING",
                "wifi_signal": "-44dBm",
                "hms": [{"attr": 117440768, "code": 65537}]
            }
        }"#;
        let st = parse_push_status(json).unwrap();
        assert_eq!(st.mc_percent, 42);
        assert_eq!(st.layer_num, 12);
        assert_eq!(st.total_layer_num, 80);
        assert_eq!(st.mc_remaining_time_min, 35);
        assert_eq!(st.gcode_state, "RUNNING");
        assert_eq!(st.wifi_signal, "-44dBm");
        assert_eq!(st.hms.len(), 1);
        assert_eq!(st.hms[0].long_error_code(), "0700010000010001");
    }

    #[test]
    fn parse_ams_reads_humidity() {
        let json = r#"{
            "print": {
                "ams": {
                    "tray_now": "1",
                    "humidity": "2",
                    "ams": [{
                        "id": "0",
                        "humidity": "3",
                        "tray": [
                            {"id": "0", "tray_type": "PLA", "tray_color": "FFFFFFFF", "remain": 80, "humidity": "4"}
                        ]
                    }]
                }
            }
        }"#;
        let ams = parse_ams(json).unwrap();
        assert_eq!(ams.humidity, Some(3));
        assert_eq!(ams.trays[0].humidity, Some(4));
        assert_eq!(ams.units.len(), 1);
        assert_eq!(ams.units[0].humidity, Some(3));
    }

    #[test]
    fn parses_full_push_status_fixture() {
        let json = include_str!("../tests/fixtures/push_status_full.json");
        let st = parse_push_status(json).unwrap();
        assert_eq!(st.serial, "01P00AFAKE00001");
        assert!((st.nozzle_target_c - 220.0).abs() < 0.01);
        assert!((st.bed_target_c - 65.0).abs() < 0.01);
        assert!((st.chamber_temp_c - 35.0).abs() < 0.01);
        assert_eq!(st.cooling_fan, 8);
        assert_eq!(st.aux_fan, 10);
        assert_eq!(st.chamber_fan, 0);
        assert_eq!(st.heatbreak_fan, 15);
        assert_eq!(st.spd_lvl, 2);
        assert_eq!(st.spd_mag, 100);
        assert_eq!(st.print_error, 0);
        assert_eq!(st.mc_print_stage, "2");
        assert_eq!(st.gcode_file, "cube.gcode");
        assert_eq!(st.job_id, "123456");
        assert!(st.chamber_light_on);
        assert_eq!(st.wifi_signal, "-44dBm");
        assert_eq!(st.hms.len(), 1);
        let ams = parse_ams(json).unwrap();
        assert_eq!(ams.trays.len(), 1);
        assert_eq!(ams.trays[0].tray_info_idx, "GFA00");
        assert!((ams.unit_temp.unwrap() - 28.5).abs() < 0.01);
        let vt = ams.vt_tray.expect("vt_tray");
        assert_eq!(vt.id, 254);
        assert_eq!(vt.filament_type, "PLA");
        assert_eq!(vt.tray_info_idx, "GFA00");
    }

    #[test]
    fn set_bed_nozzle_fan_match_studio() {
        let bed: Value = serde_json::from_str(&set_bed_temp(20010, 65)).unwrap();
        assert_eq!(bed["print"]["command"], "set_bed_temp");
        assert_eq!(bed["print"]["temp"], 65);
        let nozzle: Value = serde_json::from_str(&set_nozzle_temp(20011, 220)).unwrap();
        assert_eq!(nozzle["print"]["command"], "set_nozzle_temp");
        assert_eq!(nozzle["print"]["target_temp"], 220);
        assert_eq!(nozzle["print"]["extruder_index"], 0);
        let fan: Value = serde_json::from_str(&set_fan(20012, 1, 128)).unwrap();
        assert_eq!(fan["print"]["command"], "set_fan");
        assert_eq!(fan["print"]["fan_index"], 1);
        assert_eq!(fan["print"]["speed"], 128);
    }

    #[test]
    fn ams_change_filament_load_and_unload() {
        let load: Value =
            serde_json::from_str(&ams_change_filament(1, true, 0, 1, 220, 220)).unwrap();
        assert_eq!(load["print"]["command"], "ams_change_filament");
        assert_eq!(load["print"]["target"], 1);
        assert_eq!(load["print"]["slot_id"], 1);
        assert_eq!(load["print"]["ams_id"], 0);
        let unload: Value =
            serde_json::from_str(&ams_change_filament(2, false, 0, 0, 0, 0)).unwrap();
        assert_eq!(unload["print"]["target"], 255);
        assert_eq!(unload["print"]["slot_id"], 255);
    }

    #[test]
    fn hms_dismiss_and_skip_objects_match_studio() {
        let resume: Value =
            serde_json::from_str(&hms_resume(3, "0700010000010001", "123456")).unwrap();
        assert_eq!(resume["print"]["command"], "resume");
        assert_eq!(resume["print"]["err"], "0700010000010001");
        assert_eq!(resume["print"]["param"], "reserve");
        assert_eq!(resume["print"]["job_id"], "123456");
        let ignore: Value = serde_json::from_str(&hms_ignore(4, "e", "j")).unwrap();
        assert_eq!(ignore["print"]["command"], "ignore");
        let stop: Value = serde_json::from_str(&hms_stop(5, "e", "j")).unwrap();
        assert_eq!(stop["print"]["command"], "stop");
        let skip: Value = serde_json::from_str(&skip_objects(6, &[1, 2])).unwrap();
        assert_eq!(skip["print"]["command"], "skip_objects");
        assert_eq!(
            skip["print"]["obj_list"].as_array().map(|a| a.len()),
            Some(2)
        );
    }

    #[test]
    fn project_file_opts_flags() {
        let opts = ProjectFileOpts {
            bed_leveling: true,
            flow_cali: false,
            vibration_cali: true,
            layer_inspect: false,
            timelapse: true,
        };
        let json = project_file_with_ams_opts(9, "cube.gcode.3mf", "cube", 1, &[], opts);
        let v: Value = serde_json::from_str(&json).unwrap();
        assert_eq!(v["print"]["bed_leveling"], true);
        assert_eq!(v["print"]["flow_cali"], false);
        assert_eq!(v["print"]["vibration_cali"], true);
        assert_eq!(v["print"]["layer_inspect"], false);
        assert_eq!(v["print"]["timelapse"], true);
        assert_eq!(v["print"]["url"], "ftp://cube.gcode.3mf");
        let cloud = project_file_cloud_opts(
            9,
            "cube.gcode.3mf",
            "cube",
            1,
            "https://cdn.example/cube.gcode.3mf",
            "d41d8cd98f00b204e9800998ecf8427e",
            &[],
            opts,
        );
        let c: Value = serde_json::from_str(&cloud).unwrap();
        assert_eq!(c["print"]["timelapse"], true);
        assert!(c["print"]["url"].as_str().unwrap().starts_with("https://"));
    }

    #[test]
    fn parse_ams_two_units_humidity_temp_dry() {
        let json = include_str!("../tests/fixtures/ams_two_pro.json");
        let ams = parse_ams(json).unwrap();
        assert_eq!(ams.units.len(), 2);
        assert_eq!(ams.units[0].id, 0);
        assert_eq!(ams.units[0].humidity, Some(2));
        assert_eq!(ams.units[0].humidity_percent, Some(28));
        assert!((ams.units[0].temp.unwrap() - 32.5).abs() < 0.01);
        assert_eq!(ams.units[0].dry_time_min, Some(90));
        assert_eq!(ams.units[0].dry_status, 2);
        assert_eq!(ams.units[0].ams_type, 3);
        assert_eq!(ams.units[0].display_name(), "AMS 2 Pro(1)");
        assert!(ams.units[0].is_drying());
        assert_eq!(ams.units[1].id, 1);
        assert_eq!(ams.units[1].ams_type, 3);
        assert_eq!(ams.units[1].display_name(), "AMS 2 Pro(2)");
        assert_eq!(ams.units[1].humidity, Some(4));
        assert_eq!(ams.units[1].humidity_percent, Some(55));
        assert!((ams.units[1].temp.unwrap() - 27.0).abs() < 0.01);
        assert_eq!(ams.units[1].dry_time_min, None);
        assert!(!ams.units[1].is_drying());
        assert_eq!(ams.humidity, Some(2));
        assert!((ams.unit_temp.unwrap() - 32.5).abs() < 0.01);
        assert_eq!(ams.trays.len(), 8);
    }

    #[test]
    fn parse_ams_skips_empty_block() {
        assert!(parse_ams(r#"{"print":{"command":"push_status"}}"#).is_none());
        assert!(parse_ams(r#"{"print":{"command":"push_status","ams":{"ams":[]}}}"#).is_none());
    }

    #[test]
    fn ams_filament_drying_matches_studio_fields() {
        let start: Value = serde_json::from_str(&ams_filament_drying(
            20020,
            1,
            AMS_DRY_MODE_ON_TIME,
            "PLA",
            55,
            8,
            true,
            30,
        ))
        .unwrap();
        assert_eq!(start["print"]["command"], "ams_filament_drying");
        assert_eq!(start["print"]["ams_id"], 1);
        assert_eq!(start["print"]["mode"], AMS_DRY_MODE_ON_TIME);
        assert_eq!(start["print"]["filament"], "PLA");
        assert_eq!(start["print"]["temp"], 55);
        assert_eq!(start["print"]["duration"], 8);
        assert_eq!(start["print"]["humidity"], 0);
        assert_eq!(start["print"]["rotate_tray"], true);
        assert_eq!(start["print"]["cooling_temp"], 30);
        let stop: Value = serde_json::from_str(&ams_filament_drying(
            20021,
            1,
            AMS_DRY_MODE_OFF,
            "",
            0,
            0,
            false,
            0,
        ))
        .unwrap();
        assert_eq!(stop["print"]["mode"], AMS_DRY_MODE_OFF);
        let estop: Value = serde_json::from_str(&auto_stop_ams_dry(20022)).unwrap();
        assert_eq!(estop["print"]["command"], "auto_stop_ams_dry");
    }

    #[test]
    fn parse_h2c_holder_and_nozzle_rack() {
        let json = include_str!("../tests/fixtures/h2c_holder.json");
        let st = parse_push_status(json).unwrap();
        assert!(st.nozzle_rack.supported);
        assert_eq!(st.nozzle_rack.status, 0);
        assert_eq!(st.nozzle_rack.position, 1);
        assert_eq!(st.nozzle_rack.status_label(), "Idle");
        assert_eq!(st.nozzle_rack.position_label(), "Row A raised");
        assert_eq!(st.nozzle_rack.toolhead.len(), 2);
        assert_eq!(st.nozzle_rack.rack.len(), 6);
        assert_eq!(st.nozzle_rack.rack[0].id, 0);
        assert!((st.nozzle_rack.rack[0].diameter - 0.2).abs() < 0.01);
        assert_eq!(st.nozzle_rack.rack[5].id, 5);
    }

    #[test]
    fn empty_holder_without_slots_is_supported() {
        let st = parse_push_status(r#"{"print":{"command":"push_status","device":{"holder":{}}}}"#)
            .unwrap();
        assert!(st.nozzle_rack.supported);
        assert!(st.nozzle_rack.toolhead.is_empty());
        assert!(st.nozzle_rack.rack.is_empty());
        assert!(!st.nozzle_rack.reports_slots());
    }

    #[test]
    fn nozzle_rack_commands_match_studio() {
        let home: Value = serde_json::from_str(&nozzle_holder_ctrl(9, 0)).unwrap();
        assert_eq!(home["print"]["command"], "nozzle_holder_ctrl");
        assert_eq!(home["print"]["action"], 0);
        let a: Value = serde_json::from_str(&nozzle_holder_ctrl(10, 1)).unwrap();
        assert_eq!(a["print"]["action"], 1);
        let b: Value = serde_json::from_str(&nozzle_holder_ctrl(11, 2)).unwrap();
        assert_eq!(b["print"]["action"], 2);
        let read: Value = serde_json::from_str(&holder_nozzle_refresh(12, 16)).unwrap();
        assert_eq!(read["print"]["command"], "holder_nozzle_refresh");
        assert_eq!(read["print"]["id"], 16);
        let all: Value = serde_json::from_str(&holder_nozzle_refresh(13, 0xff)).unwrap();
        assert_eq!(all["print"]["id"], 255);
        let confirm: Value = serde_json::from_str(&nozzle_info_confirm(14, 0xff)).unwrap();
        assert_eq!(confirm["print"]["command"], "nozzle_info_confirm");
        assert_eq!(confirm["print"]["id"], 255);
    }

    #[test]
    fn mqtt_report_zero_print_error_is_not_rejection() {
        let push = include_str!("../tests/fixtures/push_status_full.json");
        assert!(!mqtt_report_rejected(push));
        assert!(mqtt_report_rejected(
            r#"{"print":{"command":"nozzle_holder_ctrl","result":"fail"}}"#
        ));
        assert!(mqtt_report_rejected(
            r#"{"print":{"print_error": 83951622}}"#
        ));
        assert!(!mqtt_report_rejected(
            r#"{"print":{"print_error": 0,"result":"success"}}"#
        ));
        assert!(mqtt_report_rejected(
            r#"{"liveview":{"command":"prepare","err_code":84033543,"sequence_id":"21143"}}"#
        ));
    }

    #[test]
    fn auto_nozzle_mapping_v0_and_reply_and_cfg_bit42_and_plate_idx() {
        assert_eq!(PHYSICAL_EXTRUDER_RIGHT, 0);
        assert_eq!(PHYSICAL_EXTRUDER_LEFT, 1);
        assert_eq!(VORTEX_RACK_POS_BASE, 0x10);

        let params = AutoNozzleMappingV0Params {
            calibration: 1,
            extrude_cali_manual_mode: 0,
            filament_seq: vec![1, 2],
            ams_slots: vec![(0, 0x0000), (1, 0x0001)],
            fila_info: vec![AutoNozzleFilaInfo {
                id: 1,
                direction: 0,
                group: 0,
                nozzle_d: "0.4".into(),
                nozzle_v: "1".into(),
                cate: "PLA".into(),
                color: "00AE42FF".into(),
            }],
            nozzle_info: vec![AutoNozzlePhysicalInfo {
                pos: PHYSICAL_EXTRUDER_RIGHT,
                nozzle_d: "0.4".into(),
                nozzle_v: "1".into(),
                wear: 0.0,
                cate: "PLA".into(),
                color: "00AE42FF".into(),
            }],
        };
        let req: Value = serde_json::from_str(&get_auto_nozzle_mapping_v0(42, &params)).unwrap();
        assert_eq!(req["print"]["command"], "get_auto_nozzle_mapping");
        assert_eq!(req["print"]["calibration"], 1);
        assert_eq!(req["print"]["nozzle_info"][0]["pos"], 0);
        assert_eq!(req["print"]["ams_mapping"].as_array().unwrap().len(), 33);

        let reply_raw = r#"{"print":{"command":"get_auto_nozzle_mapping","sequence_id":"42","version":1,"errno":0,"result":"success","mapping":[16,1,17]}}"#;
        let parsed = parse_auto_nozzle_mapping_reply(reply_raw).unwrap();
        assert!(parsed.is_ok());
        assert_eq!(parsed.version, 1);
        assert_eq!(parsed.mapping, vec![16, 1, 17]);

        // push_status: plate_idx, print.mapping, and print.cfg bit 42 (0x40000000000)
        let push = r#"{"print":{"command":"push_status","plate_idx":2,"mapping":[0,1,255],"cfg":"40000000000"}}"#;
        let st = parse_push_status(push).unwrap();
        assert_eq!(st.plate_idx, Some(2));
        assert_eq!(st.print_job_filament_mapping, vec![0, 1, 255]);
        assert!(st.cfg_bit(42));
        assert!(st.supports_liveview_preview());
        assert!(st.ipcam.liveview_preview);
    }
}
