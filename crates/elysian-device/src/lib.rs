#![forbid(unsafe_code)]

use std::future::Future;

use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum DeviceError {
    #[error("{0}")]
    Message(String),
    #[error("not implemented")]
    NotImplemented,
}

/// HMS message severity (`DevHMS.h::HMSMessageLevel`).
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
pub enum HmsSeverity {
    #[default]
    Unknown = 0,
    Fatal = 1,
    Serious = 2,
    Common = 3,
    Info = 4,
}

impl HmsSeverity {
    pub fn from_level(level: u16) -> Self {
        match level {
            1 => Self::Fatal,
            2 => Self::Serious,
            3 => Self::Common,
            4 => Self::Info,
            _ => Self::Unknown,
        }
    }

    /// Severity encoded in `print_error` nibble `(print_error >> 12) & 0xF`
    /// (`DeviceErrorDialog::parse_error_level`: `0x4` Error, `0x8` Warning, `0xC` Info).
    pub fn from_print_error(print_error: u32) -> Self {
        match (print_error >> 12) & 0xF {
            0x4 => Self::Fatal,
            0x8 => Self::Serious,
            0xC => Self::Info,
            _ => Self::Unknown,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Fatal => "Fatal",
            Self::Serious => "Warning",
            Self::Common => "Common",
            Self::Info => "Info",
            Self::Unknown => "Unknown",
        }
    }
}

/// One HMS `{attr,code}` pair from MQTT `print.hms` (C++ `DevHMSItem`).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct HmsCode {
    pub attr: u32,
    pub code: u32,
}

impl HmsCode {
    pub fn module_id(self) -> u8 {
        ((self.attr >> 24) & 0xFF) as u8
    }

    pub fn module_num(self) -> u8 {
        ((self.attr >> 16) & 0xFF) as u8
    }

    pub fn part_id(self) -> u8 {
        ((self.attr >> 8) & 0xFF) as u8
    }

    pub fn reserved(self) -> u8 {
        (self.attr & 0xFF) as u8
    }

    pub fn msg_level(self) -> u16 {
        ((self.code >> 16) & 0xFFFF) as u16
    }

    pub fn msg_code(self) -> u16 {
        (self.code & 0xFFFF) as u16
    }

    pub fn severity(self) -> HmsSeverity {
        HmsSeverity::from_level(self.msg_level())
    }

    /// C++ `DevHMSItem::get_long_error_code` (`%02X%02X%02X%02X00%02X%04X`).
    pub fn long_error_code(self) -> String {
        let module_id = self.module_id();
        let module_num = self.module_num();
        let part_id = self.part_id();
        let reserved = self.reserved();
        let msg_level = (self.code >> 16) & 0xFF;
        let msg_code = self.msg_code();
        format!(
            "{module_id:02X}{module_num:02X}{part_id:02X}{reserved:02X}00{msg_level:02X}{msg_code:04X}"
        )
    }

    /// Dashed human-facing code (`XXXX-XXXX-XXXX-XXXX`).
    pub fn dashed_error_code(self) -> String {
        let long = self.long_error_code();
        format!(
            "{}-{}-{}-{}",
            &long[0..4],
            &long[4..8],
            &long[8..12],
            &long[12..16]
        )
    }
}

/// SD card presence state (`DevStorage.h::SdcardState`, `aux` bits 12..14 or `home_flag` bits 8..10).
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
pub enum SdcardState {
    #[default]
    NoSdcard = 0,
    Normal = 1,
    Abnormal = 2,
    ReadOnly = 3,
}

impl SdcardState {
    pub fn from_bits(bits: u8) -> Self {
        match bits & 0x3 {
            1 => Self::Normal,
            2 => Self::Abnormal,
            3 => Self::ReadOnly,
            _ => Self::NoSdcard,
        }
    }
}

/// Per-extruder state from `print.device.extruder.info[]` (`ExtderSystemParser::ParseV2_0`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct ExtruderInfo {
    /// Physical extruder id (`0` = right / main on H2C/H2D, `1` = left / deputy).
    pub id: u8,
    /// Actual nozzle temperature °C (`temp` bits 0..16).
    pub temp_c: f32,
    /// Target nozzle temperature °C (`temp` bits 16..32).
    pub target_temp_c: f32,
    /// `info` bit 1: filament present in extruder.
    pub has_filament: bool,
    /// `info` bit 2: filament present in buffer.
    pub buffer_has_filament: bool,
    /// `info` bit 3: nozzle physically mounted.
    pub has_nozzle: bool,
    /// `stat` bits 0..16: AMS / filament-change step.
    pub ams_stat: u16,
    /// `stat` bits 16..32: RFID state.
    pub rfid_stat: u16,
    /// Current / previous / target nozzle id (`hnow` / `hpre` / `htar`).
    pub hnow: i32,
    pub hpre: i32,
    pub htar: i32,
    /// Packed AMS/slot (`bits 8..16` = AMS id, `bits 0..8` = slot; `0xffff` = none).
    pub snow: u16,
    pub spre: u16,
    pub star: u16,
    /// Z offset bias (`z_bias`).
    pub z_bias: f32,
    /// Filament backup groups (`filam_bak`).
    #[serde(default)]
    pub filam_bak: Vec<u32>,
}

impl ExtruderInfo {
    /// Decode a packed `snow`/`spre`/`star` word into `(ams_id, slot_id)`. Returns `None` for `0xffff`.
    pub fn decode_slot(packed: u16) -> Option<(u8, u8)> {
        if packed == 0xFFFF {
            None
        } else {
            Some(((packed >> 8) as u8, (packed & 0xFF) as u8))
        }
    }

    pub fn snow_slot(&self) -> Option<(u8, u8)> {
        Self::decode_slot(self.snow)
    }

    pub fn spre_slot(&self) -> Option<(u8, u8)> {
        Self::decode_slot(self.spre)
    }

    pub fn star_slot(&self) -> Option<(u8, u8)> {
        Self::decode_slot(self.star)
    }
}

/// Dual-/multi-extruder system state from `print.device.extruder` (`DevExtderSystem`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct ExtruderSystemState {
    /// Raw packed `device.extruder.state` word.
    pub raw_state: u32,
    /// Bits 0..4: number of physical extruders (1 on P2S, 2 on H2C/H2D/X2D).
    pub total_count: u8,
    /// Bits 4..8: currently active extruder index (`0xF` while switching).
    pub current_extruder: u8,
    /// Bits 8..12: target extruder index.
    pub target_extruder: u8,
    /// Bits 12..15: extruder switch FSM state.
    pub switch_state: u8,
    /// Bits 15..19: extruder currently loading filament.
    pub loading_extruder: u8,
    /// Bit 19: busy loading/unloading.
    pub busy_loading: bool,
    /// Per-extruder records sorted by `id` (`0` = Right, `1` = Left).
    #[serde(default)]
    pub extruders: Vec<ExtruderInfo>,
}

impl ExtruderSystemState {
    pub fn is_dual(&self) -> bool {
        self.total_count >= 2 || self.extruders.len() >= 2
    }

    pub fn extruder(&self, id: u8) -> Option<&ExtruderInfo> {
        self.extruders.iter().find(|e| e.id == id)
    }

    pub fn active(&self) -> Option<&ExtruderInfo> {
        self.extruder(self.current_extruder)
            .or_else(|| self.extruders.first())
    }

    /// Physical extruder `0` (Right nozzle on H2C/H2D).
    pub fn right(&self) -> Option<&ExtruderInfo> {
        self.extruder(0)
    }

    /// Physical extruder `1` (Left nozzle on H2C/H2D).
    pub fn left(&self) -> Option<&ExtruderInfo> {
        self.extruder(1)
    }
}

/// Airduct mode definition (`print.device.airduct.modeList[]`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct AirductMode {
    pub mode_id: i32,
    #[serde(default)]
    pub ctrl: Vec<i32>,
    #[serde(default)]
    pub off: Vec<i32>,
}

/// Airduct part (`print.device.airduct.parts[]`, `DevFan::ParseV3_0`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct AirductPart {
    /// Part id (`id >> 4 & 0xFF`).
    pub id: u8,
    /// Part type (`id & 0xF`).
    pub part_type: u8,
    /// Raw `id` word from firmware.
    pub raw_id: i32,
    pub func: i32,
    pub state: u8,
    pub tar_state: u8,
    pub range_start: u16,
    pub range_end: u16,
}

/// Airduct subsystem state (`print.device.airduct`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct AirductState {
    pub supported: bool,
    pub version: i32,
    pub mode_cur: i32,
    pub mode_func: i32,
    pub mode_visible: u32,
    pub sub_mode: i32,
    pub sub_func: i32,
    pub sub_visible: u32,
    #[serde(default)]
    pub modes: Vec<AirductMode>,
    #[serde(default)]
    pub parts: Vec<AirductPart>,
}

/// Filament Track Switch state (`print.device.fila_switch`, `DevFilaSwitch`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct FilaSwitchState {
    /// True when `aux` bit 29 is set or `device.fila_switch` was reported.
    pub installed: bool,
    /// Input B (`in[0]`): `(ams_id, slot_id)` or `None` when `-1`.
    pub in_b: Option<(u8, u8)>,
    /// Input A (`in[1]`): `(ams_id, slot_id)` or `None` when `-1`.
    pub in_a: Option<(u8, u8)>,
    /// Output B (`out[0]`): extruder id or `None` when `0xE`.
    pub out_b_extruder: Option<u8>,
    /// Output A (`out[1]`): extruder id or `None` when `0xE`.
    pub out_a_extruder: Option<u8>,
    /// Calibration status (`stat`).
    pub stat: i32,
    /// Raw `info` bitfield (bit 0 = filament present at inputs).
    pub info_bits: u32,
}

/// Build plate metadata (`print.device.plate`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct PlateState {
    pub base: i32,
    pub mat: i32,
    pub cur_id: String,
    pub tar_id: String,
    pub cali2d_id: String,
}

/// Extension toolhead (laser / cutter / fan) state (`print.device.ext_tool` + `device.laser`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ExtToolState {
    /// Tool type code (`"CP00"` cutter, `"LB00"` laser, `"F000"` fan, or empty).
    pub tool_type: String,
    pub mount: i32,
    pub mount_3d: i32,
    pub calib: i32,
    pub low_prec: bool,
    pub th_temp: i32,
    pub laser_power: Option<i32>,
}

/// Camera subsystem telemetry (`print.ipcam`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct IpcamState {
    pub ipcam_dev: String,
    pub ipcam_record: String,
    pub timelapse: String,
    pub resolution: String,
    pub rtsp_url: String,
    pub liveview_preview: bool,
    pub cap_pic_enable: String,
    pub agora_service: String,
    pub tutk_server: String,
    pub brtc_service: String,
    pub mode_bits: u32,
    pub tl_store_path_type: i32,
    pub tl_internal_free_kb: u64,
    pub tl_internal_total_kb: u64,
    pub tl_external_free_kb: u64,
    pub tl_external_total_kb: u64,
    #[serde(default)]
    pub resolution_supported: Vec<String>,
}

impl IpcamState {
    pub fn tutk_ready(&self) -> bool {
        self.tutk_server.eq_ignore_ascii_case("enable")
    }

    pub fn is_recording(&self) -> bool {
        self.ipcam_record.eq_ignore_ascii_case("enable")
    }

    pub fn is_timelapse_enabled(&self) -> bool {
        self.timelapse.eq_ignore_ascii_case("enable")
    }
}

/// AI / vision monitoring telemetry (`print.xcam` + `print.xcam_status`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct XcamState {
    pub xcam_status: String,
    /// Legacy/NP bitfield `xcam.cfg`.
    pub cfg: u32,
    /// True once `print.xcam.cfg` was observed in a live report.
    #[serde(default)]
    pub cfg_present: bool,
    pub spaghetti_detector: bool,
    pub printing_monitor: bool,
    pub print_halt: bool,
    pub first_layer_inspector: bool,
    pub buildplate_marker_detector: bool,
    pub halt_print_sensitivity: String,
    pub allow_skip_parts: bool,
    /// H2C / NP `xcam.cfg` bit 13: nozzle clumping detection.
    #[serde(default)]
    pub nozzle_clumping_detector: bool,
    /// H2C / NP `xcam.cfg` bit 16: air printing detection.
    #[serde(default)]
    pub air_printing_detector: bool,
    /// H2C / NP `xcam.cfg` bit 10: purge chute pileup detection.
    #[serde(default)]
    pub purge_chute_pileup_detector: bool,
}

/// Live printer print-option flags parsed from `print.home_flag`, `print.xcam.cfg`,
/// and explicit `print.*` option fields (mirrors Studio `DevPrintOptions`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct PrintOptionsState {
    /// True once live option flags (`home_flag` / `xcam.cfg` / explicit fields) were parsed.
    pub parsed: bool,
    /// `home_flag` bit 4: step-loss / auto-recovery.
    pub auto_recovery: bool,
    /// `home_flag` bit 17: printer prompt sound.
    pub sound_enable: bool,
    /// `home_flag` bit 20: filament tangle detection.
    pub filament_tangle_detect: bool,
    /// `home_flag` bit 24 or `xcam.cfg` bit 13: nozzle blob / clumping detection.
    pub nozzle_blob_detect: bool,
    /// `xcam.cfg` bit 16 or `air_print_detect`: air printing detection.
    pub air_print_detect: bool,
    /// `home_flag` bit 10 or `auto_switch_filament`: AMS auto-refill / filament backup.
    pub auto_switch_filament: bool,
    /// `xcam.cfg` bit 10: purge chute pileup detection.
    pub purge_chute_pileup_detect: bool,
    /// `xcam.cfg` bit 21: foreign object detection on buildplate.
    pub fod_check: bool,
    /// `xcam.cfg` bit 22: print displacement detection.
    pub displacement_detect: bool,
    /// `xcam.cfg` bit 20: buildplate alignment detection.
    pub buildplate_align: bool,
}

/// One available firmware update entry from `print.upgrade_state.new_ver_list[]`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct UpgradeVersionItem {
    pub name: String,
    pub cur_ver: String,
    pub new_ver: String,
}

/// One hardware module version entry from `info.get_version` (`info.module[]`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ModuleVersionInfo {
    pub name: String,
    pub product_name: String,
    pub sw_ver: String,
    pub hw_ver: String,
    pub sn: String,
    pub visible: bool,
}

/// Firmware upgrade state (`print.upgrade_state` + `print.force_upgrade`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct UpgradeState {
    pub status: String,
    /// Parsed integer progress `0..=100` from `upgrade_state.progress`.
    pub progress: u8,
    pub progress_raw: String,
    pub message: String,
    pub module: String,
    pub sn: String,
    pub err_code: i32,
    pub consistency_request: bool,
    pub force_upgrade: bool,
    pub dis_state: i32,
    pub new_version_state: i32,
    pub ota_new_version_number: String,
    pub ams_new_version_number: String,
    pub ahb_new_version_number: String,
    pub ext_new_version_number: String,
    pub lower_limit: String,
    #[serde(default)]
    pub new_ver_list: Vec<UpgradeVersionItem>,
}

impl UpgradeState {
    pub fn has_new_version(&self) -> bool {
        self.new_version_state == 1
            || !self.ota_new_version_number.is_empty()
            || self
                .new_ver_list
                .iter()
                .any(|v| !v.new_ver.is_empty() && v.new_ver != v.cur_ver)
    }

    pub fn is_in_progress(&self) -> bool {
        matches!(
            self.status.as_str(),
            "DOWNLOADING"
                | "FLASHING"
                | "UPGRADE_REQUEST"
                | "PRE_FLASH_START"
                | "PRE_FLASH_SUCCESS"
        )
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MachineState {
    pub serial: String,
    pub name: String,
    pub online: bool,
    pub nozzle_temp_c: f32,
    pub bed_temp_c: f32,
    pub nozzle_target_c: f32,
    pub bed_target_c: f32,
    pub chamber_temp_c: f32,
    /// Chamber target temperature °C (`device.ctc.info.temp` hi16 or legacy `ctt`).
    #[serde(default)]
    pub chamber_target_c: f32,
    /// Chamber heater/CTC state (`device.ctc.state` bits 0..4).
    #[serde(default)]
    pub chamber_ctc_state: u8,
    /// Bed heater state (`device.bed.state`).
    #[serde(default)]
    pub bed_state: i32,
    pub cooling_fan: u8,
    pub aux_fan: u8,
    pub chamber_fan: u8,
    pub heatbreak_fan: u8,
    pub spd_lvl: u8,
    pub spd_mag: u16,
    pub print_error: u32,
    pub mc_print_stage: String,
    pub gcode_file: String,
    /// Active job / subtask title (`print.subtask_name`, e.g. `"Bucket PopCorn ClayFace"`).
    /// Kept separate from `MachineState::name` (the printer's device name).
    #[serde(default)]
    pub subtask_name: String,
    pub job_id: String,
    #[serde(default)]
    pub subtask_id: String,
    #[serde(default)]
    pub task_id: String,
    #[serde(default)]
    pub fail_reason: String,
    #[serde(default)]
    pub nozzle_diameter: String,
    #[serde(default)]
    pub nozzle_type: String,
    pub chamber_light_on: bool,
    /// Second chamber LED bar (`lights_report` node `"chamber_light2"` on H2/H2C).
    #[serde(default)]
    pub chamber_light2_on: bool,
    /// Skipped object IDs reported by firmware (`print.s_obj`).
    #[serde(default)]
    pub skipped_objects: Vec<u32>,
    /// Active plate index reported by firmware (`print.plate_idx`, 1-based).
    #[serde(default)]
    pub plate_idx: Option<u32>,
    /// Per-filament-index AMS slot mapping reported by firmware (`print.mapping`).
    #[serde(default)]
    pub print_job_filament_mapping: Vec<u16>,
    /// Live printer options parsed from `home_flag` / `xcam.cfg` / `print.*`.
    #[serde(default)]
    pub print_options: PrintOptionsState,
    /// Raw `print.fun` capability mask from `push_status`.
    pub fun: u64,
    /// Low 64 bits of `print.fun2` capability mask from `push_status`.
    #[serde(default)]
    pub fun2: u64,
    /// Full variable-length hex string of `print.fun2` (for bits >= 64).
    #[serde(default)]
    pub fun2_hex: String,
    /// NP `print.cfg` hex capability/configuration bitfield.
    #[serde(default)]
    pub cfg: u64,
    /// NP `print.aux` hex auxiliary bitfield.
    #[serde(default)]
    pub aux: u64,
    /// NP `print.stat` hex runtime status bitfield.
    #[serde(default)]
    pub stat: u64,
    /// `print.flag3` integer bitfield.
    #[serde(default)]
    pub flag3: u32,
    /// Legacy `print.home_flag` integer bitfield.
    #[serde(default)]
    pub home_flag: u32,
    /// True when NP (`cfg`/`fun`/`aux`/`stat`) protocol fields were seen.
    #[serde(default)]
    pub is_np: bool,
    /// `print.cali_version` (`None` = legacy K/N per tray; `Some(>=0)` = modern PA table).
    #[serde(default)]
    pub cali_version: Option<i32>,
    /// Printer Developer Mode is **on** when `fun` bit 29 is clear.
    pub developer_mode: bool,
    /// `print.mc_percent` (0–100).
    pub mc_percent: u8,
    /// `print.layer_num`.
    pub layer_num: u32,
    /// `print.total_layer_num`.
    pub total_layer_num: u32,
    /// `print.mc_remaining_time` (minutes).
    pub mc_remaining_time_min: u32,
    /// `print.gcode_state` (`IDLE`, `RUNNING`, `PAUSE`, …).
    pub gcode_state: String,
    /// `print.wifi_signal` (e.g. `-44dBm`).
    pub wifi_signal: String,
    /// Printer LAN IPv4 extracted from `print.net.info[].ip` (LE int) or `print.ipcam.rtsp_url`.
    #[serde(default)]
    pub lan_ip: String,
    pub hms: Vec<HmsCode>,
    /// Dual-/multi-extruder telemetry (`print.device.extruder`).
    #[serde(default)]
    pub extruders: ExtruderSystemState,
    /// H2C induction rack (`print.device.holder` + `print.device.nozzle`). Empty on P1/A1.
    #[serde(default)]
    pub nozzle_rack: NozzleRackState,
    /// Airduct / fan modes & parts (`print.device.airduct`).
    #[serde(default)]
    pub airduct: AirductState,
    /// Filament Track Switch (`print.device.fila_switch`).
    #[serde(default)]
    pub fila_switch: FilaSwitchState,
    /// Build plate metadata (`print.device.plate`).
    #[serde(default)]
    pub plate: PlateState,
    /// Extension toolhead (laser/cutter) state (`print.device.ext_tool` + `device.laser`).
    #[serde(default)]
    pub ext_tool: ExtToolState,
    /// Camera subsystem state (`print.ipcam`).
    #[serde(default)]
    pub ipcam: IpcamState,
    /// AI monitoring state (`print.xcam`).
    #[serde(default)]
    pub xcam: XcamState,
    /// Firmware upgrade state (`print.upgrade_state`).
    #[serde(default)]
    pub upgrade_state: UpgradeState,
    /// MQTT `info.get_version` module `ota.sw_ver` (Studio `dev_ver` for ttcode).
    #[serde(default)]
    pub ota_version: String,
    /// Full module inventory from MQTT `info.get_version` (`info.module[]`).
    #[serde(default)]
    pub module_versions: Vec<ModuleVersionInfo>,
}

impl Default for MachineState {
    fn default() -> Self {
        Self {
            serial: String::new(),
            name: String::new(),
            online: false,
            nozzle_temp_c: 0.0,
            bed_temp_c: 0.0,
            nozzle_target_c: 0.0,
            bed_target_c: 0.0,
            chamber_temp_c: 0.0,
            chamber_target_c: 0.0,
            chamber_ctc_state: 0,
            bed_state: 0,
            cooling_fan: 0,
            aux_fan: 0,
            chamber_fan: 0,
            heatbreak_fan: 0,
            spd_lvl: 0,
            spd_mag: 0,
            print_error: 0,
            mc_print_stage: String::new(),
            gcode_file: String::new(),
            subtask_name: String::new(),
            job_id: String::new(),
            subtask_id: String::new(),
            task_id: String::new(),
            fail_reason: String::new(),
            nozzle_diameter: String::new(),
            nozzle_type: String::new(),
            chamber_light_on: false,
            chamber_light2_on: false,
            skipped_objects: Vec::new(),
            plate_idx: None,
            print_job_filament_mapping: Vec::new(),
            print_options: PrintOptionsState::default(),
            fun: 0,
            fun2: 0,
            fun2_hex: String::new(),
            cfg: 0,
            aux: 0,
            stat: 0,
            flag3: 0,
            home_flag: 0,
            is_np: false,
            cali_version: None,
            developer_mode: true,
            mc_percent: 0,
            layer_num: 0,
            total_layer_num: 0,
            mc_remaining_time_min: 0,
            gcode_state: String::new(),
            wifi_signal: String::new(),
            lan_ip: String::new(),
            hms: Vec::new(),
            extruders: ExtruderSystemState::default(),
            nozzle_rack: NozzleRackState::default(),
            airduct: AirductState::default(),
            fila_switch: FilaSwitchState::default(),
            plate: PlateState::default(),
            ext_tool: ExtToolState::default(),
            ipcam: IpcamState::default(),
            xcam: XcamState::default(),
            upgrade_state: UpgradeState::default(),
            ota_version: String::new(),
            module_versions: Vec::new(),
        }
    }
}

impl MachineState {
    pub fn fun_bit(&self, bit: u32) -> bool {
        bit < 64 && ((self.fun >> bit) & 1) != 0
    }

    /// Test an arbitrary zero-based bit in `fun2` (handles >64-bit hex strings via `fun2_hex`).
    pub fn fun2_bit(&self, bit: u32) -> bool {
        if bit < 64 {
            return ((self.fun2 >> bit) & 1) != 0;
        }
        let hex = self
            .fun2_hex
            .trim()
            .trim_start_matches("0x")
            .trim_start_matches("0X");
        let nibble_from_lsb = (bit / 4) as usize;
        if nibble_from_lsb >= hex.len() {
            return false;
        }
        let ch = hex.as_bytes()[hex.len() - 1 - nibble_from_lsb] as char;
        let Some(val) = ch.to_digit(16) else {
            return false;
        };
        ((val >> (bit % 4)) & 1) != 0
    }

    pub fn cfg_bit(&self, bit: u32) -> bool {
        bit < 64 && ((self.cfg >> bit) & 1) != 0
    }

    pub fn aux_bit(&self, bit: u32) -> bool {
        bit < 64 && ((self.aux >> bit) & 1) != 0
    }

    pub fn stat_bit(&self, bit: u32) -> bool {
        bit < 64 && ((self.stat >> bit) & 1) != 0
    }

    pub fn flag3_bit(&self, bit: u32) -> bool {
        bit < 32 && ((self.flag3 >> bit) & 1) != 0
    }

    /// `fun` bit 29 set ⇒ Developer Mode off (MQTT command signing / `*_enc` required).
    pub fn is_secured(&self) -> bool {
        self.fun_bit(29)
    }

    /// `fun` bit 31 ⇒ `:6000` BRTC eMMC upload tunnel supported (`is_support_brtc`).
    pub fn supports_brtc(&self) -> bool {
        self.fun_bit(31)
    }

    /// `fun2` bit 17 ⇒ `:6000` internal model-cache file-read gate (`is_support_model_internal_storage`).
    pub fn supports_model_internal_storage(&self) -> bool {
        self.fun2_bit(17)
    }

    /// `fun` bit 32 ⇒ structured MQTT `back_to_center` homing supported.
    pub fn supports_mqtt_homing(&self) -> bool {
        self.fun_bit(32)
    }

    /// `fun` bit 38 ⇒ structured MQTT `xyz_ctrl` axis jog supported.
    pub fn supports_mqtt_axis_ctrl(&self) -> bool {
        self.fun_bit(38)
    }

    /// `fun` bit 60 or `device.holder` present ⇒ multi-nozzle rack supported.
    pub fn supports_nozzle_rack(&self) -> bool {
        self.fun_bit(60) || self.nozzle_rack.supported
    }

    /// `fun2` bit 0 ⇒ printing from eMMC without SD card supported.
    pub fn supports_emmc_print(&self) -> bool {
        self.fun2_bit(0)
    }

    /// `fun2` bit 5 ⇒ remote AMS filament drying supported.
    pub fn supports_remote_dry(&self) -> bool {
        self.fun2_bit(5)
    }

    /// `aux` bit 29 or `device.fila_switch` present ⇒ Filament Track Switch installed.
    pub fn supports_fila_switch(&self) -> bool {
        self.aux_bit(29) || self.fila_switch.installed
    }

    /// `cfg` bit 42 (`DeviceManager.cpp:4426`) or `ipcam.liveview_preview` ⇒ `mem:/26` Printer Preview supported.
    pub fn supports_liveview_preview(&self) -> bool {
        self.cfg_bit(42) || self.ipcam.liveview_preview
    }

    /// `fun` bit 28 ⇒ internal-storage timelapse recording (`cfg` bit 2) supported.
    pub fn supports_internal_timelapse(&self) -> bool {
        self.fun_bit(28)
    }

    /// `fun` bit 48 ⇒ external-spool change assist (`cfg` bit 0) supported.
    pub fn supports_ext_change_assist(&self) -> bool {
        self.fun_bit(48)
    }

    /// `fun` bit 49 (`DeviceManager.cpp:4452`) ⇒ Skip Objects (`mem:/16` + `print.skip_objects`) supported.
    pub fn supports_partskip(&self) -> bool {
        self.fun_bit(49)
    }

    /// `fun2` bit 19 (`DeviceManager.cpp:4472`) ⇒ track-switch slice/printer match check supported.
    pub fn supports_track_switch_match_check(&self) -> bool {
        self.fun2_bit(19)
    }

    /// `fun2` bits 21..22 (`DeviceManager.cpp:4473`) ⇒ AMS preload protocol version (`0..=3`).
    pub fn ams_preload_version(&self) -> u8 {
        ((self.fun2 >> 21) & 0x3) as u8
    }

    /// `fun2` bit 23 (`DeviceManager.cpp:4474`) ⇒ manual multi-color filament change supported.
    pub fn supports_filament_manual_multi_color(&self) -> bool {
        self.fun2_bit(23)
    }

    /// Active 1-based plate index from `print.plate_idx` or parsed from `gcode_file` (`plate_<N>.gcode`).
    pub fn active_plate_index(&self) -> u32 {
        if let Some(idx) = self.plate_idx.filter(|&n| n > 0) {
            return idx;
        }
        if let Some(rest) = self.gcode_file.rsplit("plate_").next() {
            let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
            if let Ok(n) = digits.parse::<u32>() {
                if n > 0 {
                    return n;
                }
            }
        }
        1
    }

    /// True when the printer is actively running, preparing, or paused on a print job.
    pub fn is_actively_printing(&self) -> bool {
        matches!(
            self.gcode_state.trim().to_ascii_uppercase().as_str(),
            "RUNNING" | "PREPARE" | "PAUSE" | "PAUSED"
        )
    }

    /// SD card state (`aux` bits 12..14 on NP printers, `home_flag` bits 8..10 on legacy).
    pub fn sdcard_state(&self) -> SdcardState {
        let bits = if self.is_np {
            ((self.aux >> 12) & 0x3) as u8
        } else {
            ((self.home_flag >> 8) & 0x3) as u8
        };
        SdcardState::from_bits(bits)
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AmsTray {
    pub id: u8,
    pub ams_id: u8,
    pub filament_type: String,
    pub color: String,
    pub remain: Option<u8>,
    pub humidity: Option<u8>,
    pub tray_info_idx: String,
    pub temp: Option<f32>,
    /// Hardware NFC chip id (`tag_uid`; differs between spool faces).
    #[serde(default)]
    pub tag_uid: String,
    /// Logical spool UUID (`tray_uuid`; shared by both faces, matched by Filament Manager).
    #[serde(default)]
    pub tray_uuid: String,
    /// Active PA profile index (`cali_idx`; `-1` = default profile).
    #[serde(default)]
    pub cali_idx: Option<i32>,
    /// Legacy PA K/N coefficients when `cali_version` is absent.
    #[serde(default)]
    pub k: Option<f32>,
    #[serde(default)]
    pub n: Option<f32>,
    #[serde(default)]
    pub nozzle_temp_min: Option<u16>,
    #[serde(default)]
    pub nozzle_temp_max: Option<u16>,
    #[serde(default)]
    pub bed_temp: Option<u16>,
    #[serde(default)]
    pub drying_temp: Option<u16>,
    #[serde(default)]
    pub drying_time: Option<u16>,
    #[serde(default)]
    pub tray_sub_brands: String,
    #[serde(default)]
    pub tray_id_name: String,
    #[serde(default)]
    pub cols: Vec<String>,
    #[serde(default)]
    pub ctype: Option<u8>,
    #[serde(default)]
    pub state: Option<u32>,
    #[serde(default)]
    pub remain_g: Option<i32>,
    #[serde(default)]
    pub total_len: Option<u32>,
}

/// One physical AMS / AMS 2 Pro / N3S unit (`print.ams.ams[]`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AmsUnit {
    pub id: u8,
    /// Studio `DevAmsType` from `info` bits 0..4 (1 AMS, 2 Lite, 3 AMS 2 Pro, 4 AMS HT).
    #[serde(default)]
    pub ams_type: u8,
    pub humidity: Option<u8>,
    pub humidity_percent: Option<u8>,
    pub temp: Option<f32>,
    /// Remaining drying time in minutes.
    pub dry_time_min: Option<u32>,
    /// Studio `DevAms::DryStatus` from `info` bits 4..8.
    pub dry_status: u8,
    /// Studio `DevAms::DrySubStatus` from `info` bits 22..24.
    #[serde(default)]
    pub dry_sub_status: u8,
    /// Bound extruder from `info` bits 8..12 (`0xE` = routed via Filament Track Switch).
    #[serde(default)]
    pub bound_extruder: u8,
    /// Dry fan status from `info` bits 18..22.
    #[serde(default)]
    pub dry_fan_status: u8,
    /// Filament Track Switch input from `info` bits 24..28 (`0` = input B, `1` = input A).
    #[serde(default)]
    pub switch_input: u8,
    /// Remain-estimate protocol version from `info` bits 30..32.
    #[serde(default)]
    pub remain_version: u8,
    /// Active drying preset (`dry_setting.*`).
    #[serde(default)]
    pub dry_filament: String,
    #[serde(default)]
    pub dry_temperature: Option<i32>,
    #[serde(default)]
    pub dry_duration: Option<i32>,
    /// AMS serial number (from `info.get_version` `n3f/<id>`/`ams/<id>` or `ams.ams[].sn`).
    #[serde(default)]
    pub ams_sn: String,
}

impl AmsUnit {
    pub fn is_drying(&self) -> bool {
        matches!(self.dry_status, 1 | 2 | 5 | 6) || self.dry_time_min.is_some_and(|t| t > 0)
    }

    pub fn supports_drying(&self) -> bool {
        self.ams_type == 3 || self.ams_type == 4 || self.humidity_percent.is_some()
    }

    /// Studio `DevAms::GetDisplayName` (`AMS(%d)` / `AMS 2 Pro(%d)` / …).
    pub fn display_name(&self) -> String {
        let loc = if self.id > 127 {
            u32::from(self.id) - 127
        } else if (0x10..=0x1f).contains(&self.id) {
            u32::from(self.id) - 15
        } else {
            u32::from(self.id) + 1
        };
        format!("{}({loc})", self.type_label())
    }

    pub fn type_label(&self) -> &'static str {
        match self.ams_type {
            2 => "AMS Lite",
            3 => "AMS 2 Pro",
            4 => "AMS HT",
            _ => "AMS",
        }
    }

    /// Studio `AMSDryCtrWin::update_img_description`.
    pub fn dry_status_label(&self) -> &'static str {
        match self.dry_status {
            0 | 3 | 4 => "Idle",
            1 => "Checking",
            2 if self.dry_sub_status == 1 => "Drying-Heating",
            2 if self.dry_sub_status == 2 => "Drying-Dehumidifying",
            2 | 5 | 6 => "Drying",
            _ if self.is_drying() => "Drying",
            _ => "Idle",
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AmsState {
    pub slot_count: u8,
    pub active_slot: Option<u8>,
    pub trays: Vec<AmsTray>,
    pub mapping: Vec<i32>,
    /// First unit humidity (legacy single-line UI).
    pub humidity: Option<u8>,
    pub unit_temp: Option<f32>,
    /// External spool (`print.vt_tray` or primary `vir_slot` fallback).
    pub vt_tray: Option<AmsTray>,
    #[serde(default)]
    pub units: Vec<AmsUnit>,
    /// Virtual / external spool slots (`print.vir_slot[]`, id `255` main / `254` deputy).
    #[serde(default)]
    pub vir_slots: Vec<AmsTray>,
    /// Hex bitfields from `print.ams.*_bits`.
    #[serde(default)]
    pub ams_exist_bits: u32,
    #[serde(default)]
    pub tray_exist_bits: u32,
    #[serde(default)]
    pub tray_reading_bits: u32,
    #[serde(default)]
    pub tray_read_done_bits: u32,
    #[serde(default)]
    pub tray_is_bbl_bits: u32,
    #[serde(default)]
    pub tray_tar: Option<u8>,
    #[serde(default)]
    pub tray_pre: Option<u8>,
    #[serde(default)]
    pub insert_flag: bool,
    #[serde(default)]
    pub power_on_flag: bool,
    #[serde(default)]
    pub calibrate_remain_flag: bool,
    /// Live AMS user setting: read RFID on startup (`power_on_flag` / `startup_read_option`).
    #[serde(default)]
    pub startup_read_option: Option<bool>,
    /// Live AMS user setting: read RFID on spool insertion (`insert_flag` / `tray_read_option`).
    #[serde(default)]
    pub tray_read_option: Option<bool>,
    #[serde(default)]
    pub cali_id: Option<i32>,
    #[serde(default)]
    pub cali_stat: Option<i32>,
    #[serde(default)]
    pub ams_status: Option<u32>,
    #[serde(default)]
    pub ams_rfid_status: Option<u32>,
    #[serde(default)]
    pub hw_switch_state: Option<i32>,
}

impl AmsState {
    /// Trays, AMS 2 Pro units, or an external spool were in `push_status`.
    pub fn reports_hardware(&self) -> bool {
        !self.trays.is_empty()
            || self.vt_tray.is_some()
            || !self.units.is_empty()
            || !self.vir_slots.is_empty()
    }

    /// Physical spool presence from `tray_exist_bits` for standard AMS units (`ams_id < 8`, `slot_id < 4`).
    pub fn is_tray_present(&self, ams_id: u8, slot_id: u8) -> bool {
        let flat = u32::from(ams_id) * 4 + u32::from(slot_id);
        flat < 32 && ((self.tray_exist_bits >> flat) & 1) != 0
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct NozzleSlot {
    pub id: i32,
    pub diameter: f32,
    pub nozzle_type: String,
    pub color: String,
    pub empty: bool,
    #[serde(default)]
    pub sn: String,
    #[serde(default)]
    pub wear: f32,
    #[serde(default)]
    pub fila_id: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct NozzleRackState {
    pub supported: bool,
    pub status: i32,
    pub position: i32,
    pub cali: i32,
    /// `device.nozzle.exist` bitmask.
    #[serde(default)]
    pub exist_mask: u32,
    /// `device.nozzle.state`.
    #[serde(default)]
    pub nozzle_state: i32,
    /// `device.nozzle.src_id` / `tar_id`.
    #[serde(default)]
    pub src_id: i32,
    #[serde(default)]
    pub tar_id: i32,
    pub toolhead: Vec<NozzleSlot>,
    pub rack: Vec<NozzleSlot>,
}

impl NozzleRackState {
    pub fn reports_slots(&self) -> bool {
        !self.toolhead.is_empty() || !self.rack.is_empty()
    }

    pub fn status_label(&self) -> &'static str {
        match self.status {
            0 => "Idle",
            1 => "Hotend centre",
            2 => "Toolhead centre",
            3 => "Calibrate",
            4 => "Cut material",
            5 => "Unlock hotend",
            6 => "Lift rack",
            7 => "Place hotend",
            8 => "Pick hotend",
            9 => "Lock hotend",
            _ => "Unknown",
        }
    }

    pub fn position_label(&self) -> &'static str {
        match self.position {
            1 => "Row A raised",
            2 => "Row B raised",
            3 => "Centre",
            _ => "Unknown",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Frame {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct PrintJob {
    pub filename: String,
    pub gcode: String,
}

pub trait PrinterBackend {
    fn status(&self) -> impl Future<Output = Result<MachineState, DeviceError>> + Send;
    fn start_print(&self, job: PrintJob) -> impl Future<Output = Result<(), DeviceError>> + Send;
    fn ams(&self) -> impl Future<Output = Result<AmsState, DeviceError>> + Send;
    fn camera_frame(&self) -> impl Future<Output = Result<Frame, DeviceError>> + Send;
    fn pause(&self) -> impl Future<Output = Result<(), DeviceError>> + Send;
    fn resume(&self) -> impl Future<Output = Result<(), DeviceError>> + Send;
    fn stop(&self) -> impl Future<Output = Result<(), DeviceError>> + Send;
    fn set_print_speed(&self, level: u8) -> impl Future<Output = Result<(), DeviceError>> + Send;
    fn set_chamber_light(&self, on: bool) -> impl Future<Output = Result<(), DeviceError>> + Send;
    fn set_bed_temp(&self, temp_c: u16) -> impl Future<Output = Result<(), DeviceError>> + Send;
    fn set_nozzle_temp(&self, temp_c: u16) -> impl Future<Output = Result<(), DeviceError>> + Send;
    fn set_fan(
        &self,
        fan_index: u8,
        speed: u8,
    ) -> impl Future<Output = Result<(), DeviceError>> + Send;
    fn ams_load(
        &self,
        ams_id: u8,
        slot_id: u8,
        old_temp: u16,
        new_temp: u16,
    ) -> impl Future<Output = Result<(), DeviceError>> + Send;
    fn ams_unload(&self, ams_id: u8) -> impl Future<Output = Result<(), DeviceError>> + Send;
    fn ams_drying(
        &self,
        ams_id: u8,
        filament: &str,
        temp_c: u16,
        duration_h: u16,
        rotate_tray: bool,
        cooling_temp: u16,
    ) -> impl Future<Output = Result<(), DeviceError>> + Send;
    fn ams_drying_stop(&self, ams_id: u8) -> impl Future<Output = Result<(), DeviceError>> + Send;
    fn nozzle_holder_ctrl(
        &self,
        action: u8,
    ) -> impl Future<Output = Result<(), DeviceError>> + Send;
    fn holder_nozzle_refresh(
        &self,
        id: u32,
    ) -> impl Future<Output = Result<(), DeviceError>> + Send;
    fn nozzle_info_confirm(&self, id: u32) -> impl Future<Output = Result<(), DeviceError>> + Send;
    fn hms_resume(
        &self,
        err: &str,
        job_id: &str,
    ) -> impl Future<Output = Result<(), DeviceError>> + Send;
    fn hms_ignore(
        &self,
        err: &str,
        job_id: &str,
    ) -> impl Future<Output = Result<(), DeviceError>> + Send;
    fn hms_stop(
        &self,
        err: &str,
        job_id: &str,
    ) -> impl Future<Output = Result<(), DeviceError>> + Send;
    fn skip_objects(&self, ids: &[u32]) -> impl Future<Output = Result<(), DeviceError>> + Send;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hms_long_error_code_matches_studio() {
        // attr 0x0700_0100, code 0x0001_0001 → 07 00 01 00 00 01 0001
        let hms = HmsCode {
            attr: 0x0700_0100,
            code: 0x0001_0001,
        };
        assert_eq!(hms.long_error_code(), "0700010000010001");
        assert_eq!(hms.dashed_error_code(), "0700-0100-0001-0001");
        assert_eq!(hms.module_id(), 0x07);
        assert_eq!(hms.part_id(), 0x01);
        assert_eq!(hms.severity(), HmsSeverity::Fatal);
        assert_eq!(hms.msg_code(), 1);
    }

    #[test]
    fn capability_helpers_decode_fun_and_fun2_bits() {
        let mut st = MachineState {
            fun: (1u64 << 29) | (1u64 << 31) | (1u64 << 32) | (1u64 << 38) | (1u64 << 60),
            fun2: 0x20_11FF, // H2C: bit 17 clear, bit 0/5 set
            fun2_hex: "2011FF".into(),
            is_np: true,
            aux: (1u64 << 12) | (1u64 << 29),
            ..MachineState::default()
        };

        assert!(st.is_secured());
        assert!(st.supports_brtc());
        assert!(st.supports_mqtt_homing());
        assert!(st.supports_mqtt_axis_ctrl());
        assert!(st.supports_nozzle_rack());
        assert!(st.supports_emmc_print());
        assert!(st.supports_remote_dry());
        assert!(!st.supports_model_internal_storage());
        assert!(st.supports_fila_switch());
        assert_eq!(st.sdcard_state(), SdcardState::Normal);

        // X2D fun2 with bit 17 set (0xB7B77) and bit 36 set (0x10000B7B77)
        st.fun2 = 0x10_000B_7B77;
        st.fun2_hex = "10000B7B77".into();
        assert!(st.supports_model_internal_storage());
        assert!(st.fun2_bit(36));
        assert!(!st.fun2_bit(35));
    }

    #[test]
    fn extruder_slot_and_ams_presence_decode() {
        assert_eq!(ExtruderInfo::decode_slot(0xFFFF), None);
        assert_eq!(ExtruderInfo::decode_slot(0x0102), Some((1, 2)));
        assert_eq!(ExtruderInfo::decode_slot(1), Some((0, 1)));

        let ams = AmsState {
            tray_exist_bits: 0b0001_0101,
            ..Default::default()
        };
        assert!(ams.is_tray_present(0, 0));
        assert!(!ams.is_tray_present(0, 1));
        assert!(ams.is_tray_present(0, 2));
        assert!(ams.is_tray_present(1, 0));
    }

    #[test]
    fn rea_capability_bits_and_plate_helpers() {
        let mut st = MachineState {
            cfg: 1u64 << 42,
            fun: (1u64 << 28) | (1u64 << 48) | (1u64 << 49),
            fun2: (1u64 << 19) | (2u64 << 21) | (1u64 << 23),
            ..MachineState::default()
        };

        assert!(st.supports_liveview_preview());
        assert!(st.supports_internal_timelapse());
        assert!(st.supports_ext_change_assist());
        assert!(st.supports_partskip());
        assert!(st.supports_track_switch_match_check());
        assert_eq!(st.ams_preload_version(), 2);
        assert!(st.supports_filament_manual_multi_color());

        st.gcode_file = "/data/Metadata/plate_3.gcode".into();
        assert_eq!(st.active_plate_index(), 3);
        st.plate_idx = Some(5);
        assert_eq!(st.active_plate_index(), 5);

        st.gcode_state = "RUNNING".into();
        assert!(st.is_actively_printing());
        st.gcode_state = "IDLE".into();
        assert!(!st.is_actively_printing());
    }
}
