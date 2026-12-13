//! Extended Device Tab state, persistent `MqttSession` actor bridge, H2C dual-nozzle/thermal/airduct/motion
//! controls, per-model `31B` HMS alerts, OTA firmware panel, Print Options/AI (`xcam`), Skip Objects,
//! AMS v2 dialogs, Account/Bind/Print History/Cloud Presets, and Filament Manager v2 cloud state.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::net::Ipv4Addr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use iced::advanced::layout;
use iced::advanced::overlay;
use iced::advanced::renderer;
use iced::advanced::widget::{tree, Operation, Tree};
use iced::advanced::{Clipboard, Layout, Shell, Widget};
use iced::mouse;
use iced::widget::{
    button, checkbox, column, container, image, pick_list, progress_bar, row, slider, text,
    text_input, Space,
};
use iced::{
    Alignment, Background, Border, Color, ContentFit, Element, Event, Fill, Length, Rectangle,
    Size, Subscription, Task, Vector,
};
use serde_json::Value;

use elysian_device::{
    AirductMode, AirductState, AmsState, AmsTray, AmsUnit, ExtToolState, ExtruderInfo,
    ExtruderSystemState, FilaSwitchState, HmsCode, HmsSeverity, IpcamState, MachineState,
    ModuleVersionInfo, NozzleRackState, NozzleSlot, UpgradeState, UpgradeVersionItem, XcamState,
};
use elysian_protocol::bind::{bind_detect, pin_bind, query_bind_status, unbind_device};
use elysian_protocol::hms::{
    HmsActionButton, HmsActionKind, HmsCatalog, HmsEntry, PrintErrorEntry,
};
use elysian_protocol::mqtt::{self, AmsFilamentSetting, PrintOptionCmd};
use elysian_protocol::presets_sync::{get_user_preset, list_user_presets, PresetMeta};
use elysian_protocol::tunnel6000::{
    extract_pick_image_bounds, parse_skip_objects_slice_info, pick_image_id_at,
    TlsTunnel6000Client, LAN_TUNNEL_PORT, SKIP_OBJECTS_MAX_COUNT,
};
use elysian_protocol::{
    default_config_dir, is_valid_tag_uid, load_cloud_session, load_from_dir, open_default_browser,
    parse_subtask_cover_info, save_cloud_session, tutk_download_project_file, CloudApi,
    CloudApiError, CloudProfile, CloudSession, FilamentSpool, MqttSession, SessionConfig,
    SessionSnapshot, SlotMappingItem, SlotMappingsSyncParams, TransportMode,
};

use crate::files_pane::{
    decode_preview_image, FilesContext, FilesPaneMsg, FilesPaneState, PreviewImage,
};
use crate::monitor::{format_ams_slot_name, lan_ready, retain_ams, retain_machine};
use crate::theme;

/// Sub-tabs inside the Device workspace.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DeviceSubTab {
    #[default]
    Status,
    Files,
    Options,
    FirmwareHistory,
}

impl DeviceSubTab {
    pub const ALL: [Self; 4] = [
        Self::Status,
        Self::Files,
        Self::Options,
        Self::FirmwareHistory,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Status => "Status",
            Self::Files => "Files & Timelapses",
            Self::Options => "Calibration & Options",
            Self::FirmwareHistory => "Firmware & History",
        }
    }
}

/// Live MQTT transport status badge.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TransportBadge {
    #[default]
    Disconnected,
    LanPinned,
    CloudMqtt,
    Failback,
    Demo,
}

impl TransportBadge {
    pub fn label(self) -> &'static str {
        match self {
            Self::Disconnected => "Offline",
            Self::LanPinned => "LAN :8883 (Pinned)",
            Self::CloudMqtt => "Cloud MQTT",
            Self::Failback => "Failback (Cloud)",
            Self::Demo => "LAN :8883 (Pinned)",
        }
    }

    pub fn color(self) -> Color {
        match self {
            Self::LanPinned | Self::Demo => theme::PREPARE,
            Self::CloudMqtt => theme::PREVIEW,
            Self::Failback => theme::PLATE_ORANGE,
            Self::Disconnected => theme::TEXT_MUTED,
        }
    }
}

/// Preferred live camera transport mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum CameraTransportPref {
    #[default]
    Auto,
    Tutk,
    CloudTutk,
    CloudRelay,
    RtspsLan,
}

impl CameraTransportPref {
    pub const ALL: [Self; 5] = [
        Self::Auto,
        Self::Tutk,
        Self::CloudTutk,
        Self::CloudRelay,
        Self::RtspsLan,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => "Auto (TUTK / RTSPS)",
            Self::Tutk => "TUTK 1080p",
            Self::CloudTutk => "Cloud TUTK (P2P)",
            Self::CloudRelay => "Cloud TUTK (Relay)",
            Self::RtspsLan => "LAN RTSPS :322",
        }
    }
}

impl fmt::Display for CameraTransportPref {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

/// Cloneable wrapper around `MqttSession` for passing via `DeviceExtMsg`.
#[derive(Clone)]
pub struct SessionHandle(pub MqttSession);

impl fmt::Debug for SessionHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SessionHandle(<MqttSession>)")
    }
}

/// Borrowed read-only context from `App` passed into `DeviceExtState::update`.
pub struct DeviceContext<'a> {
    pub host: &'a str,
    pub access_code: &'a str,
    pub serial: &'a str,
    pub cloud_region: &'a str,
    pub cloud_user: &'a str,
    pub has_bearer: bool,
    pub camera_live: bool,
    pub machine: &'a MachineState,
    pub ams: &'a AmsState,
}

/// Mutable `App` fields updated after `DeviceExtState::update`.
pub struct AppSyncTargets<'a> {
    pub machine: &'a mut MachineState,
    pub ams: &'a mut AmsState,
    pub hms_lines: &'a mut Vec<String>,
    pub host: &'a mut String,
    pub mqtt_status: &'a mut String,
    pub status: &'a mut String,
    pub has_bearer: &'a mut bool,
    pub cloud_user: &'a mut String,
    pub chamber_handle: &'a mut Option<image::Handle>,
    pub chamber_width: &'a mut u32,
    pub chamber_height: &'a mut u32,
    pub camera_note: &'a mut String,
    pub camera_live: &'a mut bool,
}

/// One printable object listed in the Skip Objects picker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkipObjectItem {
    pub id: u32,
    pub name: String,
    pub skipped: bool,
}

/// Decoded `Metadata/pick_<plate_idx>.png` interactive plate map for Skip Objects.
#[derive(Debug, Clone)]
pub struct SkipPickCanvasData {
    pub width: u32,
    pub height: u32,
    /// Raw decoded `pick_<N>.png` RGBA8 pixels (`identify_id = R | (G << 8) | (B << 16)`).
    pub pick_rgba: Arc<Vec<u8>>,
    /// Color-coded interactive plate image rebuilt on selection / `s_obj` changes.
    pub display_handle: image::Handle,
    /// Per-object pixel bounding boxes `(min_x, min_y, max_x, max_y)` extracted from `pick_rgba`.
    pub bounds: BTreeMap<u32, (u32, u32, u32, u32)>,
}

/// Payload delivered by async `mem:/16` `get_project_file` Skip Objects fetch.
#[derive(Debug, Clone)]
pub struct SkipObjectsLoadedPayload {
    pub plate_idx: u32,
    pub label_object_enabled: bool,
    pub objects: Vec<(u32, String)>,
    pub pick_width: u32,
    pub pick_height: u32,
    pub pick_rgba: Option<Arc<Vec<u8>>>,
    pub source_note: String,
}

/// One AMS tray editor draft (`print.ams_filament_setting`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AmsTrayEditDraft {
    pub ams_id: u8,
    pub slot_id: u8,
    pub tray_type: String,
    pub tray_color: String,
    pub tray_info_idx: String,
    pub setting_id: String,
    pub nozzle_min: String,
    pub nozzle_max: String,
}

/// One Print History row from `GET /v1/user-service/my/tasks`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrintHistoryItem {
    pub id: String,
    pub title: String,
    pub device_name: String,
    pub device_id: String,
    pub status: i64,
    pub start_time: String,
    pub mode: String,
}

impl PrintHistoryItem {
    pub fn status_label(&self) -> &'static str {
        match self.status {
            2 => "Finished",
            3 => "Cancelled",
            4 => "Failed",
            1 => "Printing",
            _ => "Recorded",
        }
    }

    pub fn status_color(&self) -> Color {
        match self.status {
            2 => theme::PREPARE,
            1 => theme::PREVIEW,
            3 => theme::PLATE_ORANGE,
            4 => Color::from_rgb8(0xE0, 0x6C, 0x69),
            _ => theme::TEXT_MUTED,
        }
    }
}

/// One available OTA firmware entry parsed from `/v1/iot-service/api/user/device/version`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CloudFirmwareUpdate {
    pub module: String,
    pub version: String,
    pub description: String,
    pub status: String,
}

/// Pending Filament Manager v2 soft-match candidate (`/v1/design-user-service/my/filament/v2/soft-match/pending`).
#[derive(Debug, Clone, PartialEq)]
pub struct SoftMatchItem {
    pub spool: FilamentSpool,
    pub target_spool_id: i64,
    pub label: String,
}

/// Full cloud user preset downloaded via `list_user_presets` + `get_user_preset`,
/// ready for `App` to inject live into Prepare's filament/process/machine dropdowns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownloadedCloudPreset {
    pub meta: PresetMeta,
    pub values: BTreeMap<String, String>,
}

/// Pending destructive/high-impact action requiring explicit confirmation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OtaConfirmAction {
    ConfirmUpgrade,
    WtmUpgrade(String),
}

/// All messages handled by [`DeviceExtState`].
#[derive(Debug, Clone)]
pub enum DeviceExtMsg {
    SelectSubTab(DeviceSubTab),
    Files(FilesPaneMsg),

    // Persistent MqttSession lifecycle
    SessionReady(SessionHandle),
    SessionSnapshot(Box<SessionSnapshot>),
    SessionError(String),
    RequestPushAll,
    RequestVersion,

    // H2C Dual-Nozzle, Thermal, Fans & Airduct
    NozzleRightInput(String),
    NozzleLeftInput(String),
    SetNozzleTemp {
        extruder: u8,
    },
    SelectExtruder(u8),
    RefreshNozzle,
    BedTempInput(String),
    SetBedTemp,
    ChamberTempInput(String),
    SetChamberTemp,
    PartFanPct(u8),
    AuxFanPct(u8),
    ChamberFanPct(u8),
    SendFan {
        index: u8,
    },
    SetAirductMode(i32),

    // Motion & Extruder
    JogStepMm(u8),
    JogAxis {
        axis: &'static str,
        dir: i8,
    },
    HomeAxes,
    ExtrudeStepMm(i32),
    Extrude {
        retract: bool,
    },

    // Camera extended controls
    CameraTransport(CameraTransportPref),
    SetCameraResolution(String),
    ToggleCameraRecord(bool),
    ToggleCameraTimelapse(bool),

    // AMS extended controls & tray editor
    AmsTargetExtruder(u8),
    AmsLoadWithExtruder {
        ams_id: u8,
        slot_id: u8,
    },
    AmsUnloadActive {
        ams_id: u8,
    },
    AmsRefreshRfid {
        ams_id: u8,
        slot_id: u8,
    },
    AmsControl(&'static str),
    AmsReset,
    OpenTrayEditor {
        ams_id: u8,
        slot_id: u8,
    },
    CloseTrayEditor,
    TrayEditType(String),
    TrayEditColor(String),
    TrayEditInfoIdx(String),
    TrayEditSettingId(String),
    TrayEditMin(String),
    TrayEditMax(String),
    SaveTrayEditor,
    AmsOptStartupRead(bool),
    AmsOptTrayRead(bool),
    AmsOptCalibrateRemain(bool),
    ApplyAmsUserSettings,

    // Skip Objects (real mem:/16 get_project_file + interactive pick-image canvas)
    FetchSkipObjects,
    SkipObjectsLoaded(Result<SkipObjectsLoadedPayload, String>),
    SkipCanvasClick(f32, f32),
    ToggleSkipObject(u32),
    SkipObjectIdInput(String),
    AddSkipObjectId,
    RequestSkipObjects,
    ConfirmSkipObjects,
    CancelSkipObjects,

    // Active-job cover auto-fetch (Cloud iot/user/task/<subtask_id> + LAN mem:/16 fallback)
    FetchActiveJobCover,
    ActiveJobCoverLoaded(Result<PreviewImage, String>),

    // Print Options, AI (xcam) & Chamber Lights
    ToggleXcamSpaghetti(bool),
    ToggleXcamPrintHalt(bool),
    XcamSensitivity(String),
    ToggleXcamFirstLayer(bool),
    ToggleXcamBuildplateMarker(bool),
    ToggleOptNozzleClump(bool),
    ToggleOptAirPrint(bool),
    ToggleOptAutoRecovery(bool),
    ToggleOptFilamentTangle(bool),
    ToggleOptAutoSwitchFilament(bool),
    ToggleOptSound(bool),
    ToggleLight1(bool),
    ToggleLight2(bool),

    // HMS 31B actions
    HmsExecuteAction {
        err_code: String,
        action: HmsActionButton,
        wiki_url: String,
    },
    OpenWikiUrl(String),

    // OTA Firmware
    CheckCloudFirmware,
    CloudFirmwareLoaded(Result<Vec<CloudFirmwareUpdate>, String>),
    RequestOta(OtaConfirmAction),
    ConfirmOta,
    CancelOta,

    // Account, Print History, Cloud Presets, Rename & Bind/Unbind
    RefreshProfile,
    ProfileLoaded(Result<CloudProfile, String>),
    RequestLogout,
    ConfirmLogout,
    CancelLogout,
    LogoutFinished(Result<(), String>),
    RefreshHistory,
    HistoryLoaded(Result<(u64, Vec<PrintHistoryItem>), String>),
    RefreshPresets,
    PresetsLoaded(Result<Vec<DownloadedCloudPreset>, String>),
    RenameInput(String),
    RenameDevice,
    RenameFinished(Result<String, String>),
    BindPinInput(String),
    SubmitPinBind,
    DetectLanBind,
    QueryBindStatus,
    RequestUnbind,
    ConfirmUnbind,
    CancelUnbind,
    BindActionFinished(Result<String, String>),

    // Filament Manager v2 Cloud Sync (shown in inventory.rs)
    FilamentV2Sync,
    FilamentV2Loaded(Result<Vec<FilamentSpool>, String>),
    FilamentV2FetchConfig,
    FilamentV2ConfigLoaded(Result<String, String>),
    FilamentV2CheckSoftMatch,
    FilamentV2SoftMatchLoaded(Result<Vec<SoftMatchItem>, String>),
    FilamentV2SoftMatchAction {
        action: &'static str,
        spool_id: i64,
        target_spool_id: i64,
    },
    FilamentV2SoftMatchDone(Result<String, String>),
    FilamentV2SyncSlotMappings,
    FilamentV2SlotMappingsDone(Result<String, String>),
    FilamentV2BindCloudSpool(usize),

    // Generic command ack
    CommandFinished(Result<String, String>),
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct SessionSubKey {
    host: String,
    access_code: String,
    serial: String,
    has_bearer: bool,
}

/// Pending updates staged by `DeviceExtState::update` to apply onto `App` via `sync_into`.
#[derive(Default)]
struct PendingAppSync {
    machine: Option<MachineState>,
    ams: Option<AmsState>,
    hms_lines: Option<Vec<String>>,
    discovered_host: Option<String>,
    mqtt_status: Option<String>,
    status: Option<String>,
    logged_out: bool,
    profile_name: Option<String>,
    demo_camera: Option<(image::Handle, u32, u32, String)>,
}

/// Self-contained state owned by `App` (`pub(crate) device_ext: DeviceExtState`).
pub struct DeviceExtState {
    pub subtab: DeviceSubTab,
    pub files: FilesPaneState,
    pub transport_badge: TransportBadge,
    pub lan_connected: bool,
    pub cloud_connected: bool,
    pub had_lan: bool,
    pub active_session: Option<MqttSession>,
    pub demo_mode: bool,

    // Thermal & H2C inputs
    pub nozzle_right_input: String,
    pub nozzle_left_input: String,
    pub bed_temp_input: String,
    pub chamber_temp_input: String,
    pub part_fan_pct: u8,
    pub aux_fan_pct: u8,
    pub chamber_fan_pct: u8,
    thermal_inputs_initialized: bool,
    nozzle_right_dirty: bool,
    nozzle_left_dirty: bool,
    bed_temp_dirty: bool,
    chamber_temp_dirty: bool,
    fan_dirty_until: [Option<Instant>; 3],

    // Active job cover thumbnail (auto-fetched via Cloud iot subtask API or LAN mem:/16)
    pub active_job_cover: Option<PreviewImage>,
    fetched_cover_key: String,
    cover_fetching: bool,

    // Per-subtab auto-fetch latches (reset on printer switch)
    fetched_files: bool,
    fetched_firmware_history: bool,
    fetched_filament_v2: bool,

    // App-drainable payloads (zero breaking changes to AppSyncTargets)
    downloaded_presets: Vec<DownloadedCloudPreset>,
    pending_synced_spools: Option<Vec<FilamentSpool>>,
    pending_bind_spool: Option<FilamentSpool>,

    // Motion & Extruder
    pub jog_step_mm: u8,
    pub extrude_step_mm: i32,

    // Camera
    pub camera_pref: CameraTransportPref,
    pub camera_transport_label: String,

    // AMS extended
    pub ams_target_extruder: u8,
    pub tray_editor: Option<AmsTrayEditDraft>,
    pub ams_startup_read: bool,
    pub ams_tray_read: bool,
    pub ams_calibrate_remain: bool,

    // Skip Objects (real mem:/16 get_project_file + interactive pick-image canvas)
    pub skip_objects: Vec<SkipObjectItem>,
    pub selected_skip_ids: BTreeSet<u32>,
    pub skip_id_input: String,
    pub confirm_skip_open: bool,
    pub skip_pick_canvas: Option<SkipPickCanvasData>,
    pub skip_label_object_enabled: bool,
    pub skip_fetching: bool,
    pub skip_fetch_status: String,
    skip_fetched_key: String,

    // Print Options & AI (xcam) + Chamber Lights
    pub opt_nozzle_clump: bool,
    pub opt_air_print: bool,
    pub opt_auto_recovery: bool,
    pub opt_filament_tangle: bool,
    pub opt_auto_switch_filament: bool,
    pub opt_sound: bool,
    pub xcam_sensitivity: String,
    pub light1_on: bool,
    pub light2_on: bool,

    // Per-model 31B HMS alerts
    pub hms_entries: Vec<HmsEntry>,
    pub print_error_entry: Option<PrintErrorEntry>,
    pub hms_model_prefix: String,

    // OTA Firmware
    pub cloud_fw_updates: Vec<CloudFirmwareUpdate>,
    pub ota_status: String,
    pub pending_ota: Option<OtaConfirmAction>,

    // Account, Print History, Cloud Presets, Rename & Bind
    pub profile: Option<CloudProfile>,
    pub confirm_logout: bool,
    pub history_total: u64,
    pub history: Vec<PrintHistoryItem>,
    pub presets: Vec<PresetMeta>,
    pub presets_status: String,
    pub rename_input: String,
    pub bind_pin_input: String,
    pub bind_status: String,
    pub confirm_unbind: bool,

    // Filament Manager v2 cloud state
    pub cloud_spools: Vec<FilamentSpool>,
    pub filament_v2_status: String,
    pub filament_config_summary: String,
    pub soft_matches: Vec<SoftMatchItem>,
    pub slot_mapping_summary: String,

    pub last_feedback: String,
    pending_sync: PendingAppSync,
}

impl Default for DeviceExtState {
    fn default() -> Self {
        Self::new()
    }
}

impl DeviceExtState {
    pub fn new() -> Self {
        Self {
            subtab: DeviceSubTab::Status,
            files: FilesPaneState::new(),
            transport_badge: TransportBadge::Disconnected,
            lan_connected: false,
            cloud_connected: false,
            had_lan: false,
            active_session: None,
            demo_mode: false,
            nozzle_right_input: "220".into(),
            nozzle_left_input: "190".into(),
            bed_temp_input: "60".into(),
            chamber_temp_input: "45".into(),
            part_fan_pct: 50,
            aux_fan_pct: 30,
            chamber_fan_pct: 40,
            thermal_inputs_initialized: false,
            nozzle_right_dirty: false,
            nozzle_left_dirty: false,
            bed_temp_dirty: false,
            chamber_temp_dirty: false,
            fan_dirty_until: [None; 3],
            active_job_cover: None,
            fetched_cover_key: String::new(),
            cover_fetching: false,
            fetched_files: false,
            fetched_firmware_history: false,
            fetched_filament_v2: false,
            downloaded_presets: Vec::new(),
            pending_synced_spools: None,
            pending_bind_spool: None,
            jog_step_mm: 10,
            extrude_step_mm: 10,
            camera_pref: CameraTransportPref::Auto,
            camera_transport_label: "Idle".into(),
            ams_target_extruder: 0,
            tray_editor: None,
            ams_startup_read: true,
            ams_tray_read: true,
            ams_calibrate_remain: false,
            skip_objects: Vec::new(),
            selected_skip_ids: BTreeSet::new(),
            skip_id_input: String::new(),
            confirm_skip_open: false,
            skip_pick_canvas: None,
            skip_label_object_enabled: true,
            skip_fetching: false,
            skip_fetch_status: String::new(),
            skip_fetched_key: String::new(),
            opt_nozzle_clump: true,
            opt_air_print: true,
            opt_auto_recovery: true,
            opt_filament_tangle: true,
            opt_auto_switch_filament: true,
            opt_sound: true,
            xcam_sensitivity: "medium".into(),
            light1_on: true,
            light2_on: true,
            hms_entries: Vec::new(),
            print_error_entry: None,
            hms_model_prefix: String::new(),
            cloud_fw_updates: Vec::new(),
            ota_status: String::new(),
            pending_ota: None,
            profile: None,
            confirm_logout: false,
            history_total: 0,
            history: Vec::new(),
            presets: Vec::new(),
            presets_status: "Click Sync Cloud Presets to fetch your saved cloud profiles.".into(),
            rename_input: String::new(),
            bind_pin_input: String::new(),
            bind_status: String::new(),
            confirm_unbind: false,
            cloud_spools: Vec::new(),
            filament_v2_status: "Ready — click Sync Cloud Filaments to fetch your cloud spools."
                .into(),
            filament_config_summary: String::new(),
            soft_matches: Vec::new(),
            slot_mapping_summary: String::new(),
            last_feedback: String::new(),
            pending_sync: PendingAppSync::default(),
        }
    }

    /// Deterministic seeded H2C (`31B` / `O1C2`) demo state for headless UX verification screenshots.
    pub fn seeded_h2c_demo() -> Self {
        let mut st = Self::new();
        st.demo_mode = true;
        st.transport_badge = TransportBadge::Demo;
        st.lan_connected = true;
        st.cloud_connected = true;
        st.had_lan = true;
        st.files = FilesPaneState::seeded_h2c_demo();
        st.nozzle_right_input = "220".into();
        st.nozzle_left_input = "190".into();
        st.bed_temp_input = "60".into();
        st.chamber_temp_input = "45".into();
        st.part_fan_pct = 60;
        st.aux_fan_pct = 35;
        st.chamber_fan_pct = 45;
        st.camera_pref = CameraTransportPref::Tutk;
        st.camera_transport_label = "TUTK 1080p (1680×1080)".into();
        st.hms_model_prefix = "31B".into();
        st.hms_entries = vec![
            HmsEntry {
                code: HmsCode {
                    attr: 0x0700_0100,
                    code: 0x0002_0003,
                },
                long_error_code: "0700010000020003".into(),
                dashed_code: "0700-0100-0002-0003".into(),
                severity: HmsSeverity::Serious,
                message: "AMS 2 Pro(1) slot B filament resistance is high; check PTFE path before next swap.".into(),
                wiki_url: "https://e.bambulab.com/index.php?e=0700010000020003&s=device_hms&lang=en".into(),
                image: String::new(),
                actions: vec![
                    HmsActionButton::from_code(2),
                    HmsActionButton::from_code(27),
                    HmsActionButton::from_code(5),
                    HmsActionButton::from_code(10004),
                ],
            },
            HmsEntry {
                code: HmsCode {
                    attr: 0x0300_4000,
                    code: 0x0004_0001,
                },
                long_error_code: "0300400000040001".into(),
                dashed_code: "0300-4000-0004-0001".into(),
                severity: HmsSeverity::Info,
                message: "H2C Vortex induction hotend rack calibration verified (6/6 slots ready).".into(),
                wiki_url: "https://e.bambulab.com/index.php?e=0300400000040001&s=device_hms&lang=en".into(),
                image: String::new(),
                actions: vec![HmsActionButton::from_code(10004)],
            },
        ];
        st.skip_objects = vec![
            SkipObjectItem {
                id: 1,
                name: "Gear Housing (Main)".into(),
                skipped: false,
            },
            SkipObjectItem {
                id: 2,
                name: "Planetary Carrier".into(),
                skipped: false,
            },
            SkipObjectItem {
                id: 3,
                name: "Support Cap #3".into(),
                skipped: true,
            },
        ];
        st.skip_pick_canvas = Some(synthetic_skip_pick_canvas(
            &st.skip_objects,
            &st.selected_skip_ids,
        ));
        st.skip_fetch_status =
            "Plate 1 pick map loaded via mem:/16 · click an object to toggle skip.".into();
        st.cloud_fw_updates = vec![CloudFirmwareUpdate {
            module: "ota".into(),
            version: "01.01.04.00".into(),
            description: "H2C dual-nozzle Vortex thermal balance & AMS 2 Pro drying improvements."
                .into(),
            status: "release".into(),
        }];
        st.ota_status = "1 update available (01.01.03.00 → 01.01.04.00).".into();
        st.profile = Some(CloudProfile {
            user_id: "2140987654".into(),
            name: "Elysian Maker".into(),
            account: "elysian_h2c@example.com".into(),
        });
        st.rename_input = "Bambu Lab H2C".into();
        st.history_total = 3;
        st.history = vec![
            PrintHistoryItem {
                id: "908144201".into(),
                title: "benchy_dual_h2c.gcode.3mf".into(),
                device_name: "Bambu Lab H2C".into(),
                device_id: "31B00A000000001".into(),
                status: 2,
                start_time: "2026-12-07 14:22:10".into(),
                mode: "cloud_file".into(),
            },
            PrintHistoryItem {
                id: "908144118".into(),
                title: "vortex_calibration_tower.gcode.3mf".into(),
                device_name: "Bambu Lab H2C".into(),
                device_id: "31B00A000000001".into(),
                status: 2,
                start_time: "2026-12-06 19:05:44".into(),
                mode: "lan_file".into(),
            },
            PrintHistoryItem {
                id: "908143902".into(),
                title: "ams_riser_plate1.gcode.3mf".into(),
                device_name: "Bambu Lab H2C".into(),
                device_id: "31B00A000000001".into(),
                status: 3,
                start_time: "2026-12-05 21:14:02".into(),
                mode: "cloud_file".into(),
            },
        ];
        st.presets = vec![
            PresetMeta {
                setting_id: "PPUS001".into(),
                preset_type: "print".into(),
                name: "0.16mm Precision @BBL H2C".into(),
                version: "02.08.02.61".into(),
                base_id: "GP004".into(),
                filament_id: String::new(),
                inherits: "0.16mm Optimal @BBL H2C".into(),
                update_time: "2026-12-07 12:00:00".into(),
                updated_time_unix: 1_765_108_800,
                is_public: false,
            },
            PresetMeta {
                setting_id: "PFUS002".into(),
                preset_type: "filament".into(),
                name: "Bambu PLA Matte Studio Green".into(),
                version: "02.08.02.61".into(),
                base_id: "GFSL01".into(),
                filament_id: "P1ec9c9c".into(),
                inherits: "Bambu PLA Matte @BBL H2C".into(),
                update_time: "2026-12-06 18:30:00".into(),
                updated_time_unix: 1_765_045_800,
                is_public: false,
            },
            PresetMeta {
                setting_id: "PMUS003".into(),
                preset_type: "printer".into(),
                name: "H2C Dual 0.4 HF + Vortex".into(),
                version: "02.08.02.61".into(),
                base_id: "GM024".into(),
                filament_id: String::new(),
                inherits: "Bambu Lab H2C 0.4 nozzle".into(),
                update_time: "2026-12-05 09:15:00".into(),
                updated_time_unix: 1_764_926_100,
                is_public: false,
            },
        ];
        st.presets_status = "Synced 3 cloud user presets.".into();
        st.cloud_spools = vec![
            FilamentSpool {
                spool_id: "880101".into(),
                filament_id: "GFA00".into(),
                tag_uid: "A1B2C3D4E5F607081122334455667788".into(),
                tray_uuid: "A1B2C3D4E5F607081122334455667788".into(),
                brand: "Bambu".into(),
                material_type: "PLA".into(),
                series: "PLA Basic Jade Green".into(),
                color_code: "#00AE42FF".into(),
                initial_weight: 1000.0,
                net_weight: 820.0,
                remain_percent: 82,
                in_printer: true,
                ams_id: 0,
                slot_id: 0,
                cloud_synced: true,
                ..FilamentSpool::default()
            },
            FilamentSpool {
                spool_id: "880102".into(),
                filament_id: "GFG00".into(),
                tag_uid: "99887766554433221100AABBCCDDEEFF".into(),
                tray_uuid: "99887766554433221100AABBCCDDEEFF".into(),
                brand: "Bambu".into(),
                material_type: "PETG".into(),
                series: "PETG HF Cobalt Blue".into(),
                color_code: "#2979FFFF".into(),
                initial_weight: 1000.0,
                net_weight: 610.0,
                remain_percent: 61,
                in_printer: true,
                ams_id: 0,
                slot_id: 2,
                cloud_synced: true,
                ..FilamentSpool::default()
            },
            FilamentSpool {
                spool_id: "880103".into(),
                filament_id: "GFN03".into(),
                tag_uid: "00112233445566778899AABBCCDDEEFF".into(),
                tray_uuid: "00112233445566778899AABBCCDDEEFF".into(),
                brand: "Bambu".into(),
                material_type: "PAHT-CF".into(),
                series: "PAHT-CF Carbon Black".into(),
                color_code: "#212121FF".into(),
                initial_weight: 500.0,
                net_weight: 375.0,
                remain_percent: 75,
                in_printer: true,
                ams_id: 1,
                slot_id: 1,
                cloud_synced: true,
                ..FilamentSpool::default()
            },
        ];
        st.soft_matches = vec![SoftMatchItem {
            spool: st.cloud_spools[1].clone(),
            target_spool_id: 880102,
            label: "AMS 2 Pro(1) Slot C → Bambu PETG HF Cobalt Blue (61%)".into(),
        }];
        st.filament_v2_status = "Synced 3 cloud spools (RFID tray_uuid matched).".into();
        st.filament_config_summary =
            "Filament v2 config active · RFID tray_uuid matching enabled".into();
        st.slot_mapping_summary = "3/8 AMS trays matched by tray_uuid".into();
        let (handle, w, h, _) = synthetic_h2c_camera_frame();
        st.pending_sync.demo_camera =
            Some((handle, w, h, "TUTK 1080p · H2C Live Chamber (Demo)".into()));
        st.last_feedback = "H2C persistent session active · LAN :8883 (Pinned)".into();
        st
    }

    /// Rich H2C (`31B` / `O1C2`) `MachineState` + `AmsState` paired with [`Self::seeded_h2c_demo`].
    pub fn seeded_h2c_machine_and_ams() -> (MachineState, AmsState) {
        let machine = MachineState {
            serial: "31B00A000000001".into(),
            name: "Bambu Lab H2C".into(),
            online: true,
            nozzle_temp_c: 220.0,
            nozzle_target_c: 220.0,
            bed_temp_c: 60.0,
            bed_target_c: 60.0,
            chamber_temp_c: 44.0,
            chamber_target_c: 45.0,
            chamber_ctc_state: 2,
            cooling_fan: 153,
            aux_fan: 89,
            chamber_fan: 115,
            spd_lvl: 2,
            spd_mag: 100,
            mc_print_stage: "Printing".into(),
            gcode_file: "benchy_dual_h2c.gcode.3mf".into(),
            job_id: "908144201".into(),
            nozzle_diameter: "0.4".into(),
            nozzle_type: "hardened_steel".into(),
            chamber_light_on: true,
            cfg: 1u64 << 42,
            fun: (1u64 << 28)
                | (1u64 << 29)
                | (1u64 << 31)
                | (1u64 << 32)
                | (1u64 << 38)
                | (1u64 << 48)
                | (1u64 << 49)
                | (1u64 << 60),
            fun2: 0x00A8_11FF,
            fun2_hex: "A811FF".into(),
            plate_idx: Some(1),
            is_np: true,
            developer_mode: false,
            mc_percent: 64,
            layer_num: 128,
            total_layer_num: 200,
            mc_remaining_time_min: 47,
            gcode_state: "RUNNING".into(),
            wifi_signal: "-42dBm".into(),
            lan_ip: "192.168.1.42".into(),
            hms: vec![
                HmsCode {
                    attr: 0x0700_0100,
                    code: 0x0002_0003,
                },
                HmsCode {
                    attr: 0x0300_4000,
                    code: 0x0004_0001,
                },
            ],
            extruders: ExtruderSystemState {
                raw_state: 0x0002,
                total_count: 2,
                current_extruder: 0,
                target_extruder: 0,
                switch_state: 0,
                loading_extruder: 0,
                busy_loading: false,
                extruders: vec![
                    ExtruderInfo {
                        id: 0,
                        temp_c: 220.0,
                        target_temp_c: 220.0,
                        has_filament: true,
                        buffer_has_filament: true,
                        has_nozzle: true,
                        hnow: 0,
                        snow: 0x0000,
                        ..ExtruderInfo::default()
                    },
                    ExtruderInfo {
                        id: 1,
                        temp_c: 185.0,
                        target_temp_c: 190.0,
                        has_filament: true,
                        buffer_has_filament: true,
                        has_nozzle: true,
                        hnow: 1,
                        snow: 0x0002,
                        ..ExtruderInfo::default()
                    },
                ],
            },
            nozzle_rack: NozzleRackState {
                supported: true,
                status: 0,
                position: 3,
                cali: 1,
                exist_mask: 0xFF,
                toolhead: vec![
                    NozzleSlot {
                        id: 0,
                        diameter: 0.4,
                        nozzle_type: "HS01-0.4".into(),
                        color: "00AE42FF".into(),
                        empty: false,
                        ..NozzleSlot::default()
                    },
                    NozzleSlot {
                        id: 1,
                        diameter: 0.4,
                        nozzle_type: "HF01-0.4".into(),
                        color: "2979FFFF".into(),
                        empty: false,
                        ..NozzleSlot::default()
                    },
                ],
                rack: vec![
                    NozzleSlot {
                        id: 0,
                        diameter: 0.2,
                        nozzle_type: "SS01-0.2".into(),
                        empty: false,
                        ..NozzleSlot::default()
                    },
                    NozzleSlot {
                        id: 1,
                        diameter: 0.4,
                        nozzle_type: "HS01-0.4".into(),
                        empty: false,
                        ..NozzleSlot::default()
                    },
                    NozzleSlot {
                        id: 2,
                        diameter: 0.6,
                        nozzle_type: "HS01-0.6".into(),
                        empty: false,
                        ..NozzleSlot::default()
                    },
                    NozzleSlot {
                        id: 3,
                        diameter: 0.8,
                        nozzle_type: "HF01-0.8".into(),
                        empty: false,
                        ..NozzleSlot::default()
                    },
                    NozzleSlot {
                        id: 4,
                        diameter: 0.0,
                        empty: true,
                        ..NozzleSlot::default()
                    },
                    NozzleSlot {
                        id: 5,
                        diameter: 0.4,
                        nozzle_type: "HS01-0.4".into(),
                        empty: false,
                        ..NozzleSlot::default()
                    },
                ],
                ..NozzleRackState::default()
            },
            airduct: AirductState {
                supported: true,
                version: 3,
                mode_cur: 1,
                modes: vec![
                    AirductMode {
                        mode_id: 0,
                        ..Default::default()
                    },
                    AirductMode {
                        mode_id: 1,
                        ..Default::default()
                    },
                    AirductMode {
                        mode_id: 2,
                        ..Default::default()
                    },
                ],
                ..AirductState::default()
            },
            ipcam: IpcamState {
                ipcam_dev: "1".into(),
                ipcam_record: "enable".into(),
                timelapse: "enable".into(),
                resolution: "1080p".into(),
                tutk_server: "enable".into(),
                liveview_preview: true,
                resolution_supported: vec!["1080p".into(), "720p".into()],
                ..IpcamState::default()
            },
            fila_switch: FilaSwitchState {
                installed: true,
                in_a: Some((0, 0)),
                in_b: Some((1, 1)),
                out_a_extruder: Some(0),
                out_b_extruder: Some(1),
                stat: 1,
                info_bits: 0x1,
            },
            ext_tool: ExtToolState {
                tool_type: "CP00".into(),
                mount: 1,
                mount_3d: 1,
                calib: 1,
                low_prec: false,
                th_temp: 38,
                laser_power: None,
            },
            xcam: XcamState {
                spaghetti_detector: true,
                printing_monitor: true,
                print_halt: true,
                first_layer_inspector: true,
                buildplate_marker_detector: true,
                halt_print_sensitivity: "medium".into(),
                allow_skip_parts: true,
                ..XcamState::default()
            },
            upgrade_state: UpgradeState {
                status: "IDLE".into(),
                new_version_state: 1,
                ota_new_version_number: "01.01.04.00".into(),
                new_ver_list: vec![UpgradeVersionItem {
                    name: "ota".into(),
                    cur_ver: "01.01.03.00".into(),
                    new_ver: "01.01.04.00".into(),
                }],
                ..UpgradeState::default()
            },
            ota_version: "01.01.03.00".into(),
            module_versions: vec![
                ModuleVersionInfo {
                    name: "ota".into(),
                    product_name: "Bambu Lab H2C".into(),
                    sw_ver: "01.01.03.00".into(),
                    hw_ver: "OTA01".into(),
                    sn: "31B00A000000001".into(),
                    visible: true,
                },
                ModuleVersionInfo {
                    name: "mc".into(),
                    product_name: "Motion Controller".into(),
                    sw_ver: "00.01.09.12".into(),
                    hw_ver: "MC04".into(),
                    sn: "MC31B001".into(),
                    visible: true,
                },
                ModuleVersionInfo {
                    name: "th".into(),
                    product_name: "Dual Toolhead".into(),
                    sw_ver: "00.01.04.08".into(),
                    hw_ver: "TH03".into(),
                    sn: "TH31B002".into(),
                    visible: true,
                },
                ModuleVersionInfo {
                    name: "ams/0".into(),
                    product_name: "AMS 2 Pro(1)".into(),
                    sw_ver: "02.00.19.68".into(),
                    hw_ver: "AMS2P".into(),
                    sn: "AMS00A01".into(),
                    visible: true,
                },
                ModuleVersionInfo {
                    name: "ams/1".into(),
                    product_name: "AMS HT(2)".into(),
                    sw_ver: "02.00.19.68".into(),
                    hw_ver: "AMSHT".into(),
                    sn: "AMS00B02".into(),
                    visible: true,
                },
            ],
            ..MachineState::default()
        };

        let ams = AmsState {
            slot_count: 8,
            active_slot: Some(0),
            humidity: Some(2),
            unit_temp: Some(33.0),
            trays: vec![
                AmsTray {
                    id: 0,
                    ams_id: 0,
                    filament_type: "PLA".into(),
                    color: "00AE42FF".into(),
                    remain: Some(82),
                    tray_info_idx: "GFA00".into(),
                    tray_uuid: "A1B2C3D4E5F607081122334455667788".into(),
                    nozzle_temp_min: Some(190),
                    nozzle_temp_max: Some(230),
                    ..AmsTray::default()
                },
                AmsTray {
                    id: 1,
                    ams_id: 0,
                    filament_type: "PLA".into(),
                    color: "E53935FF".into(),
                    remain: Some(55),
                    tray_info_idx: "GFA01".into(),
                    nozzle_temp_min: Some(190),
                    nozzle_temp_max: Some(230),
                    ..AmsTray::default()
                },
                AmsTray {
                    id: 2,
                    ams_id: 0,
                    filament_type: "PETG".into(),
                    color: "2979FFFF".into(),
                    remain: Some(61),
                    tray_info_idx: "GFG00".into(),
                    tray_uuid: "99887766554433221100AABBCCDDEEFF".into(),
                    nozzle_temp_min: Some(230),
                    nozzle_temp_max: Some(260),
                    ..AmsTray::default()
                },
                AmsTray {
                    id: 3,
                    ams_id: 0,
                    filament_type: "Support W".into(),
                    color: "ECEFF1FF".into(),
                    remain: Some(90),
                    tray_info_idx: "GFS00".into(),
                    ..AmsTray::default()
                },
                AmsTray {
                    id: 0,
                    ams_id: 1,
                    filament_type: "PAHT-CF".into(),
                    color: "212121FF".into(),
                    remain: Some(75),
                    tray_info_idx: "GFN03".into(),
                    tray_uuid: "00112233445566778899AABBCCDDEEFF".into(),
                    ..AmsTray::default()
                },
            ],
            units: vec![
                AmsUnit {
                    id: 0,
                    ams_type: 3,
                    humidity: Some(2),
                    humidity_percent: Some(24),
                    temp: Some(48.0),
                    dry_time_min: Some(135),
                    dry_status: 2,
                    dry_sub_status: 2,
                    bound_extruder: 0,
                    ..AmsUnit::default()
                },
                AmsUnit {
                    id: 1,
                    ams_type: 4,
                    humidity: Some(1),
                    humidity_percent: Some(15),
                    temp: Some(65.0),
                    dry_time_min: Some(210),
                    dry_status: 2,
                    dry_sub_status: 1,
                    bound_extruder: 1,
                    ..AmsUnit::default()
                },
            ],
            vir_slots: vec![
                AmsTray {
                    id: 255,
                    ams_id: 255,
                    filament_type: "TPU 95A".into(),
                    color: "FF8A1AFF".into(),
                    remain: Some(70),
                    tray_info_idx: "GFU01".into(),
                    ..AmsTray::default()
                },
                AmsTray {
                    id: 254,
                    ams_id: 254,
                    filament_type: "ABS-GF".into(),
                    color: "607D8BFF".into(),
                    remain: Some(45),
                    tray_info_idx: "GFB02".into(),
                    ..AmsTray::default()
                },
            ],
            ..AmsState::default()
        };

        (machine, ams)
    }

    pub fn set_subtab(&mut self, tab: DeviceSubTab) {
        self.subtab = tab;
    }

    /// Clear printer-scoped state & reset sub-tab auto-fetch latches when switching printers.
    pub fn on_printer_changed(&mut self) {
        self.files.clear_for_printer_switch();
        self.hms_entries.clear();
        self.print_error_entry = None;
        self.hms_model_prefix.clear();
        self.cloud_fw_updates.clear();
        self.ota_status.clear();
        self.pending_ota = None;
        self.skip_objects.clear();
        self.selected_skip_ids.clear();
        self.confirm_skip_open = false;
        self.skip_pick_canvas = None;
        self.skip_label_object_enabled = true;
        self.skip_fetching = false;
        self.skip_fetch_status.clear();
        self.skip_fetched_key.clear();
        self.active_job_cover = None;
        self.fetched_cover_key.clear();
        self.cover_fetching = false;
        self.active_session = None;
        self.lan_connected = false;
        self.cloud_connected = false;
        self.had_lan = false;
        self.transport_badge = TransportBadge::Disconnected;
        self.thermal_inputs_initialized = false;
        self.nozzle_right_dirty = false;
        self.nozzle_left_dirty = false;
        self.bed_temp_dirty = false;
        self.chamber_temp_dirty = false;
        self.fan_dirty_until = [None; 3];
        self.fetched_files = false;
        self.fetched_firmware_history = false;
    }

    /// Drain full cloud user presets downloaded by `RefreshPresets` so `App` can inject them
    /// directly into Prepare's filament/process/machine dropdowns.
    pub fn take_downloaded_presets(&mut self) -> Vec<DownloadedCloudPreset> {
        std::mem::take(&mut self.downloaded_presets)
    }

    /// Drain synced cloud v2 spools so `App` can merge them into `self.inventory`.
    pub fn take_synced_cloud_spools(&mut self) -> Option<Vec<FilamentSpool>> {
        self.pending_synced_spools.take()
    }

    /// Drain a cloud spool the user chose to bind to a Prepare slicer slot.
    pub fn take_bind_spool_to_slicer_slot(&mut self) -> Option<FilamentSpool> {
        self.pending_bind_spool.take()
    }

    /// Populate Skip Objects from the active loaded plate/job object metadata while preserving
    /// any live `s_obj` skipped flags.
    pub fn set_active_plate_objects(&mut self, objects: Vec<(u32, String)>) {
        if objects.is_empty() {
            return;
        }
        let already_skipped: BTreeSet<u32> = self
            .skip_objects
            .iter()
            .filter(|o| o.skipped)
            .map(|o| o.id)
            .collect();
        let mut next: Vec<SkipObjectItem> = objects
            .into_iter()
            .map(|(id, name)| SkipObjectItem {
                id,
                name,
                skipped: already_skipped.contains(&id),
            })
            .collect();
        for skipped_id in already_skipped {
            if !next.iter().any(|o| o.id == skipped_id) {
                next.push(SkipObjectItem {
                    id: skipped_id,
                    name: format!("Object #{skipped_id}"),
                    skipped: true,
                });
            }
        }
        self.skip_objects = next;
    }

    /// Auto-trigger live data refresh once for the currently active Device sub-tab.
    pub fn auto_fetch_active_subtab(&mut self, ctx: &DeviceContext<'_>) -> Task<DeviceExtMsg> {
        if self.demo_mode {
            return Task::none();
        }
        match self.subtab {
            DeviceSubTab::Files if !self.fetched_files => {
                self.fetched_files = true;
                Task::batch([
                    self.update(DeviceExtMsg::Files(FilesPaneMsg::RefreshAbility), ctx),
                    self.update(DeviceExtMsg::Files(FilesPaneMsg::RefreshFiles), ctx),
                ])
            }
            DeviceSubTab::FirmwareHistory if !self.fetched_firmware_history => {
                self.fetched_firmware_history = true;
                let mut tasks = vec![self.update(DeviceExtMsg::RequestVersion, ctx)];
                if ctx.has_bearer {
                    tasks.push(self.update(DeviceExtMsg::CheckCloudFirmware, ctx));
                    tasks.push(self.update(DeviceExtMsg::RefreshHistory, ctx));
                    tasks.push(self.update(DeviceExtMsg::RefreshPresets, ctx));
                    tasks.push(self.update(DeviceExtMsg::RefreshProfile, ctx));
                }
                Task::batch(tasks)
            }
            _ => Task::none(),
        }
    }

    /// Auto-trigger Filament Manager v2 cloud sync once when entering the Filament workspace.
    pub fn auto_fetch_filament_v2(&mut self, ctx: &DeviceContext<'_>) -> Task<DeviceExtMsg> {
        if self.demo_mode || self.fetched_filament_v2 || !ctx.has_bearer {
            return Task::none();
        }
        self.fetched_filament_v2 = true;
        let mut tasks = vec![
            self.update(DeviceExtMsg::FilamentV2Sync, ctx),
            self.update(DeviceExtMsg::FilamentV2FetchConfig, ctx),
        ];
        if !ctx.serial.trim().is_empty() {
            tasks.push(self.update(DeviceExtMsg::FilamentV2CheckSoftMatch, ctx));
        }
        Task::batch(tasks)
    }

    /// Cleanly stop live camera stream when navigating away from the Device tab so RTSPS sends `TEARDOWN`.
    pub fn on_leave_device(&mut self, camera_live: &mut bool) {
        if *camera_live {
            *camera_live = false;
            self.camera_transport_label = "Stopped (TEARDOWN)".into();
        }
    }

    /// Persistent event-driven `MqttSession` subscription (replaces legacy 10s polling).
    ///
    /// Keeps `SessionSubKey` stable across dynamic `lan_ip` discovery when LAN access code is
    /// absent so `MqttSession` never churn-respawns mid-boot.
    pub fn session_subscription(
        &self,
        host: &str,
        access_code: &str,
        serial: &str,
        has_bearer: bool,
    ) -> Subscription<DeviceExtMsg> {
        if self.demo_mode {
            return Subscription::none();
        }
        let lan = lan_ready(host, access_code);
        if !lan && !has_bearer {
            return Subscription::none();
        }
        let key = SessionSubKey {
            host: if lan {
                host.trim().to_string()
            } else {
                String::new()
            },
            access_code: if lan {
                access_code.trim().to_string()
            } else {
                String::new()
            },
            serial: serial.trim().to_string(),
            has_bearer,
        };
        Subscription::run_with(key, session_stream)
    }

    /// Apply any pending state updates (from live `MqttSession` or logout/profile) back into `App`.
    pub fn sync_into(&mut self, app: &mut AppSyncTargets<'_>) {
        let sync = std::mem::take(&mut self.pending_sync);
        if let Some(m) = sync.machine {
            *app.machine = retain_machine(app.machine, m);
        }
        if let Some(a) = sync.ams {
            *app.ams = retain_ams(app.ams, a);
        }
        if let Some(lines) = sync.hms_lines {
            *app.hms_lines = lines;
        }
        if let Some(ip) = sync.discovered_host {
            if app.host.trim().is_empty() && !ip.is_empty() {
                *app.host = ip;
            }
        }
        if let Some(ms) = sync.mqtt_status {
            *app.mqtt_status = ms;
        }
        if let Some(st) = sync.status {
            *app.status = st;
        }
        if sync.logged_out {
            *app.has_bearer = false;
            app.cloud_user.clear();
        }
        if let Some(name) = sync.profile_name {
            if app.cloud_user.is_empty() {
                *app.cloud_user = name;
            }
        }
        if let Some((handle, w, h, note)) = sync.demo_camera {
            *app.chamber_handle = Some(handle);
            *app.chamber_width = w;
            *app.chamber_height = h;
            *app.camera_note = note;
            *app.camera_live = false;
        }
    }

    /// Update state for one [`DeviceExtMsg`] and return an optional async `Task`.
    pub fn update(&mut self, msg: DeviceExtMsg, ctx: &DeviceContext<'_>) -> Task<DeviceExtMsg> {
        match msg {
            DeviceExtMsg::SelectSubTab(tab) => {
                self.subtab = tab;
                self.auto_fetch_active_subtab(ctx)
            }
            DeviceExtMsg::Files(fmsg) => {
                let fctx = FilesContext::from_parts(
                    ctx.host,
                    ctx.access_code,
                    ctx.serial,
                    ctx.has_bearer,
                    ctx.camera_live,
                    ctx.machine,
                );
                self.files.update(fmsg, &fctx).map(DeviceExtMsg::Files)
            }
            DeviceExtMsg::SessionReady(handle) => {
                self.active_session = Some(handle.0);
                Task::none()
            }
            DeviceExtMsg::SessionSnapshot(snap) => {
                let is_printing = snap.machine.is_actively_printing();
                let is_idle = snap.machine.gcode_state.eq_ignore_ascii_case("IDLE");
                let subtask_id = snap.machine.subtask_id.trim().to_string();
                let gcode_file = snap.machine.gcode_file.trim().to_string();
                let plate_idx = snap.machine.active_plate_index();
                let supports_partskip =
                    snap.machine.supports_partskip() || snap.machine.xcam.allow_skip_parts;
                let has_job = is_printing || (!subtask_id.is_empty() && subtask_id != "0");
                let job_key = if has_job {
                    format!("{subtask_id}:{gcode_file}:{plate_idx}")
                } else {
                    String::new()
                };
                let snap_machine = snap.machine.clone();
                let snap_ams = snap.ams.clone();

                self.apply_session_snapshot(*snap);

                if is_idle && !has_job {
                    self.fetched_cover_key.clear();
                    self.skip_fetched_key.clear();
                    return Task::none();
                }

                if self.demo_mode || job_key.is_empty() {
                    return Task::none();
                }

                let next_ctx = DeviceContext {
                    host: ctx.host,
                    access_code: ctx.access_code,
                    serial: ctx.serial,
                    cloud_region: ctx.cloud_region,
                    cloud_user: ctx.cloud_user,
                    has_bearer: ctx.has_bearer,
                    camera_live: ctx.camera_live,
                    machine: &snap_machine,
                    ams: &snap_ams,
                };
                let mut tasks = Vec::new();
                if job_key != self.fetched_cover_key && !self.cover_fetching {
                    self.fetched_cover_key = job_key.clone();
                    tasks.push(self.update(DeviceExtMsg::FetchActiveJobCover, &next_ctx));
                }
                if is_printing
                    && supports_partskip
                    && job_key != self.skip_fetched_key
                    && !self.skip_fetching
                {
                    self.skip_fetched_key = job_key;
                    tasks.push(self.update(DeviceExtMsg::FetchSkipObjects, &next_ctx));
                }
                if tasks.is_empty() {
                    Task::none()
                } else {
                    Task::batch(tasks)
                }
            }
            DeviceExtMsg::SessionError(err) => {
                self.last_feedback = format!("Session: {err}");
                self.pending_sync.status = Some(self.last_feedback.clone());
                Task::none()
            }
            DeviceExtMsg::RequestPushAll => {
                if let Some(session) = self.active_session.clone() {
                    return Task::perform(
                        async move {
                            session
                                .request_pushall()
                                .await
                                .map(|()| "pushall requested".into())
                                .map_err(|e| e.to_string())
                        },
                        DeviceExtMsg::CommandFinished,
                    );
                }
                self.dispatch_mqtt(ctx, mqtt::pushall(mqtt::next_sequence_id()), "pushall")
            }
            DeviceExtMsg::RequestVersion => {
                if let Some(session) = self.active_session.clone() {
                    return Task::perform(
                        async move {
                            session
                                .request_version()
                                .await
                                .map(|()| "info.get_version requested".into())
                                .map_err(|e| e.to_string())
                        },
                        DeviceExtMsg::CommandFinished,
                    );
                }
                self.dispatch_mqtt(
                    ctx,
                    mqtt::get_version(mqtt::next_sequence_id()),
                    "info.get_version",
                )
            }

            // H2C Dual-Nozzle, Thermal, Fans & Airduct
            DeviceExtMsg::NozzleRightInput(s) => {
                self.nozzle_right_dirty = true;
                self.nozzle_right_input = s;
                Task::none()
            }
            DeviceExtMsg::NozzleLeftInput(s) => {
                self.nozzle_left_dirty = true;
                self.nozzle_left_input = s;
                Task::none()
            }
            DeviceExtMsg::SetNozzleTemp { extruder } => {
                let raw = if extruder == 0 {
                    self.nozzle_right_dirty = false;
                    &self.nozzle_right_input
                } else {
                    self.nozzle_left_dirty = false;
                    &self.nozzle_left_input
                };
                match parse_temp_u16(raw, 350) {
                    Ok(temp) => {
                        let label = if extruder == 0 { "Right" } else { "Left" };
                        self.dispatch_mqtt(
                            ctx,
                            mqtt::set_nozzle_temp_for(mqtt::next_sequence_id(), extruder, temp),
                            &format!("set {label} nozzle ({extruder}) → {temp}°C"),
                        )
                    }
                    Err(e) => {
                        self.set_feedback(e);
                        Task::none()
                    }
                }
            }
            DeviceExtMsg::SelectExtruder(idx) => {
                let label = if idx == 0 { "Right (0)" } else { "Left (1)" };
                self.dispatch_mqtt(
                    ctx,
                    mqtt::select_extruder(mqtt::next_sequence_id(), idx),
                    &format!("select_extruder → {label}"),
                )
            }
            DeviceExtMsg::RefreshNozzle => self.dispatch_mqtt(
                ctx,
                mqtt::refresh_nozzle(mqtt::next_sequence_id()),
                "refresh_nozzle",
            ),
            DeviceExtMsg::BedTempInput(s) => {
                self.bed_temp_dirty = true;
                self.bed_temp_input = s;
                Task::none()
            }
            DeviceExtMsg::SetBedTemp => {
                self.bed_temp_dirty = false;
                match parse_temp_u16(&self.bed_temp_input, 130) {
                    Ok(temp) => self.dispatch_mqtt(
                        ctx,
                        mqtt::set_bed_temp(mqtt::next_sequence_id(), temp),
                        &format!("set_bed_temp → {temp}°C"),
                    ),
                    Err(e) => {
                        self.set_feedback(e);
                        Task::none()
                    }
                }
            }
            DeviceExtMsg::ChamberTempInput(s) => {
                self.chamber_temp_dirty = true;
                self.chamber_temp_input = s;
                Task::none()
            }
            DeviceExtMsg::SetChamberTemp => {
                self.chamber_temp_dirty = false;
                match parse_temp_u16(&self.chamber_temp_input, 70) {
                    Ok(temp) => self.dispatch_mqtt(
                        ctx,
                        mqtt::set_chamber_temp(mqtt::next_sequence_id(), temp),
                        &format!("set_ctt chamber → {temp}°C"),
                    ),
                    Err(e) => {
                        self.set_feedback(e);
                        Task::none()
                    }
                }
            }
            DeviceExtMsg::PartFanPct(p) => {
                self.part_fan_pct = p.min(100);
                self.fan_dirty_until[0] = Some(Instant::now() + Duration::from_secs(8));
                Task::none()
            }
            DeviceExtMsg::AuxFanPct(p) => {
                self.aux_fan_pct = p.min(100);
                self.fan_dirty_until[1] = Some(Instant::now() + Duration::from_secs(8));
                Task::none()
            }
            DeviceExtMsg::ChamberFanPct(p) => {
                self.chamber_fan_pct = p.min(100);
                self.fan_dirty_until[2] = Some(Instant::now() + Duration::from_secs(8));
                Task::none()
            }
            DeviceExtMsg::SendFan { index } => {
                let (pct, slot) = match index {
                    1 => (self.part_fan_pct, 0),
                    2 => (self.aux_fan_pct, 1),
                    _ => (self.chamber_fan_pct, 2),
                };
                // Brief settle window so the pre-command MQTT tick doesn't snap back before the printer acks.
                self.fan_dirty_until[slot] = Some(Instant::now() + Duration::from_secs(3));
                let raw = fan_pct_to_u8(pct);
                self.dispatch_mqtt(
                    ctx,
                    mqtt::set_fan(mqtt::next_sequence_id(), index, raw),
                    &format!("set_fan[{index}] → {pct}% ({raw}/255)"),
                )
            }
            DeviceExtMsg::SetAirductMode(mode_id) => self.dispatch_mqtt(
                ctx,
                mqtt::set_airduct(mqtt::next_sequence_id(), mode_id, 0),
                &format!("set_airduct → {}", airduct_mode_label(mode_id)),
            ),

            // Motion & Extruder
            DeviceExtMsg::JogStepMm(mm) => {
                self.jog_step_mm = if mm >= 10 { 10 } else { 1 };
                Task::none()
            }
            DeviceExtMsg::JogAxis { axis, dir } => {
                let step = self.jog_step_mm;
                let payload = if ctx.machine.supports_mqtt_axis_ctrl() {
                    let mode = if step >= 10 { 1 } else { 0 };
                    mqtt::xyz_ctrl(mqtt::next_sequence_id(), axis, dir, mode)
                } else {
                    let delta = i32::from(dir) * i32::from(step);
                    mqtt::gcode_line(
                        mqtt::next_sequence_id(),
                        &format!("M211 S\nG91\nG0 {axis}{delta} F1200\nG90\nM211 R\n"),
                    )
                };
                self.dispatch_mqtt(
                    ctx,
                    payload,
                    &format!("jog {axis}{:+}mm", i32::from(dir) * i32::from(step)),
                )
            }
            DeviceExtMsg::HomeAxes => {
                let payload = if ctx.machine.supports_mqtt_homing() {
                    mqtt::back_to_center(mqtt::next_sequence_id())
                } else {
                    mqtt::gcode_line(mqtt::next_sequence_id(), "G28\n")
                };
                self.dispatch_mqtt(ctx, payload, "home axes (back_to_center)")
            }
            DeviceExtMsg::ExtrudeStepMm(mm) => {
                self.extrude_step_mm = mm.clamp(1, 100);
                Task::none()
            }
            DeviceExtMsg::Extrude { retract } => {
                let ext = ctx.machine.extruders.current_extruder.min(1);
                let len = if retract {
                    -self.extrude_step_mm
                } else {
                    self.extrude_step_mm
                };
                self.dispatch_mqtt(
                    ctx,
                    mqtt::set_extrusion_length(mqtt::next_sequence_id(), ext, len),
                    &format!(
                        "{} {len}mm on extruder {ext}",
                        if retract { "retract" } else { "extrude" }
                    ),
                )
            }

            // Camera extended controls
            DeviceExtMsg::CameraTransport(pref) => {
                self.camera_pref = pref;
                self.camera_transport_label = pref.label().into();
                Task::none()
            }
            DeviceExtMsg::SetCameraResolution(res) => self.dispatch_mqtt(
                ctx,
                mqtt::ipcam_resolution_set(mqtt::next_sequence_id(), &res),
                &format!("camera resolution → {res}"),
            ),
            DeviceExtMsg::ToggleCameraRecord(on) => self.dispatch_mqtt(
                ctx,
                mqtt::ipcam_record_set(mqtt::next_sequence_id(), on),
                if on {
                    "camera recording enabled"
                } else {
                    "camera recording disabled"
                },
            ),
            DeviceExtMsg::ToggleCameraTimelapse(on) => self.dispatch_mqtt(
                ctx,
                mqtt::ipcam_timelapse(mqtt::next_sequence_id(), on),
                if on {
                    "camera timelapse enabled"
                } else {
                    "camera timelapse disabled"
                },
            ),

            // AMS extended controls & tray editor
            DeviceExtMsg::AmsTargetExtruder(ext) => {
                self.ams_target_extruder = ext.min(1);
                Task::none()
            }
            DeviceExtMsg::AmsLoadWithExtruder { ams_id, slot_id } => {
                let ext = if ctx.machine.extruders.is_dual() {
                    Some(self.ams_target_extruder)
                } else {
                    None
                };
                let tray = ctx
                    .ams
                    .trays
                    .iter()
                    .chain(ctx.ams.vir_slots.iter())
                    .chain(ctx.ams.vt_tray.iter())
                    .find(|t| t.ams_id == ams_id && t.id == slot_id);
                let target_temp = material_load_temp(tray);
                let slot_name = format_ams_slot_name(ams_id, slot_id);
                self.dispatch_mqtt(
                    ctx,
                    mqtt::ams_change_filament_extruder(
                        mqtt::next_sequence_id(),
                        true,
                        ams_id,
                        slot_id,
                        target_temp,
                        target_temp,
                        ext,
                    ),
                    &format!("AMS load {slot_name} @ {target_temp}°C (ext {:?})", ext),
                )
            }
            DeviceExtMsg::AmsUnloadActive { ams_id } => {
                let ext = if ctx.machine.extruders.is_dual() {
                    Some(self.ams_target_extruder)
                } else {
                    None
                };
                self.dispatch_mqtt(
                    ctx,
                    mqtt::ams_change_filament_extruder(
                        mqtt::next_sequence_id(),
                        false,
                        ams_id,
                        255,
                        0,
                        0,
                        ext,
                    ),
                    &format!("AMS unload AMS {}", ams_id + 1),
                )
            }
            DeviceExtMsg::AmsRefreshRfid { ams_id, slot_id } => {
                let slot_name = format_ams_slot_name(ams_id, slot_id);
                self.dispatch_mqtt(
                    ctx,
                    mqtt::ams_get_rfid(mqtt::next_sequence_id(), ams_id, slot_id),
                    &format!("AMS RFID refresh {slot_name}"),
                )
            }
            DeviceExtMsg::AmsControl(param) => self.dispatch_mqtt(
                ctx,
                mqtt::ams_control(mqtt::next_sequence_id(), param),
                &format!("ams_control({param})"),
            ),
            DeviceExtMsg::AmsReset => {
                self.dispatch_mqtt(ctx, mqtt::ams_reset(mqtt::next_sequence_id()), "ams_reset")
            }
            DeviceExtMsg::OpenTrayEditor { ams_id, slot_id } => {
                let tray = ctx
                    .ams
                    .trays
                    .iter()
                    .chain(ctx.ams.vir_slots.iter())
                    .chain(ctx.ams.vt_tray.iter())
                    .find(|t| t.ams_id == ams_id && t.id == slot_id);
                self.tray_editor = Some(AmsTrayEditDraft {
                    ams_id,
                    slot_id,
                    tray_type: tray
                        .map(|t| t.filament_type.clone())
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| "PLA".into()),
                    tray_color: tray
                        .map(|t| t.color.clone())
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| "FFFFFFFF".into()),
                    tray_info_idx: tray
                        .map(|t| t.tray_info_idx.clone())
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| "GFL99".into()),
                    setting_id: String::new(),
                    nozzle_min: tray
                        .and_then(|t| t.nozzle_temp_min)
                        .unwrap_or(190)
                        .to_string(),
                    nozzle_max: tray
                        .and_then(|t| t.nozzle_temp_max)
                        .unwrap_or(230)
                        .to_string(),
                });
                Task::none()
            }
            DeviceExtMsg::CloseTrayEditor => {
                self.tray_editor = None;
                Task::none()
            }
            DeviceExtMsg::TrayEditType(v) => {
                if let Some(d) = &mut self.tray_editor {
                    d.tray_type = v;
                }
                Task::none()
            }
            DeviceExtMsg::TrayEditColor(v) => {
                if let Some(d) = &mut self.tray_editor {
                    d.tray_color = v;
                }
                Task::none()
            }
            DeviceExtMsg::TrayEditInfoIdx(v) => {
                if let Some(d) = &mut self.tray_editor {
                    d.tray_info_idx = v;
                }
                Task::none()
            }
            DeviceExtMsg::TrayEditSettingId(v) => {
                if let Some(d) = &mut self.tray_editor {
                    d.setting_id = v;
                }
                Task::none()
            }
            DeviceExtMsg::TrayEditMin(v) => {
                if let Some(d) = &mut self.tray_editor {
                    d.nozzle_min = v;
                }
                Task::none()
            }
            DeviceExtMsg::TrayEditMax(v) => {
                if let Some(d) = &mut self.tray_editor {
                    d.nozzle_max = v;
                }
                Task::none()
            }
            DeviceExtMsg::SaveTrayEditor => {
                let Some(d) = self.tray_editor.clone() else {
                    return Task::none();
                };
                let setting = AmsFilamentSetting {
                    ams_id: d.ams_id,
                    slot_id: d.slot_id,
                    tray_id: None,
                    tray_info_idx: d.tray_info_idx.trim().to_string(),
                    setting_id: d.setting_id.trim().to_string(),
                    tray_color: d.tray_color.trim().trim_start_matches('#').to_uppercase(),
                    nozzle_temp_min: d.nozzle_min.trim().parse().unwrap_or(190),
                    nozzle_temp_max: d.nozzle_max.trim().parse().unwrap_or(230),
                    tray_type: d.tray_type.trim().to_string(),
                    cols: Vec::new(),
                    ctype: None,
                };
                self.tray_editor = None;
                self.dispatch_mqtt(
                    ctx,
                    mqtt::ams_filament_setting(mqtt::next_sequence_id(), &setting),
                    &format!("ams_filament_setting A{}S{}", d.ams_id, d.slot_id),
                )
            }
            DeviceExtMsg::AmsOptStartupRead(v) => {
                self.ams_startup_read = v;
                Task::none()
            }
            DeviceExtMsg::AmsOptTrayRead(v) => {
                self.ams_tray_read = v;
                Task::none()
            }
            DeviceExtMsg::AmsOptCalibrateRemain(v) => {
                self.ams_calibrate_remain = v;
                Task::none()
            }
            DeviceExtMsg::ApplyAmsUserSettings => self.dispatch_mqtt(
                ctx,
                mqtt::ams_user_setting(
                    mqtt::next_sequence_id(),
                    -1,
                    self.ams_startup_read,
                    self.ams_tray_read,
                    self.ams_calibrate_remain,
                ),
                "ams_user_setting applied",
            ),

            // Skip Objects (real mem:/16 get_project_file + interactive pick-image canvas)
            DeviceExtMsg::FetchSkipObjects => {
                if self.demo_mode {
                    self.skip_pick_canvas = Some(synthetic_skip_pick_canvas(
                        &self.skip_objects,
                        &self.selected_skip_ids,
                    ));
                    self.skip_fetch_status =
                        "Demo mode: refreshed plate 1 pick map (mem:/16).".into();
                    return Task::none();
                }
                let lan_ok = lan_ready(ctx.host, ctx.access_code);
                let tutk_ok = ctx.has_bearer && !ctx.serial.trim().is_empty();
                if !lan_ok && !tutk_ok {
                    self.skip_fetch_status =
                        "Need LAN IP + access code (:6000) or Cloud login (TUTK) for mem:/16."
                            .into();
                    return Task::none();
                }
                let plate_idx = ctx.machine.active_plate_index();
                self.skip_fetching = true;
                self.skip_fetch_status =
                    format!("Fetching plate {plate_idx} objects & pick map via mem:/16…");
                let host = ctx.host.trim().to_string();
                let code = ctx.access_code.trim().to_string();
                let serial = ctx.serial.trim().to_string();
                let fw = ctx.machine.ota_version.clone();
                let lan_hint = host
                    .parse::<Ipv4Addr>()
                    .ok()
                    .or_else(|| ctx.machine.lan_ip.trim().parse::<Ipv4Addr>().ok());
                Task::perform(
                    async move {
                        tokio::task::spawn_blocking(move || {
                            fetch_skip_objects_blocking(
                                &host, &code, &serial, &fw, lan_hint, lan_ok, tutk_ok, plate_idx,
                            )
                        })
                        .await
                        .map_err(|e| format!("worker join: {e}"))?
                    },
                    DeviceExtMsg::SkipObjectsLoaded,
                )
            }
            DeviceExtMsg::SkipObjectsLoaded(res) => {
                self.skip_fetching = false;
                match res {
                    Ok(payload) => {
                        self.skip_label_object_enabled = payload.label_object_enabled;
                        if !payload.objects.is_empty() {
                            self.set_active_plate_objects(payload.objects);
                        }
                        if let Some(pick_rgba) = payload.pick_rgba {
                            let bounds = extract_pick_image_bounds(
                                &pick_rgba,
                                payload.pick_width,
                                payload.pick_height,
                            );
                            // Ensure every object visible in pick_<N>.png is selectable even if
                            // slice_info.config had no name entry.
                            for &id in bounds.keys() {
                                if !self.skip_objects.iter().any(|o| o.id == id) {
                                    self.skip_objects.push(SkipObjectItem {
                                        id,
                                        name: format!("Object #{id}"),
                                        skipped: false,
                                    });
                                }
                            }
                            let skipped_set: BTreeSet<u32> = self
                                .skip_objects
                                .iter()
                                .filter(|o| o.skipped)
                                .map(|o| o.id)
                                .collect();
                            let display_handle = render_skip_pick_display(
                                payload.pick_width,
                                payload.pick_height,
                                &pick_rgba,
                                &self.selected_skip_ids,
                                &skipped_set,
                            );
                            self.skip_pick_canvas = Some(SkipPickCanvasData {
                                width: payload.pick_width,
                                height: payload.pick_height,
                                pick_rgba,
                                display_handle,
                                bounds,
                            });
                        }
                        if !self.skip_label_object_enabled {
                            self.skip_fetch_status = format!(
                                "Plate {} loaded ({}) — label_object_enabled=false; skipping is disabled for this G-code.",
                                payload.plate_idx, payload.source_note
                            );
                        } else if self.skip_objects.len() > SKIP_OBJECTS_MAX_COUNT {
                            self.skip_fetch_status = format!(
                                "Plate {} has {} objects (limit is {}) — skipping disabled.",
                                payload.plate_idx,
                                self.skip_objects.len(),
                                SKIP_OBJECTS_MAX_COUNT
                            );
                        } else {
                            self.skip_fetch_status = format!(
                                "Plate {} · {} object(s) loaded via {}. Click plate or list to select.",
                                payload.plate_idx,
                                self.skip_objects.len(),
                                payload.source_note
                            );
                        }
                    }
                    Err(err) => {
                        self.skip_fetch_status = format!("mem:/16 load unavailable: {err}");
                    }
                }
                Task::none()
            }
            DeviceExtMsg::SkipCanvasClick(u, v) => {
                if let Some(canvas) = &self.skip_pick_canvas {
                    let px = ((u.clamp(0.0, 0.9999) * canvas.width as f32) as u32)
                        .min(canvas.width.saturating_sub(1));
                    let py = ((v.clamp(0.0, 0.9999) * canvas.height as f32) as u32)
                        .min(canvas.height.saturating_sub(1));
                    let id =
                        pick_image_id_at(&canvas.pick_rgba, canvas.width, canvas.height, px, py);
                    if id > 0 {
                        let already_skipped = self
                            .skip_objects
                            .iter()
                            .find(|o| o.id == id)
                            .is_some_and(|o| o.skipped);
                        if already_skipped {
                            self.skip_fetch_status = format!("Object #{id} is already skipped.");
                            return Task::none();
                        }
                        if !self.skip_objects.iter().any(|o| o.id == id) {
                            self.skip_objects.push(SkipObjectItem {
                                id,
                                name: format!("Object #{id}"),
                                skipped: false,
                            });
                        }
                        let selected_now = if !self.selected_skip_ids.remove(&id) {
                            self.selected_skip_ids.insert(id);
                            true
                        } else {
                            false
                        };
                        let name = self
                            .skip_objects
                            .iter()
                            .find(|o| o.id == id)
                            .map(|o| o.name.as_str())
                            .unwrap_or("Object");
                        self.skip_fetch_status = if selected_now {
                            format!("Selected #{id} ({name}) to skip.")
                        } else {
                            format!("Deselected #{id} ({name}).")
                        };
                        self.rebuild_skip_pick_display();
                    }
                }
                Task::none()
            }
            DeviceExtMsg::ToggleSkipObject(id) => {
                if self
                    .skip_objects
                    .iter()
                    .find(|o| o.id == id)
                    .is_some_and(|o| o.skipped)
                {
                    return Task::none();
                }
                if !self.selected_skip_ids.remove(&id) {
                    self.selected_skip_ids.insert(id);
                }
                self.rebuild_skip_pick_display();
                Task::none()
            }
            DeviceExtMsg::SkipObjectIdInput(s) => {
                self.skip_id_input = s;
                Task::none()
            }
            DeviceExtMsg::AddSkipObjectId => {
                if let Ok(id) = self.skip_id_input.trim().parse::<u32>() {
                    if !self.skip_objects.iter().any(|o| o.id == id) {
                        self.skip_objects.push(SkipObjectItem {
                            id,
                            name: format!("Object #{id}"),
                            skipped: false,
                        });
                    }
                    self.selected_skip_ids.insert(id);
                    self.skip_id_input.clear();
                    self.rebuild_skip_pick_display();
                }
                Task::none()
            }
            DeviceExtMsg::RequestSkipObjects => {
                if !self.skip_label_object_enabled {
                    self.set_feedback(
                        "Cannot skip objects: label_object_enabled is false in this print's slice_info.config.",
                    );
                    return Task::none();
                }
                if self.skip_objects.len() > SKIP_OBJECTS_MAX_COUNT {
                    self.set_feedback(format!(
                        "Cannot skip objects: plate exceeds the {SKIP_OBJECTS_MAX_COUNT}-object firmware limit."
                    ));
                    return Task::none();
                }
                if !self.selected_skip_ids.is_empty() {
                    self.confirm_skip_open = true;
                }
                Task::none()
            }
            DeviceExtMsg::CancelSkipObjects => {
                self.confirm_skip_open = false;
                Task::none()
            }
            DeviceExtMsg::ConfirmSkipObjects => {
                self.confirm_skip_open = false;
                let ids: Vec<u32> = self.selected_skip_ids.iter().copied().collect();
                if ids.is_empty() {
                    return Task::none();
                }
                if !self.skip_label_object_enabled
                    || self.skip_objects.len() > SKIP_OBJECTS_MAX_COUNT
                {
                    self.set_feedback("Skip objects blocked by firmware plate constraint.");
                    return Task::none();
                }
                let abort_job = self.skip_would_abort_print();
                for item in &mut self.skip_objects {
                    if ids.contains(&item.id) {
                        item.skipped = true;
                    }
                }
                self.selected_skip_ids.clear();
                self.rebuild_skip_pick_display();
                if abort_job {
                    // Bambu Studio PartSkipDialog::on_ok: skipping ALL remaining objects
                    // sends command_task_abort (print.stop) instead of skip_objects.
                    self.dispatch_mqtt(
                        ctx,
                        mqtt::stop(mqtt::next_sequence_id()),
                        "stop print (all objects skipped)",
                    )
                } else {
                    self.dispatch_mqtt(
                        ctx,
                        mqtt::skip_objects(mqtt::next_sequence_id(), &ids),
                        &format!("skip_objects {:?}", ids),
                    )
                }
            }

            // Active-job cover auto-fetch (Cloud iot/user/task/<subtask_id> + LAN mem:/16 fallback)
            DeviceExtMsg::FetchActiveJobCover => {
                if self.demo_mode {
                    return Task::none();
                }
                let subtask_id = ctx.machine.subtask_id.trim().to_string();
                let plate_idx = ctx.machine.active_plate_index();
                let has_cloud = ctx.has_bearer && !subtask_id.is_empty() && subtask_id != "0";
                let lan_ok = lan_ready(ctx.host, ctx.access_code);
                if !has_cloud && !lan_ok {
                    return Task::none();
                }
                self.cover_fetching = true;
                let host = ctx.host.trim().to_string();
                let code = ctx.access_code.trim().to_string();
                let serial = ctx.serial.trim().to_string();
                Task::perform(
                    async move {
                        tokio::task::spawn_blocking(move || {
                            fetch_active_job_cover_blocking(
                                &subtask_id,
                                plate_idx,
                                has_cloud,
                                lan_ok,
                                &host,
                                &code,
                                &serial,
                            )
                        })
                        .await
                        .map_err(|e| format!("worker join: {e}"))?
                    },
                    DeviceExtMsg::ActiveJobCoverLoaded,
                )
            }
            DeviceExtMsg::ActiveJobCoverLoaded(res) => {
                self.cover_fetching = false;
                if let Ok(img) = res {
                    self.active_job_cover = Some(img);
                }
                Task::none()
            }

            // Print Options, AI (xcam) & Lights
            DeviceExtMsg::ToggleXcamSpaghetti(on) => self.dispatch_mqtt(
                ctx,
                mqtt::xcam_control_set(
                    mqtt::next_sequence_id(),
                    "spaghetti_detector",
                    on,
                    ctx.machine.xcam.print_halt,
                    Some(self.xcam_sensitivity.as_str()),
                ),
                &format!("spaghetti_detector={on}"),
            ),
            DeviceExtMsg::ToggleXcamPrintHalt(halt) => self.dispatch_mqtt(
                ctx,
                mqtt::xcam_control_set(
                    mqtt::next_sequence_id(),
                    "spaghetti_detector",
                    ctx.machine.xcam.spaghetti_detector,
                    halt,
                    Some(self.xcam_sensitivity.as_str()),
                ),
                &format!("xcam print_halt={halt}"),
            ),
            DeviceExtMsg::XcamSensitivity(sens) => {
                self.xcam_sensitivity = sens.clone();
                self.dispatch_mqtt(
                    ctx,
                    mqtt::xcam_control_set(
                        mqtt::next_sequence_id(),
                        "spaghetti_detector",
                        ctx.machine.xcam.spaghetti_detector,
                        ctx.machine.xcam.print_halt,
                        Some(&sens),
                    ),
                    &format!("xcam sensitivity={sens}"),
                )
            }
            DeviceExtMsg::ToggleXcamFirstLayer(on) => self.dispatch_mqtt(
                ctx,
                mqtt::xcam_control_set(
                    mqtt::next_sequence_id(),
                    "first_layer_inspector",
                    on,
                    false,
                    None,
                ),
                &format!("first_layer_inspector={on}"),
            ),
            DeviceExtMsg::ToggleXcamBuildplateMarker(on) => self.dispatch_mqtt(
                ctx,
                mqtt::xcam_control_set(
                    mqtt::next_sequence_id(),
                    "buildplate_marker_detector",
                    on,
                    false,
                    None,
                ),
                &format!("buildplate_marker_detector={on}"),
            ),
            DeviceExtMsg::ToggleOptNozzleClump(on) => {
                self.opt_nozzle_clump = on;
                self.dispatch_mqtt(
                    ctx,
                    mqtt::print_option(
                        mqtt::next_sequence_id(),
                        &PrintOptionCmd {
                            nozzle_blob_detect: Some(on),
                            ..PrintOptionCmd::default()
                        },
                    ),
                    &format!("nozzle_blob_detect={on}"),
                )
            }
            DeviceExtMsg::ToggleOptAirPrint(on) => {
                self.opt_air_print = on;
                self.dispatch_mqtt(
                    ctx,
                    mqtt::print_option(
                        mqtt::next_sequence_id(),
                        &PrintOptionCmd {
                            air_print_detect: Some(on),
                            ..PrintOptionCmd::default()
                        },
                    ),
                    &format!("air_print_detect={on}"),
                )
            }
            DeviceExtMsg::ToggleOptAutoRecovery(on) => {
                self.opt_auto_recovery = on;
                self.dispatch_mqtt(
                    ctx,
                    mqtt::print_option(
                        mqtt::next_sequence_id(),
                        &PrintOptionCmd {
                            auto_recovery: Some(on),
                            ..PrintOptionCmd::default()
                        },
                    ),
                    &format!("auto_recovery={on}"),
                )
            }
            DeviceExtMsg::ToggleOptFilamentTangle(on) => {
                self.opt_filament_tangle = on;
                self.dispatch_mqtt(
                    ctx,
                    mqtt::print_option(
                        mqtt::next_sequence_id(),
                        &PrintOptionCmd {
                            filament_tangle_detect: Some(on),
                            ..PrintOptionCmd::default()
                        },
                    ),
                    &format!("filament_tangle_detect={on}"),
                )
            }
            DeviceExtMsg::ToggleOptAutoSwitchFilament(on) => {
                self.opt_auto_switch_filament = on;
                self.dispatch_mqtt(
                    ctx,
                    mqtt::print_option(
                        mqtt::next_sequence_id(),
                        &PrintOptionCmd {
                            auto_switch_filament: Some(on),
                            ..PrintOptionCmd::default()
                        },
                    ),
                    &format!("auto_switch_filament={on}"),
                )
            }
            DeviceExtMsg::ToggleOptSound(on) => {
                self.opt_sound = on;
                self.dispatch_mqtt(
                    ctx,
                    mqtt::print_option(
                        mqtt::next_sequence_id(),
                        &PrintOptionCmd {
                            sound_enable: Some(on),
                            ..PrintOptionCmd::default()
                        },
                    ),
                    &format!("sound_enable={on}"),
                )
            }
            DeviceExtMsg::ToggleLight1(on) => {
                self.light1_on = on;
                self.dispatch_mqtt(
                    ctx,
                    mqtt::chamber_light(mqtt::next_sequence_id(), on),
                    if on {
                        "chamber light 1 on"
                    } else {
                        "chamber light 1 off"
                    },
                )
            }
            DeviceExtMsg::ToggleLight2(on) => {
                self.light2_on = on;
                self.dispatch_mqtt(
                    ctx,
                    mqtt::chamber_light2(mqtt::next_sequence_id(), on),
                    if on {
                        "chamber light 2 on"
                    } else {
                        "chamber light 2 off"
                    },
                )
            }

            // HMS 31B actions
            DeviceExtMsg::OpenWikiUrl(url) => {
                if url.trim().is_empty() {
                    self.set_feedback("No wiki URL available for this HMS alert.");
                } else {
                    match open_default_browser(&url) {
                        Ok(()) => self.set_feedback(format!("Opened HMS Wiki: {url}")),
                        Err(err) => self.set_feedback(format!("Wiki URL: {url} ({err})")),
                    }
                }
                Task::none()
            }
            DeviceExtMsg::HmsExecuteAction {
                err_code,
                action,
                wiki_url,
            } => {
                if action.kind == HmsActionKind::Cancel {
                    self.hms_entries.retain(|e| e.long_error_code != err_code);
                    if self
                        .print_error_entry
                        .as_ref()
                        .is_some_and(|e| e.error_code == err_code)
                    {
                        self.print_error_entry = None;
                    }
                    self.set_feedback(format!("Dismissed HMS {err_code}"));
                    return Task::none();
                }
                if action.kind == HmsActionKind::OpenAssistant {
                    if !wiki_url.is_empty() {
                        let _ = open_default_browser(&wiki_url);
                        self.set_feedback(format!("Opened HMS Assistant: {wiki_url}"));
                    } else {
                        self.set_feedback(format!("HMS Assistant requested for {err_code}"));
                    }
                    return Task::none();
                }
                if action.kind == HmsActionKind::OpenLiveview {
                    self.subtab = DeviceSubTab::Status;
                    self.set_feedback("Switched to Live Camera view.");
                    return Task::none();
                }
                if action.kind == HmsActionKind::OpenRack {
                    self.subtab = DeviceSubTab::Status;
                    self.set_feedback("Showing Vortex Nozzle Rack panel.");
                    return Task::none();
                }
                if let Some(payload) = action.to_mqtt_command(
                    mqtt::next_sequence_id(),
                    &err_code,
                    &ctx.machine.job_id,
                    &ctx.machine.subtask_id,
                    ctx.machine.print_error,
                ) {
                    self.dispatch_mqtt(
                        ctx,
                        payload,
                        &format!("HMS {} ({})", action.label, err_code),
                    )
                } else {
                    self.set_feedback(format!("HMS action '{}' handled locally", action.label));
                    Task::none()
                }
            }

            // OTA Firmware
            DeviceExtMsg::CheckCloudFirmware => {
                if self.demo_mode {
                    self.ota_status =
                        "Demo: 1 firmware update available (01.01.03.00 → 01.01.04.00).".into();
                    return Task::none();
                }
                let serial = ctx.serial.trim().to_string();
                if serial.is_empty() {
                    self.ota_status = "Select a printer serial first.".into();
                    return Task::none();
                }
                self.ota_status = "Checking /v1/iot-service/api/user/device/version…".into();
                Task::perform(
                    async move {
                        tokio::task::spawn_blocking(move || {
                            run_cloud(|api| {
                                let val = api.get_device_version(&serial, false)?;
                                Ok(parse_cloud_firmware_updates(&val))
                            })
                        })
                        .await
                        .map_err(|e| format!("worker join: {e}"))?
                    },
                    DeviceExtMsg::CloudFirmwareLoaded,
                )
            }
            DeviceExtMsg::CloudFirmwareLoaded(res) => {
                match res {
                    Ok(list) => {
                        let newer = filter_newer_firmware_updates(&list, ctx.machine);
                        self.ota_status = if newer.is_empty() {
                            if ctx.machine.ota_version.is_empty() {
                                "Printer firmware is up to date (/device/version).".into()
                            } else {
                                format!("Up to date ({})", ctx.machine.ota_version)
                            }
                        } else {
                            format!("{} firmware update(s) available.", newer.len())
                        };
                        self.cloud_fw_updates = list;
                    }
                    Err(err) => {
                        self.ota_status = format!("OTA check failed: {err}");
                    }
                }
                Task::none()
            }
            DeviceExtMsg::RequestOta(action) => {
                self.pending_ota = Some(action);
                Task::none()
            }
            DeviceExtMsg::CancelOta => {
                self.pending_ota = None;
                Task::none()
            }
            DeviceExtMsg::ConfirmOta => {
                let Some(action) = self.pending_ota.take() else {
                    return Task::none();
                };
                match action {
                    OtaConfirmAction::ConfirmUpgrade => self.dispatch_mqtt(
                        ctx,
                        mqtt::upgrade_confirm(mqtt::next_sequence_id()),
                        "upgrade_confirm sent",
                    ),
                    OtaConfirmAction::WtmUpgrade(module) => self.dispatch_mqtt(
                        ctx,
                        mqtt::upgrade_wtm(mqtt::next_sequence_id(), &module),
                        &format!("wtm_upgrade({module}) sent"),
                    ),
                }
            }

            // Account, Print History, Cloud Presets, Rename & Bind
            DeviceExtMsg::RefreshProfile => {
                if self.demo_mode {
                    self.set_feedback("Demo profile active.");
                    return Task::none();
                }
                Task::perform(
                    async move {
                        tokio::task::spawn_blocking(|| run_cloud(|api| api.profile()))
                            .await
                            .map_err(|e| format!("worker join: {e}"))?
                    },
                    DeviceExtMsg::ProfileLoaded,
                )
            }
            DeviceExtMsg::ProfileLoaded(res) => {
                match res {
                    Ok(p) => {
                        let label = if !p.name.is_empty() {
                            p.name.clone()
                        } else {
                            p.user_id.clone()
                        };
                        self.pending_sync.profile_name = Some(label.clone());
                        self.set_feedback(format!("Loaded cloud profile: {label}"));
                        self.profile = Some(p);
                    }
                    Err(err) => self.set_feedback(format!("Profile failed: {err}")),
                }
                Task::none()
            }
            DeviceExtMsg::RequestLogout => {
                self.confirm_logout = true;
                Task::none()
            }
            DeviceExtMsg::CancelLogout => {
                self.confirm_logout = false;
                Task::none()
            }
            DeviceExtMsg::ConfirmLogout => {
                self.confirm_logout = false;
                if self.demo_mode {
                    self.profile = None;
                    self.set_feedback("Demo mode: logged out.");
                    return Task::none();
                }
                Task::perform(
                    async move {
                        tokio::task::spawn_blocking(|| {
                            let _ = run_cloud(|api| api.logout());
                            let dir = default_config_dir();
                            let empty = CloudSession::default();
                            save_cloud_session(&dir, &empty).map_err(|e| e.to_string())?;
                            Ok(())
                        })
                        .await
                        .map_err(|e| format!("worker join: {e}"))?
                    },
                    DeviceExtMsg::LogoutFinished,
                )
            }
            DeviceExtMsg::LogoutFinished(res) => {
                match res {
                    Ok(()) => {
                        self.profile = None;
                        self.pending_sync.logged_out = true;
                        self.set_feedback("Logged out of Bambu cloud.");
                    }
                    Err(err) => self.set_feedback(format!("Logout error: {err}")),
                }
                Task::none()
            }
            DeviceExtMsg::RefreshHistory => {
                if self.demo_mode {
                    self.set_feedback("Demo mode: 3 print history tasks shown.");
                    return Task::none();
                }
                let serial = ctx.serial.trim().to_string();
                Task::perform(
                    async move {
                        tokio::task::spawn_blocking(move || {
                            run_cloud(|api| {
                                let dev_opt = (!serial.is_empty()).then_some(serial.as_str());
                                let resp = api.get_user_tasks(dev_opt, 0, 0, 20)?;
                                let items: Vec<PrintHistoryItem> = resp
                                    .hits
                                    .into_iter()
                                    .map(|t| PrintHistoryItem {
                                        id: t.id,
                                        title: if t.title.is_empty() {
                                            t.design_title
                                        } else {
                                            t.title
                                        },
                                        device_name: t.device_name,
                                        device_id: t.device_id,
                                        status: t.status,
                                        start_time: t.start_time,
                                        mode: t.mode,
                                    })
                                    .collect();
                                Ok((resp.total, items))
                            })
                        })
                        .await
                        .map_err(|e| format!("worker join: {e}"))?
                    },
                    DeviceExtMsg::HistoryLoaded,
                )
            }
            DeviceExtMsg::HistoryLoaded(res) => {
                match res {
                    Ok((total, items)) => {
                        self.history_total = total;
                        self.set_feedback(format!(
                            "Loaded {} of {total} print history tasks",
                            items.len()
                        ));
                        self.history = items;
                    }
                    Err(err) => self.set_feedback(format!("Print history failed: {err}")),
                }
                Task::none()
            }
            DeviceExtMsg::RefreshPresets => {
                if self.demo_mode {
                    self.presets_status = "Demo: 3 cloud user presets synced.".into();
                    return Task::none();
                }
                self.presets_status = "Syncing /v1/iot-service/api/slicer/setting…".into();
                Task::perform(
                    async move {
                        tokio::task::spawn_blocking(|| {
                            run_cloud(|api| {
                                let metas = list_user_presets(
                                    api,
                                    Some(elysian_protocol::SLICER_CLIENT_VERSION),
                                )?;
                                let cache_dir = default_config_dir().join("cloud_presets");
                                let _ = std::fs::create_dir_all(&cache_dir);
                                let mut downloaded = Vec::with_capacity(metas.len());
                                for meta in metas {
                                    let values =
                                        get_user_preset(api, &meta.setting_id).unwrap_or_default();
                                    if !values.is_empty() {
                                        let safe_id: String = meta
                                            .setting_id
                                            .chars()
                                            .filter(|c| {
                                                c.is_ascii_alphanumeric() || *c == '_' || *c == '-'
                                            })
                                            .collect();
                                        if !safe_id.is_empty() {
                                            if let Ok(json_str) =
                                                serde_json::to_string_pretty(&values)
                                            {
                                                let _ = std::fs::write(
                                                    cache_dir.join(format!("{safe_id}.json")),
                                                    json_str,
                                                );
                                            }
                                        }
                                    }
                                    downloaded.push(DownloadedCloudPreset { meta, values });
                                }
                                Ok(downloaded)
                            })
                        })
                        .await
                        .map_err(|e| format!("worker join: {e}"))?
                    },
                    DeviceExtMsg::PresetsLoaded,
                )
            }
            DeviceExtMsg::PresetsLoaded(res) => {
                match res {
                    Ok(downloaded) => {
                        let with_values =
                            downloaded.iter().filter(|d| !d.values.is_empty()).count();
                        self.presets_status = format!(
                            "Synced {} cloud user preset(s) ({with_values} downloaded into Prepare).",
                            downloaded.len()
                        );
                        self.presets = downloaded.iter().map(|d| d.meta.clone()).collect();
                        self.downloaded_presets = downloaded;
                    }
                    Err(err) => {
                        self.presets_status = format!("Cloud presets sync failed: {err}");
                    }
                }
                Task::none()
            }
            DeviceExtMsg::RenameInput(s) => {
                self.rename_input = s;
                Task::none()
            }
            DeviceExtMsg::RenameDevice => {
                let new_name = self.rename_input.trim().to_string();
                let serial = ctx.serial.trim().to_string();
                if new_name.is_empty() || serial.is_empty() {
                    self.set_feedback("Enter both a selected serial and a new printer name.");
                    return Task::none();
                }
                if self.demo_mode {
                    self.set_feedback(format!("Demo mode: renamed printer to '{new_name}'."));
                    return Task::none();
                }
                Task::perform(
                    async move {
                        tokio::task::spawn_blocking(move || {
                            run_cloud(|api| {
                                api.rename_device(&serial, &new_name)?;
                                Ok(format!("Renamed printer to '{new_name}'"))
                            })
                        })
                        .await
                        .map_err(|e| format!("worker join: {e}"))?
                    },
                    DeviceExtMsg::RenameFinished,
                )
            }
            DeviceExtMsg::RenameFinished(res) => {
                match res {
                    Ok(msg) => self.set_feedback(msg),
                    Err(err) => self.set_feedback(format!("Rename failed: {err}")),
                }
                Task::none()
            }
            DeviceExtMsg::BindPinInput(s) => {
                self.bind_pin_input = s;
                Task::none()
            }
            DeviceExtMsg::SubmitPinBind => {
                let pin = self.bind_pin_input.trim().to_string();
                if pin.is_empty() {
                    self.bind_status = "Enter the printer screen PIN code.".into();
                    return Task::none();
                }
                if self.demo_mode {
                    self.bind_status = format!("Demo mode: PIN bind validated for code '{pin}'.");
                    return Task::none();
                }
                self.bind_status = "Submitting PIN bind…".into();
                Task::perform(
                    async move {
                        tokio::task::spawn_blocking(move || {
                            run_cloud(|api| {
                                let dev_id = pin_bind(api, &pin)
                                    .map_err(|e| CloudApiError::Message(e.to_string()))?;
                                Ok(format!("Bound printer: {dev_id}"))
                            })
                        })
                        .await
                        .map_err(|e| format!("worker join: {e}"))?
                    },
                    DeviceExtMsg::BindActionFinished,
                )
            }
            DeviceExtMsg::DetectLanBind => {
                let host = if !ctx.host.trim().is_empty() {
                    ctx.host.trim().to_string()
                } else {
                    ctx.machine.lan_ip.trim().to_string()
                };
                if host.is_empty() {
                    self.bind_status = "Enter a printer LAN IP first to probe TCP :3000.".into();
                    return Task::none();
                }
                if self.demo_mode {
                    self.bind_status =
                        format!("Demo: :3000 detect on {host} → Bambu Lab H2C (31B00A000000001) · bind=bound.");
                    return Task::none();
                }
                self.bind_status = format!("Probing {host}:3000 (bind-detect)…");
                Task::perform(
                    async move {
                        tokio::task::spawn_blocking(move || {
                            let res = bind_detect(&host, Duration::from_secs(4))
                                .map_err(|e| e.to_string())?;
                            Ok(format!(
                                "Detected {} ({}) · model {} · fw {} · bind={}",
                                if res.dev_name.is_empty() {
                                    "Printer"
                                } else {
                                    res.dev_name.as_str()
                                },
                                res.dev_id,
                                res.model_id,
                                res.version,
                                res.bind_state
                            ))
                        })
                        .await
                        .map_err(|e| format!("worker join: {e}"))?
                    },
                    DeviceExtMsg::BindActionFinished,
                )
            }
            DeviceExtMsg::QueryBindStatus => {
                let serial = ctx.serial.trim().to_string();
                if serial.is_empty() {
                    self.bind_status = "No device serial selected.".into();
                    return Task::none();
                }
                if self.demo_mode {
                    self.bind_status = format!("Demo: {serial} bound & online.");
                    return Task::none();
                }
                self.bind_status = "Checking bind status…".into();
                Task::perform(
                    async move {
                        tokio::task::spawn_blocking(move || {
                            run_cloud(|api| {
                                let v = query_bind_status(api, &[serial.as_str()])
                                    .map_err(|e| CloudApiError::Message(e.to_string()))?;
                                Ok(format!(
                                    "Bind status: {}",
                                    v.get("message").and_then(Value::as_str).unwrap_or("ok")
                                ))
                            })
                        })
                        .await
                        .map_err(|e| format!("worker join: {e}"))?
                    },
                    DeviceExtMsg::BindActionFinished,
                )
            }
            DeviceExtMsg::RequestUnbind => {
                self.confirm_unbind = true;
                Task::none()
            }
            DeviceExtMsg::CancelUnbind => {
                self.confirm_unbind = false;
                Task::none()
            }
            DeviceExtMsg::ConfirmUnbind => {
                self.confirm_unbind = false;
                let serial = ctx.serial.trim().to_string();
                if serial.is_empty() {
                    self.bind_status = "No printer serial to unbind.".into();
                    return Task::none();
                }
                if self.demo_mode {
                    self.bind_status = format!("Demo mode: unbind guard confirmed for {serial}.");
                    return Task::none();
                }
                Task::perform(
                    async move {
                        tokio::task::spawn_blocking(move || {
                            run_cloud(|api| {
                                unbind_device(api, &serial)
                                    .map_err(|e| CloudApiError::Message(e.to_string()))?;
                                Ok(format!("Unbound printer {serial}"))
                            })
                        })
                        .await
                        .map_err(|e| format!("worker join: {e}"))?
                    },
                    DeviceExtMsg::BindActionFinished,
                )
            }
            DeviceExtMsg::BindActionFinished(res) => {
                self.bind_status = match res {
                    Ok(m) => m,
                    Err(e) => format!("Bind action failed: {e}"),
                };
                Task::none()
            }

            // Filament Manager v2 Cloud Sync
            DeviceExtMsg::FilamentV2Sync => {
                if self.demo_mode {
                    self.filament_v2_status = format!(
                        "Demo: {} spools synced (/v1/design-user-service/my/filament/v2).",
                        self.cloud_spools.len()
                    );
                    return Task::none();
                }
                self.filament_v2_status =
                    "Syncing /v1/design-user-service/my/filament/v2 (hits)…".into();
                Task::perform(
                    async move {
                        tokio::task::spawn_blocking(|| run_cloud(|api| api.list_filaments()))
                            .await
                            .map_err(|e| format!("worker join: {e}"))?
                    },
                    DeviceExtMsg::FilamentV2Loaded,
                )
            }
            DeviceExtMsg::FilamentV2Loaded(res) => {
                match res {
                    Ok(spools) => {
                        let matched = count_ams_tray_uuid_matches(&spools, ctx.ams);
                        self.filament_v2_status = format!(
                            "Loaded {} cloud v2 spool(s) ({matched} matched to AMS trays).",
                            spools.len()
                        );
                        self.slot_mapping_summary = format!(
                            "{matched}/{} AMS trays matched (RFID + cloud slot mappings)",
                            ctx.ams.trays.len()
                        );
                        self.pending_synced_spools = Some(spools.clone());
                        self.cloud_spools = spools;
                    }
                    Err(err) => {
                        self.filament_v2_status = format!("Filament v2 sync failed: {err}");
                    }
                }
                Task::none()
            }
            DeviceExtMsg::FilamentV2FetchConfig => {
                if self.demo_mode {
                    self.filament_config_summary =
                        "Demo: Filament v2 config active · tray_uuid matching enabled.".into();
                    return Task::none();
                }
                Task::perform(
                    async move {
                        tokio::task::spawn_blocking(|| {
                            run_cloud(|api| {
                                let cfg = api.get_filament_config()?;
                                let keys = cfg.as_object().map(|o| o.len()).unwrap_or(0);
                                Ok(format!("Fetched filament/config ({keys} root keys)"))
                            })
                        })
                        .await
                        .map_err(|e| format!("worker join: {e}"))?
                    },
                    DeviceExtMsg::FilamentV2ConfigLoaded,
                )
            }
            DeviceExtMsg::FilamentV2ConfigLoaded(res) => {
                self.filament_config_summary = match res {
                    Ok(m) => m,
                    Err(e) => format!("Config fetch failed: {e}"),
                };
                Task::none()
            }
            DeviceExtMsg::FilamentV2CheckSoftMatch => {
                if self.demo_mode {
                    self.filament_v2_status = format!(
                        "Demo: {} pending soft-match candidate(s).",
                        self.soft_matches.len()
                    );
                    return Task::none();
                }
                let serial = ctx.serial.trim().to_string();
                Task::perform(
                    async move {
                        tokio::task::spawn_blocking(move || {
                            run_cloud(|api| {
                                let resp = api.get_soft_match_pending(&serial, "")?;
                                Ok(parse_soft_match_items(&resp.hits, &resp.candidates))
                            })
                        })
                        .await
                        .map_err(|e| format!("worker join: {e}"))?
                    },
                    DeviceExtMsg::FilamentV2SoftMatchLoaded,
                )
            }
            DeviceExtMsg::FilamentV2SoftMatchLoaded(res) => {
                match res {
                    Ok(items) => {
                        self.filament_v2_status = format!("Pending soft-matches: {}", items.len());
                        self.soft_matches = items;
                    }
                    Err(err) => {
                        self.filament_v2_status = format!("Soft-match check failed: {err}");
                    }
                }
                Task::none()
            }
            DeviceExtMsg::FilamentV2SoftMatchAction {
                action,
                spool_id,
                target_spool_id,
            } => {
                if self.demo_mode {
                    self.soft_matches
                        .retain(|m| m.spool.spool_id.parse::<i64>().unwrap_or(0) != spool_id);
                    self.filament_v2_status =
                        format!("Demo: soft-match '{action}' applied to spool {spool_id}.");
                    return Task::none();
                }
                Task::perform(
                    async move {
                        tokio::task::spawn_blocking(move || {
                            run_cloud(|api| {
                                api.post_soft_match_pending(action, spool_id, target_spool_id)?;
                                Ok(format!(
                                    "Soft-match '{action}' submitted (spool {spool_id} → target {target_spool_id})"
                                ))
                            })
                        })
                        .await
                        .map_err(|e| format!("worker join: {e}"))?
                    },
                    DeviceExtMsg::FilamentV2SoftMatchDone,
                )
            }
            DeviceExtMsg::FilamentV2SoftMatchDone(res) => {
                self.filament_v2_status = match res {
                    Ok(m) => m,
                    Err(e) => format!("Soft-match action failed: {e}"),
                };
                Task::none()
            }
            DeviceExtMsg::FilamentV2SyncSlotMappings => {
                let matched = count_ams_tray_uuid_matches(&self.cloud_spools, ctx.ams);
                if self.demo_mode {
                    self.slot_mapping_summary = format!(
                        "Demo: synced {matched}/{} AMS slot mappings via /slot-mappings/sync.",
                        ctx.ams.trays.len()
                    );
                    return Task::none();
                }
                let dev_id = ctx.serial.trim().to_string();
                let params = build_slot_mappings_sync_params(
                    &dev_id,
                    &self.cloud_spools,
                    ctx.ams,
                    ctx.machine,
                );
                let count = params.mappings.len();
                Task::perform(
                    async move {
                        tokio::task::spawn_blocking(move || {
                            run_cloud(|api| {
                                api.sync_slot_mappings(&params)?;
                                Ok(format!(
                                    "Synced {count} AMS slot mapping(s) via /slot-mappings/sync ({matched} matched)"
                                ))
                            })
                        })
                        .await
                        .map_err(|e| format!("worker join: {e}"))?
                    },
                    DeviceExtMsg::FilamentV2SlotMappingsDone,
                )
            }
            DeviceExtMsg::FilamentV2SlotMappingsDone(res) => {
                self.slot_mapping_summary = match res {
                    Ok(m) => m,
                    Err(e) => format!("Slot mapping sync failed: {e}"),
                };
                Task::none()
            }
            DeviceExtMsg::FilamentV2BindCloudSpool(idx) => {
                if let Some(spool) = self.cloud_spools.get(idx).cloned() {
                    let label = spool.label();
                    self.pending_bind_spool = Some(spool);
                    self.filament_v2_status =
                        format!("Bound cloud spool '{label}' to active Prepare filament slot.");
                }
                Task::none()
            }

            DeviceExtMsg::CommandFinished(res) => {
                match res {
                    Ok(msg) => self.set_feedback(msg),
                    Err(err) => self.set_feedback(format!("Command error: {err}")),
                }
                Task::none()
            }
        }
    }

    fn set_feedback(&mut self, msg: impl Into<String>) {
        let s = msg.into();
        self.last_feedback = s.clone();
        self.pending_sync.status = Some(s);
    }

    fn apply_session_snapshot(&mut self, snap: SessionSnapshot) {
        self.lan_connected = snap.lan_connected;
        self.cloud_connected = snap.cloud_connected;
        if snap.lan_connected {
            self.had_lan = true;
        }
        self.transport_badge = compute_transport_badge(
            snap.lan_connected,
            snap.cloud_connected,
            snap.transport,
            self.had_lan,
            self.demo_mode,
        );

        // Decode per-model 31B HMS catalog + actions
        let catalog = HmsCatalog::load_for_device(default_config_dir(), &snap.serial, "en");
        self.hms_model_prefix = catalog.model_prefix.clone();
        self.hms_entries = snap
            .machine
            .hms
            .iter()
            .map(|code| catalog.resolve_hms(*code, &snap.serial))
            .collect();
        self.print_error_entry = if snap.machine.print_error != 0 {
            Some(catalog.resolve_print_error(snap.machine.print_error, &snap.serial))
        } else {
            None
        };
        let hms_lines: Vec<String> = self
            .hms_entries
            .iter()
            .map(|e| format!("[{}] {} — {}", e.severity.label(), e.dashed_code, e.message))
            .collect();

        // Sync live fans (0..=15 H2C scale + 0..=255 legacy) without clobbering active slider drags
        let now = Instant::now();
        if !self.fan_dirty_until[0].is_some_and(|t| now < t) {
            self.fan_dirty_until[0] = None;
            self.part_fan_pct = fan_u8_to_pct(snap.machine.cooling_fan);
        }
        if !self.fan_dirty_until[1].is_some_and(|t| now < t) {
            self.fan_dirty_until[1] = None;
            self.aux_fan_pct = fan_u8_to_pct(snap.machine.aux_fan);
        }
        if !self.fan_dirty_until[2].is_some_and(|t| now < t) {
            self.fan_dirty_until[2] = None;
            self.chamber_fan_pct = fan_u8_to_pct(snap.machine.chamber_fan);
        }

        // Initialize thermal inputs from live target temperatures (never clobber active edits)
        let (_, r_tar, _, l_tar) = h2c_nozzle_temps(&snap.machine);
        if !self.thermal_inputs_initialized {
            let any_live = r_tar > 0.0
                || l_tar > 0.0
                || snap.machine.bed_target_c > 0.0
                || snap.machine.chamber_target_c > 0.0;
            if any_live {
                if !self.nozzle_right_dirty && r_tar > 0.0 {
                    self.nozzle_right_input = format!("{r_tar:.0}");
                }
                if !self.nozzle_left_dirty && l_tar > 0.0 {
                    self.nozzle_left_input = format!("{l_tar:.0}");
                }
                if !self.bed_temp_dirty && snap.machine.bed_target_c > 0.0 {
                    self.bed_temp_input = format!("{:.0}", snap.machine.bed_target_c);
                }
                if !self.chamber_temp_dirty && snap.machine.chamber_target_c > 0.0 {
                    self.chamber_temp_input = format!("{:.0}", snap.machine.chamber_target_c);
                }
                self.thermal_inputs_initialized = true;
            }
        }

        // Sync live Print Options, AI (xcam.cfg), Lights 1 & 2, AMS User Settings & Skip Objects
        if snap.machine.print_options.parsed {
            self.opt_nozzle_clump = snap.machine.print_options.nozzle_blob_detect;
            self.opt_air_print = snap.machine.print_options.air_print_detect;
            self.opt_auto_recovery = snap.machine.print_options.auto_recovery;
            self.opt_filament_tangle = snap.machine.print_options.filament_tangle_detect;
            self.opt_auto_switch_filament = snap.machine.print_options.auto_switch_filament;
            self.opt_sound = snap.machine.print_options.sound_enable;
        } else if snap.machine.xcam.cfg_present {
            self.opt_nozzle_clump = snap.machine.xcam.nozzle_clumping_detector;
            self.opt_air_print = snap.machine.xcam.air_printing_detector;
        }
        self.light1_on = snap.machine.chamber_light_on;
        self.light2_on = snap.machine.chamber_light2_on;
        if let Some(v) = snap.ams.startup_read_option {
            self.ams_startup_read = v;
        }
        if let Some(v) = snap.ams.tray_read_option {
            self.ams_tray_read = v;
        }
        if snap.ams.reports_hardware() {
            self.ams_calibrate_remain = snap.ams.calibrate_remain_flag;
        }
        if !snap.machine.xcam.halt_print_sensitivity.is_empty() {
            self.xcam_sensitivity = snap.machine.xcam.halt_print_sensitivity.clone();
        }
        if !snap.machine.ipcam.resolution.is_empty()
            && snap.machine.ipcam.tutk_ready()
            && (self.camera_transport_label.is_empty() || self.camera_transport_label == "Idle")
        {
            self.camera_transport_label = format!("TUTK {}", snap.machine.ipcam.resolution);
        }

        // Sync live skipped objects (`print.s_obj`)
        if !snap.machine.skipped_objects.is_empty() {
            for &skipped_id in &snap.machine.skipped_objects {
                self.selected_skip_ids.remove(&skipped_id);
                if let Some(item) = self.skip_objects.iter_mut().find(|o| o.id == skipped_id) {
                    item.skipped = true;
                } else {
                    self.skip_objects.push(SkipObjectItem {
                        id: skipped_id,
                        name: format!("Object #{skipped_id}"),
                        skipped: true,
                    });
                }
            }
            self.rebuild_skip_pick_display();
        }

        // Sync rename_input with real printer name once when empty
        if self.rename_input.is_empty()
            && !snap.machine.name.is_empty()
            && snap.machine.name != snap.machine.subtask_name
        {
            self.rename_input = snap.machine.name.clone();
        }

        let summary = format_h2c_status_line(&snap.machine, &snap.ams);
        self.pending_sync.discovered_host = snap
            .lan_ip
            .clone()
            .filter(|s| !s.is_empty())
            .or_else(|| (!snap.machine.lan_ip.is_empty()).then(|| snap.machine.lan_ip.clone()));
        self.pending_sync.machine = Some(snap.machine);
        self.pending_sync.ams = Some(snap.ams);
        self.pending_sync.hms_lines = Some(hms_lines);
        self.pending_sync.mqtt_status = Some(summary);
    }

    /// True when confirming the currently selected skips would leave zero unskipped objects
    /// on the plate (in which case Bambu Studio sends `command_task_abort` / `print.stop`).
    pub fn skip_would_abort_print(&self) -> bool {
        if self.skip_objects.is_empty() || self.selected_skip_ids.is_empty() {
            return false;
        }
        self.skip_objects
            .iter()
            .filter(|o| !o.skipped && !self.selected_skip_ids.contains(&o.id))
            .count()
            == 0
    }

    fn rebuild_skip_pick_display(&mut self) {
        let skipped_set: BTreeSet<u32> = self
            .skip_objects
            .iter()
            .filter(|o| o.skipped)
            .map(|o| o.id)
            .collect();
        if let Some(canvas) = &mut self.skip_pick_canvas {
            canvas.display_handle = render_skip_pick_display(
                canvas.width,
                canvas.height,
                &canvas.pick_rgba,
                &self.selected_skip_ids,
                &skipped_set,
            );
        }
    }

    fn dispatch_mqtt(
        &mut self,
        ctx: &DeviceContext<'_>,
        payload: String,
        label: &str,
    ) -> Task<DeviceExtMsg> {
        let label_owned = label.to_string();
        if self.demo_mode {
            self.set_feedback(format!("Demo: {label_owned}"));
            return Task::none();
        }
        if let Some(session) = self.active_session.clone() {
            return Task::perform(
                async move {
                    session
                        .publish(payload, Duration::from_secs(5))
                        .await
                        .map(|_| format!("{label_owned} (live session)"))
                        .map_err(|e| e.to_string())
                },
                DeviceExtMsg::CommandFinished,
            );
        }
        // Fallback: one-shot signed LAN or Cloud publish
        let host = ctx.host.trim().to_string();
        let code = ctx.access_code.trim().to_string();
        let serial = ctx.serial.trim().to_string();
        let has_bearer = ctx.has_bearer;
        Task::perform(
            async move {
                if lan_ready(&host, &code) {
                    let creds = load_from_dir(default_config_dir()).unwrap_or_default();
                    let cfg = SessionConfig {
                        serial: serial.clone(),
                        lan_host: Some(host),
                        lan_access_code: Some(code),
                        cloud: None,
                        credentials: creds,
                        ..SessionConfig::new(serial)
                    };
                    let sess = MqttSession::spawn(cfg);
                    let _ = sess.wait_connected(Duration::from_secs(3)).await;
                    let res = sess.publish(payload, Duration::from_secs(5)).await;
                    sess.shutdown().await;
                    res.map(|_| label_owned).map_err(|e| e.to_string())
                } else if has_bearer {
                    let mut cloud =
                        load_cloud_session(default_config_dir()).map_err(|e| e.to_string())?;
                    if !serial.is_empty() {
                        cloud.serial = serial;
                    }
                    let target_serial = cloud.serial.clone();
                    let creds = load_from_dir(default_config_dir()).unwrap_or_default();
                    let mut cfg = SessionConfig::new(target_serial);
                    cfg.cloud = Some(cloud);
                    cfg.credentials = creds;
                    let sess = MqttSession::spawn(cfg);
                    let _ = sess.wait_connected(Duration::from_secs(3)).await;
                    let res = sess.publish(payload, Duration::from_secs(5)).await;
                    sess.shutdown().await;
                    res.map(|_| format!("{label_owned} (cloud)"))
                        .map_err(|e| e.to_string())
                } else {
                    Err(
                        "No printer connected (configure LAN IP + access code or Cloud login)"
                            .into(),
                    )
                }
            },
            DeviceExtMsg::CommandFinished,
        )
    }

    // =========================================================================
    // View Builders
    // =========================================================================

    /// Top Device header bar with printer identity, live transport badge, and sub-tab strip.
    pub fn view_device_header(&self, machine: &MachineState) -> Element<'_, DeviceExtMsg> {
        let title = if !machine.name.is_empty() {
            machine.name.clone()
        } else if !machine.serial.is_empty() {
            format!("Printer {}", machine.serial)
        } else {
            "Device".into()
        };
        let mut tabs = row![].spacing(6);
        for tab in DeviceSubTab::ALL {
            let active = self.subtab == tab;
            tabs = tabs.push(
                button(text(tab.label()).size(12))
                    .padding([5, 12])
                    .style(move |_, s| theme::notebook_tab(active, theme::PREPARE, s))
                    .on_press(DeviceExtMsg::SelectSubTab(tab)),
            );
        }

        let stage_pill: Element<'_, DeviceExtMsg> = if !machine.gcode_state.is_empty() {
            let color = match machine.gcode_state.as_str() {
                "RUNNING" => theme::PREPARE,
                "PAUSE" | "PAUSED" => theme::PLATE_ORANGE,
                "FAILED" => Color::from_rgb8(0xE0, 0x6C, 0x69),
                _ => theme::TEXT_MUTED,
            };
            let stage = if machine.mc_print_stage.is_empty() {
                machine.gcode_state.clone()
            } else {
                format!("{} · {}", machine.gcode_state, machine.mc_print_stage)
            };
            status_pill(stage, color)
        } else {
            status_pill("IDLE".into(), theme::TEXT_MUTED)
        };

        let mut header_row = row![
            text(title).size(18),
            status_pill(
                self.transport_badge.label().into(),
                self.transport_badge.color()
            ),
            stage_pill,
            Space::new().width(Fill),
            quiet_btn("PushAll").on_press(DeviceExtMsg::RequestPushAll),
            quiet_btn("Modules").on_press(DeviceExtMsg::RequestVersion),
        ]
        .spacing(8)
        .align_y(Alignment::Center);

        if !self.last_feedback.is_empty() {
            header_row = header_row.push(
                text(self.last_feedback.as_str())
                    .size(11)
                    .color(theme::TEXT_MUTED),
            );
        }

        column![header_row, tabs].spacing(8).width(Fill).into()
    }

    /// Extended camera controls bar (active transport pill, transport selector, resolution, record, timelapse).
    pub fn view_camera_ext_controls(
        &self,
        machine: &MachineState,
        active_transport: Option<elysian_protocol::CameraTransport>,
        camera_live: bool,
    ) -> Element<'_, DeviceExtMsg> {
        let res_choices = if machine.ipcam.resolution_supported.is_empty() {
            vec!["1080p".to_string(), "720p".to_string()]
        } else {
            machine.ipcam.resolution_supported.clone()
        };
        let current_res = if machine.ipcam.resolution.is_empty() {
            Some("1080p".to_string())
        } else {
            Some(machine.ipcam.resolution.clone())
        };
        let (pill_label, pill_color) = if let Some(transport) = active_transport {
            let color = if !camera_live && !self.demo_mode {
                theme::TEXT_MUTED
            } else if transport.is_cloud() {
                theme::PREVIEW
            } else {
                theme::PREPARE
            };
            (transport.label().to_string(), color)
        } else if !self.camera_transport_label.is_empty() {
            let color = if camera_live || self.demo_mode || machine.ipcam.tutk_ready() {
                theme::PREVIEW
            } else {
                theme::TEXT_MUTED
            };
            (self.camera_transport_label.clone(), color)
        } else {
            ("Idle".to_string(), theme::TEXT_MUTED)
        };
        row![
            status_pill(pill_label, pill_color),
            pick_list(
                CameraTransportPref::ALL.to_vec(),
                Some(self.camera_pref),
                DeviceExtMsg::CameraTransport
            )
            .text_size(11)
            .style(theme::choice)
            .menu_style(theme::menu),
            pick_list(res_choices, current_res, DeviceExtMsg::SetCameraResolution)
                .text_size(11)
                .style(theme::choice)
                .menu_style(theme::menu),
            checkbox(machine.ipcam.is_recording())
                .label("Rec")
                .size(14)
                .text_size(11)
                .on_toggle(DeviceExtMsg::ToggleCameraRecord)
                .style(theme::tick),
            checkbox(machine.ipcam.is_timelapse_enabled())
                .label("Timelapse")
                .size(14)
                .text_size(11)
                .on_toggle(DeviceExtMsg::ToggleCameraTimelapse)
                .style(theme::tick),
        ]
        .spacing(8)
        .align_y(Alignment::Center)
        .wrap()
        .into()
    }

    /// H2C Dual-Nozzle (Right `info[0]` + Left `info[1]`), Bed, Packed Chamber, Fans & Airduct card.
    pub fn view_h2c_thermal_card(&self, machine: &MachineState) -> Element<'_, DeviceExtMsg> {
        let (r_act, r_tar, l_act, l_tar) = h2c_nozzle_temps(machine);
        let active_ext = machine.extruders.current_extruder;
        let is_dual = machine.extruders.is_dual() || machine.supports_nozzle_rack();

        let right_card = nozzle_control_box(
            "Right Nozzle (T1)",
            r_act,
            r_tar,
            active_ext == 0,
            &self.nozzle_right_input,
            DeviceExtMsg::NozzleRightInput,
            DeviceExtMsg::SetNozzleTemp { extruder: 0 },
            DeviceExtMsg::SelectExtruder(0),
        );
        let left_card = nozzle_control_box(
            "Left Nozzle (T0)",
            l_act,
            l_tar,
            active_ext == 1,
            &self.nozzle_left_input,
            DeviceExtMsg::NozzleLeftInput,
            DeviceExtMsg::SetNozzleTemp { extruder: 1 },
            DeviceExtMsg::SelectExtruder(1),
        );

        let nozzle_row: Element<'_, DeviceExtMsg> = if is_dual {
            row![right_card, left_card].spacing(8).width(Fill).into()
        } else {
            right_card
        };

        let bed_box = container(
            column![
                text(format!(
                    "Bed: {:.0} / {:.0}°C",
                    machine.bed_temp_c, machine.bed_target_c
                ))
                .size(12),
                row![
                    text_input("°C", &self.bed_temp_input)
                        .on_input(DeviceExtMsg::BedTempInput)
                        .width(64)
                        .style(theme::field),
                    quiet_btn("Set Bed").on_press(DeviceExtMsg::SetBedTemp),
                ]
                .spacing(6),
            ]
            .spacing(4),
        )
        .padding(8)
        .width(Fill)
        .style(|_| theme::chip());

        let chamber_box = container(
            column![
                text(format!(
                    "Chamber (H2C): {:.0} / {:.0}°C",
                    machine.chamber_temp_c, machine.chamber_target_c
                ))
                .size(12),
                row![
                    text_input("°C", &self.chamber_temp_input)
                        .on_input(DeviceExtMsg::ChamberTempInput)
                        .width(64)
                        .style(theme::field),
                    quiet_btn("Set Chamber").on_press(DeviceExtMsg::SetChamberTemp),
                ]
                .spacing(6),
            ]
            .spacing(4),
        )
        .padding(8)
        .width(Fill)
        .style(|_| theme::chip());

        // Fans: Part (1), Aux (2), Chamber (3)
        let fans = column![
            fan_slider_row(
                "Part Fan",
                self.part_fan_pct,
                DeviceExtMsg::PartFanPct,
                DeviceExtMsg::SendFan { index: 1 }
            ),
            fan_slider_row(
                "Aux Fan",
                self.aux_fan_pct,
                DeviceExtMsg::AuxFanPct,
                DeviceExtMsg::SendFan { index: 2 }
            ),
            fan_slider_row(
                "Chamber Fan",
                self.chamber_fan_pct,
                DeviceExtMsg::ChamberFanPct,
                DeviceExtMsg::SendFan { index: 3 }
            ),
        ]
        .spacing(6);

        // Airduct mode selector
        let mode_ids: Vec<i32> = if machine.airduct.modes.is_empty() {
            vec![0, 1, 2]
        } else {
            machine.airduct.modes.iter().map(|m| m.mode_id).collect()
        };
        let mut airduct_row = row![text("Airduct Mode:").size(12).color(theme::TEXT_MUTED)]
            .spacing(6)
            .align_y(Alignment::Center);
        for mid in mode_ids {
            let active = machine.airduct.mode_cur == mid;
            airduct_row = airduct_row.push(
                button(text(airduct_mode_label(mid)).size(11))
                    .padding([4, 10])
                    .style(move |_, s| theme::notebook_tab(active, theme::PREVIEW, s))
                    .on_press(DeviceExtMsg::SetAirductMode(mid)),
            );
        }

        card(
            "H2C Dual-Nozzle, Thermal & Airduct",
            column![
                row![
                    text(if is_dual {
                        format!(
                            "Active Extruder: {}",
                            if active_ext == 0 {
                                "Right (T1)"
                            } else {
                                "Left (T0)"
                            }
                        )
                    } else {
                        "Single Extruder".into()
                    })
                    .size(12)
                    .color(theme::TEXT_MUTED),
                    Space::new().width(Fill),
                    quiet_btn("Refresh Nozzle").on_press(DeviceExtMsg::RefreshNozzle),
                ]
                .align_y(Alignment::Center),
                nozzle_row,
                row![bed_box, chamber_box].spacing(8).width(Fill),
                fans,
                airduct_row.wrap(),
            ]
            .spacing(8),
        )
    }

    /// Axis Jog (`±1`/`±10 mm`), Home (`back_to_center`), and Extruder (`set_extrusion_length`) card.
    pub fn view_motion_card(&self, machine: &MachineState) -> Element<'_, DeviceExtMsg> {
        let step1 = self.jog_step_mm == 1;
        let step10 = self.jog_step_mm == 10;
        let xy_pad = column![
            row![
                Space::new().width(56),
                quiet_btn("+Y")
                    .width(56)
                    .on_press(DeviceExtMsg::JogAxis { axis: "Y", dir: 1 }),
                Space::new().width(56),
            ]
            .spacing(4),
            row![
                quiet_btn("-X")
                    .width(56)
                    .on_press(DeviceExtMsg::JogAxis { axis: "X", dir: -1 }),
                button(text("Home").size(11))
                    .width(56)
                    .padding([4, 6])
                    .style(|_, s| theme::slice_plate(s))
                    .on_press(DeviceExtMsg::HomeAxes),
                quiet_btn("+X")
                    .width(56)
                    .on_press(DeviceExtMsg::JogAxis { axis: "X", dir: 1 }),
            ]
            .spacing(4),
            row![
                Space::new().width(56),
                quiet_btn("-Y")
                    .width(56)
                    .on_press(DeviceExtMsg::JogAxis { axis: "Y", dir: -1 }),
                Space::new().width(56),
            ]
            .spacing(4),
        ]
        .spacing(4);

        let z_col = column![
            text("Z Axis").size(11).color(theme::TEXT_MUTED),
            quiet_btn("Z +")
                .width(64)
                .on_press(DeviceExtMsg::JogAxis { axis: "Z", dir: 1 }),
            quiet_btn("Z -")
                .width(64)
                .on_press(DeviceExtMsg::JogAxis { axis: "Z", dir: -1 }),
        ]
        .spacing(4);

        let ext_label = if machine.extruders.current_extruder == 1 {
            "Extruder L (T0)"
        } else {
            "Extruder R (T1)"
        };
        let ext_col = column![
            text(ext_label).size(11).color(theme::TEXT_MUTED),
            row![
                button(text("10mm").size(10))
                    .padding([2, 6])
                    .style(move |_, s| theme::notebook_tab(
                        self.extrude_step_mm == 10,
                        theme::PREPARE,
                        s
                    ))
                    .on_press(DeviceExtMsg::ExtrudeStepMm(10)),
                button(text("25mm").size(10))
                    .padding([2, 6])
                    .style(move |_, s| theme::notebook_tab(
                        self.extrude_step_mm == 25,
                        theme::PREPARE,
                        s
                    ))
                    .on_press(DeviceExtMsg::ExtrudeStepMm(25)),
            ]
            .spacing(4),
            row![
                quiet_btn("Retract").on_press(DeviceExtMsg::Extrude { retract: true }),
                quiet_btn("Extrude").on_press(DeviceExtMsg::Extrude { retract: false }),
            ]
            .spacing(4),
        ]
        .spacing(6);

        card(
            "Axis Jog, Home & Extruder",
            column![
                row![
                    text("Step:").size(12).color(theme::TEXT_MUTED),
                    button(text("1 mm").size(11))
                        .padding([3, 8])
                        .style(move |_, s| theme::notebook_tab(step1, theme::PREPARE, s))
                        .on_press(DeviceExtMsg::JogStepMm(1)),
                    button(text("10 mm").size(11))
                        .padding([3, 8])
                        .style(move |_, s| theme::notebook_tab(step10, theme::PREPARE, s))
                        .on_press(DeviceExtMsg::JogStepMm(10)),
                    Space::new().width(Fill),
                    text(if machine.supports_mqtt_axis_ctrl() {
                        "MQTT xyz_ctrl / back_to_center"
                    } else {
                        "G-code G91/G28"
                    })
                    .size(10)
                    .color(theme::TEXT_MUTED),
                ]
                .spacing(6)
                .align_y(Alignment::Center),
                row![xy_pad, z_col, ext_col]
                    .spacing(16)
                    .align_y(Alignment::Center)
                    .wrap(),
            ]
            .spacing(8),
        )
    }

    /// Per-Model `31B` HMS Alerts card with decoded descriptions & clickable action buttons.
    pub fn view_hms_31b_card(&self) -> Element<'_, DeviceExtMsg> {
        let heading = if self.hms_model_prefix.is_empty() {
            "HMS Alerts (Per-Model)".to_string()
        } else {
            format!("HMS Alerts ({} Catalog)", self.hms_model_prefix)
        };
        let mut body = column![].spacing(8);

        if let Some(pe) = &self.print_error_entry {
            body = body.push(hms_alert_box(
                pe.severity,
                &pe.error_code,
                &pe.message,
                &pe.wiki_url,
                &pe.actions,
            ));
        }

        if self.hms_entries.is_empty() && self.print_error_entry.is_none() {
            body = body.push(
                text("No active HMS alerts. All printer subsystems healthy.")
                    .size(12)
                    .color(theme::TEXT_MUTED),
            );
        } else {
            for entry in &self.hms_entries {
                body = body.push(hms_alert_box(
                    entry.severity,
                    &entry.dashed_code,
                    &entry.message,
                    &entry.wiki_url,
                    &entry.actions,
                ));
            }
        }

        card_owned(heading, body)
    }

    /// Extended AMS controls: H2C target extruder selector, external `vir_slot` spools, RFID refresh,
    /// Abort/Reset, and inline `ams_filament_setting` tray editor.
    pub fn view_ams_ext_card<'a>(
        &'a self,
        machine: &'a MachineState,
        ams: &'a AmsState,
    ) -> Element<'a, DeviceExtMsg> {
        let mut col = column![].spacing(8);

        if machine.extruders.is_dual() || machine.supports_nozzle_rack() {
            col = col.push(
                row![
                    text("Load Target:").size(12).color(theme::TEXT_MUTED),
                    button(text("Right Nozzle (T1)").size(11))
                        .padding([3, 8])
                        .style(move |_, s| theme::notebook_tab(
                            self.ams_target_extruder == 0,
                            theme::PREPARE,
                            s
                        ))
                        .on_press(DeviceExtMsg::AmsTargetExtruder(0)),
                    button(text("Left Nozzle (T0)").size(11))
                        .padding([3, 8])
                        .style(move |_, s| theme::notebook_tab(
                            self.ams_target_extruder == 1,
                            theme::PREPARE,
                            s
                        ))
                        .on_press(DeviceExtMsg::AmsTargetExtruder(1)),
                ]
                .spacing(6)
                .align_y(Alignment::Center)
                .wrap(),
            );
        }

        // External Spools (`vir_slot[]`)
        if !ams.vir_slots.is_empty() {
            let mut ext_row = row![].spacing(6);
            for vs in &ams.vir_slots {
                let label = format_ams_slot_name(vs.ams_id, vs.id);
                let swatch_col = crate::monitor::parse_tray_color(&vs.color);
                ext_row = ext_row.push(
                    container(
                        column![
                            row![
                                container(Space::new().width(14).height(14)).style(move |_| {
                                    container::Style {
                                        background: Some(Background::Color(swatch_col)),
                                        border: Border {
                                            color: theme::CARD_BORDER,
                                            width: 1.0,
                                            radius: 3.0.into(),
                                        },
                                        ..container::Style::default()
                                    }
                                }),
                                text(label).size(11),
                            ]
                            .spacing(6)
                            .align_y(Alignment::Center),
                            text(format!(
                                "{} · {}%",
                                if vs.filament_type.is_empty() {
                                    "Empty"
                                } else {
                                    &vs.filament_type
                                },
                                vs.remain.unwrap_or(0)
                            ))
                            .size(11)
                            .color(theme::TEXT_MUTED),
                            row![
                                quiet_btn(text("Load").size(10)).on_press(
                                    DeviceExtMsg::AmsLoadWithExtruder {
                                        ams_id: vs.ams_id,
                                        slot_id: vs.id
                                    }
                                ),
                                quiet_btn(text("Edit").size(10)).on_press(
                                    DeviceExtMsg::OpenTrayEditor {
                                        ams_id: vs.ams_id,
                                        slot_id: vs.id
                                    }
                                ),
                            ]
                            .spacing(4),
                        ]
                        .spacing(4),
                    )
                    .padding(6)
                    .style(|_| theme::chip()),
                );
            }
            col = col.push(
                column![
                    text("External Spools").size(12).color(theme::TEXT_MUTED),
                    ext_row.wrap(),
                ]
                .spacing(4),
            );
        }

        // AMS recovery controls: Resume / Abort / Reset (per-unit Unload lives on each AMS card)
        col = col.push(
            row![
                quiet_btn(text("Resume AMS").size(11)).on_press(DeviceExtMsg::AmsControl("resume")),
                quiet_btn(text("Abort").size(11)).on_press(DeviceExtMsg::AmsControl("abort")),
                quiet_btn(text("Reset AMS").size(11)).on_press(DeviceExtMsg::AmsReset),
            ]
            .spacing(6)
            .wrap(),
        );

        // Inline Tray Edit Dialog
        if let Some(d) = &self.tray_editor {
            let slot_name = format_ams_slot_name(d.ams_id, d.slot_id);
            col = col.push(
                container(
                    column![
                        text(format!("Edit AMS Tray {slot_name}")).size(13),
                        row![
                            text_input("Type (PLA/PETG)", &d.tray_type)
                                .on_input(DeviceExtMsg::TrayEditType)
                                .style(theme::field),
                            text_input("RRGGBBAA", &d.tray_color)
                                .on_input(DeviceExtMsg::TrayEditColor)
                                .style(theme::field),
                        ]
                        .spacing(6),
                        row![
                            text_input("tray_info_idx", &d.tray_info_idx)
                                .on_input(DeviceExtMsg::TrayEditInfoIdx)
                                .style(theme::field),
                            text_input("setting_id", &d.setting_id)
                                .on_input(DeviceExtMsg::TrayEditSettingId)
                                .style(theme::field),
                        ]
                        .spacing(6),
                        row![
                            text_input("Min °C", &d.nozzle_min)
                                .on_input(DeviceExtMsg::TrayEditMin)
                                .width(80)
                                .style(theme::field),
                            text_input("Max °C", &d.nozzle_max)
                                .on_input(DeviceExtMsg::TrayEditMax)
                                .width(80)
                                .style(theme::field),
                            Space::new().width(Fill),
                            quiet_btn("Cancel").on_press(DeviceExtMsg::CloseTrayEditor),
                            button(text("Save Tray").size(11))
                                .padding([4, 10])
                                .style(|_, s| theme::print_plate(s))
                                .on_press(DeviceExtMsg::SaveTrayEditor),
                        ]
                        .spacing(6)
                        .align_y(Alignment::Center),
                    ]
                    .spacing(6),
                )
                .padding(10)
                .width(Fill)
                .style(|_| {
                    let p = theme::tokens();
                    container::Style {
                        background: Some(Background::Color(p.header)),
                        border: Border {
                            color: p.prepare,
                            width: 1.0,
                            radius: 4.0.into(),
                        },
                        ..container::Style::default()
                    }
                }),
            );
        }

        card("AMS Extended Controls & External Spools", col)
    }

    /// Skip Objects Picker card for active print jobs (`mem:/16` `get_project_file` + clickable pick canvas).
    pub fn view_skip_objects_card(&self) -> Element<'_, DeviceExtMsg> {
        let mut body = column![].spacing(8);

        body = body.push(
            row![
                text(if self.skip_fetching {
                    "Fetching plate map via mem:/16…"
                } else if !self.skip_fetch_status.is_empty() {
                    self.skip_fetch_status.as_str()
                } else {
                    "Click Load Plate (mem:/16) to fetch live object map."
                })
                .size(11)
                .color(
                    if !self.skip_label_object_enabled
                        || self.skip_objects.len() > SKIP_OBJECTS_MAX_COUNT
                    {
                        theme::PLATE_ORANGE
                    } else {
                        theme::TEXT_MUTED
                    }
                )
                .width(Fill),
                quiet_btn(if self.skip_fetching {
                    "Loading…"
                } else {
                    "Load Plate (mem:/16)"
                })
                .on_press(DeviceExtMsg::FetchSkipObjects),
            ]
            .spacing(6)
            .align_y(Alignment::Center),
        );

        if let Some(canvas) = &self.skip_pick_canvas {
            let aspect =
                (canvas.height.max(1) as f32 / canvas.width.max(1) as f32).clamp(0.45, 1.0);
            let canvas_h = (220.0 * aspect).clamp(130.0, 220.0);
            let surface: Element<'_, DeviceExtMsg> = Element::new(PickSurface::new(
                image(canvas.display_handle.clone())
                    .width(Fill)
                    .height(Length::Fixed(canvas_h))
                    .content_fit(ContentFit::Fill)
                    .into(),
            ));
            body = body.push(
                container(
                    column![
                        surface,
                        row![
                            status_pill("Active".into(), theme::PREPARE),
                            status_pill("Selected".into(), theme::PLATE_ORANGE),
                            status_pill("Skipped".into(), Color::from_rgb8(0xE0, 0x6C, 0x69)),
                            Space::new().width(Fill),
                            text(format!("{} obj", self.skip_objects.len()))
                                .size(10)
                                .color(theme::TEXT_MUTED),
                        ]
                        .spacing(6)
                        .align_y(Alignment::Center),
                    ]
                    .spacing(6),
                )
                .padding(6)
                .width(Fill)
                .style(|_| {
                    let p = theme::tokens();
                    container::Style {
                        background: Some(Background::Color(p.header)),
                        border: Border {
                            color: p.card_border,
                            width: 1.0,
                            radius: 4.0.into(),
                        },
                        ..container::Style::default()
                    }
                }),
            );
        }

        let mut list = column![].spacing(4);
        if self.skip_objects.is_empty() {
            list = list.push(
                text("No job objects populated yet — load from mem:/16 or add an object ID below.")
                    .size(11)
                    .color(theme::TEXT_MUTED),
            );
        }
        for obj in &self.skip_objects {
            let checked = self.selected_skip_ids.contains(&obj.id);
            let label = if obj.skipped {
                format!("#{} {} [SKIPPED]", obj.id, obj.name)
            } else {
                format!("#{} {}", obj.id, obj.name)
            };
            list = list.push(
                checkbox(checked || obj.skipped)
                    .label(label)
                    .size(14)
                    .text_size(12)
                    .on_toggle(move |_| DeviceExtMsg::ToggleSkipObject(obj.id))
                    .style(theme::tick),
            );
        }
        body = body.push(list);

        body = body.push(
            row![
                text_input("Object ID", &self.skip_id_input)
                    .on_input(DeviceExtMsg::SkipObjectIdInput)
                    .width(96)
                    .style(theme::field),
                quiet_btn("Add ID").on_press(DeviceExtMsg::AddSkipObjectId),
                Space::new().width(Fill),
                quiet_btn(
                    text(format!("Skip Selected ({})", self.selected_skip_ids.len())).size(11)
                )
                .on_press(DeviceExtMsg::RequestSkipObjects),
            ]
            .spacing(6)
            .align_y(Alignment::Center),
        );

        if self.confirm_skip_open {
            let ids: Vec<String> = self.selected_skip_ids.iter().map(u32::to_string).collect();
            let will_abort = self.skip_would_abort_print();
            let prompt = if will_abort {
                "Skipping ALL remaining objects will STOP the entire print job. Confirm abort?"
                    .to_string()
            } else {
                format!(
                    "Skip object(s) [{}] permanently for this print?",
                    ids.join(", ")
                )
            };
            let btn_label = if will_abort {
                "Stop Print"
            } else {
                "Confirm Skip"
            };
            let accent = if will_abort {
                Color::from_rgb8(0xE0, 0x6C, 0x69)
            } else {
                theme::PLATE_ORANGE
            };
            body = body.push(
                container(
                    row![
                        text(prompt).size(11).width(Fill),
                        quiet_btn("Cancel").on_press(DeviceExtMsg::CancelSkipObjects),
                        button(text(btn_label).size(11).color(Color::WHITE))
                            .padding([4, 10])
                            .style(move |_, _| button::Style {
                                background: Some(Background::Color(accent)),
                                text_color: Color::WHITE,
                                border: Border {
                                    radius: 4.0.into(),
                                    ..Border::default()
                                },
                                ..button::Style::default()
                            })
                            .on_press(DeviceExtMsg::ConfirmSkipObjects),
                    ]
                    .spacing(6)
                    .align_y(Alignment::Center),
                )
                .padding(8)
                .style(|_| theme::chip()),
            );
        }

        card("Skip Objects (mem:/16)", body)
    }

    /// H2C Extension Toolhead (`device.ext_tool` — Laser/Cutter/Fan) & Filament Track Switch (`device.fila_switch`) card.
    pub fn view_h2c_hardware_modules_card(
        &self,
        machine: &MachineState,
    ) -> Option<Element<'_, DeviceExtMsg>> {
        let has_ext_tool = !machine.ext_tool.tool_type.is_empty()
            || machine.ext_tool.mount != 0
            || machine.ext_tool.laser_power.is_some();
        let has_fila_switch = machine.fila_switch.installed || machine.supports_fila_switch();
        if !has_ext_tool && !has_fila_switch {
            return None;
        }

        let mut body = column![].spacing(8);

        if has_ext_tool {
            let (tool_name, tool_color) = match machine.ext_tool.tool_type.as_str() {
                "LB00" => ("Laser Module (LB00)", Color::from_rgb8(0xE0, 0x6C, 0x69)),
                "CP00" => ("Cutter Module (CP00)", theme::PREVIEW),
                "F000" => ("External Fan (F000)", theme::PREPARE),
                "" => ("3D Print Toolhead", theme::TEXT_MUTED),
                other => (other, theme::PLATE_ORANGE),
            };
            let mount_label = if machine.ext_tool.mount > 0 {
                "Mounted"
            } else {
                "Detached"
            };
            let calib_label = if machine.ext_tool.calib > 0 {
                if machine.ext_tool.low_prec {
                    "Calibrated (Low Prec)"
                } else {
                    "Calibrated"
                }
            } else {
                "Uncalibrated"
            };
            let mut detail_parts = vec![
                format!("Status: {mount_label}"),
                format!("Calib: {calib_label}"),
            ];
            if machine.ext_tool.th_temp > 0 {
                detail_parts.push(format!("Head: {}°C", machine.ext_tool.th_temp));
            }
            if let Some(pwr) = machine.ext_tool.laser_power {
                detail_parts.push(format!("Laser Power: {pwr}%"));
            }
            body = body.push(
                container(
                    column![
                        row![
                            text("Extension Toolhead").size(12),
                            Space::new().width(Fill),
                            status_pill(tool_name.into(), tool_color),
                        ]
                        .align_y(Alignment::Center),
                        text(detail_parts.join(" · "))
                            .size(11)
                            .color(theme::TEXT_MUTED),
                    ]
                    .spacing(4),
                )
                .padding(8)
                .width(Fill)
                .style(|_| theme::chip()),
            );
        }

        if has_fila_switch {
            let fs = &machine.fila_switch;
            let fmt_in = |opt: Option<(u8, u8)>| -> String {
                opt.map(|(a, s)| format_ams_slot_name(a, s))
                    .unwrap_or_else(|| "Empty".into())
            };
            let fmt_out = |opt: Option<u8>| -> &'static str {
                match opt {
                    Some(0) => "Right Nozzle (R)",
                    Some(1) => "Left Nozzle (L)",
                    _ => "Unrouted",
                }
            };
            let sensor = if (fs.info_bits & 1) != 0 {
                "Filament detected"
            } else {
                "No filament at input"
            };
            let calib = if fs.stat > 0 {
                format!("Calibrated (stat={})", fs.stat)
            } else {
                "Standby".into()
            };

            let mut cap_pills = row![].spacing(6);
            if machine.supports_track_switch_match_check() {
                cap_pills = cap_pills.push(status_pill("Match Check".into(), theme::PREPARE));
            }
            let preload_v = machine.ams_preload_version();
            if preload_v > 0 {
                cap_pills = cap_pills.push(status_pill(
                    format!("AMS Preload v{preload_v}"),
                    theme::PREVIEW,
                ));
            }
            if machine.supports_filament_manual_multi_color() {
                cap_pills = cap_pills.push(status_pill(
                    "Manual Multi-Color".into(),
                    theme::PLATE_ORANGE,
                ));
            }

            let mut fs_col = column![
                row![
                    text("Filament Track Switch").size(12),
                    Space::new().width(Fill),
                    status_pill(calib, theme::PREPARE),
                ]
                .align_y(Alignment::Center),
                row![
                    text(format!(
                        "Track A: {} → {}",
                        fmt_in(fs.in_a),
                        fmt_out(fs.out_a_extruder)
                    ))
                    .size(11),
                    Space::new().width(Fill),
                    text(format!(
                        "Track B: {} → {}",
                        fmt_in(fs.in_b),
                        fmt_out(fs.out_b_extruder)
                    ))
                    .size(11),
                ]
                .spacing(8)
                .wrap(),
                text(format!("Input sensor: {sensor}"))
                    .size(10)
                    .color(theme::TEXT_MUTED),
            ]
            .spacing(4);
            if machine.supports_track_switch_match_check()
                || preload_v > 0
                || machine.supports_filament_manual_multi_color()
            {
                fs_col = fs_col.push(cap_pills.wrap());
            }

            body = body.push(
                container(fs_col)
                    .padding(8)
                    .width(Fill)
                    .style(|_| theme::chip()),
            );
        }

        Some(card("H2C Toolhead & Track Switch", body))
    }

    /// Sub-tab 3: Print Options, AI (`xcam`), Chamber Lights, AMS User Settings & Bind/Unbind.
    pub fn view_options_subtab(&self, machine: &MachineState) -> Element<'_, DeviceExtMsg> {
        let ai_card = card(
            "AI & Vision Monitoring",
            column![
                checkbox(machine.xcam.spaghetti_detector)
                    .label("Spaghetti detection")
                    .on_toggle(DeviceExtMsg::ToggleXcamSpaghetti)
                    .style(theme::tick),
                checkbox(machine.xcam.print_halt)
                    .label("Pause print on AI fault")
                    .on_toggle(DeviceExtMsg::ToggleXcamPrintHalt)
                    .style(theme::tick),
                row![
                    text("Sensitivity:").size(12).color(theme::TEXT_MUTED),
                    pick_list(
                        vec!["low".to_string(), "medium".to_string(), "high".to_string()],
                        Some(self.xcam_sensitivity.clone()),
                        DeviceExtMsg::XcamSensitivity,
                    )
                    .style(theme::choice)
                    .menu_style(theme::menu),
                ]
                .spacing(8)
                .align_y(Alignment::Center),
                checkbox(machine.xcam.first_layer_inspector)
                    .label("First-layer inspection")
                    .on_toggle(DeviceExtMsg::ToggleXcamFirstLayer)
                    .style(theme::tick),
                checkbox(machine.xcam.buildplate_marker_detector)
                    .label("Buildplate marker detection")
                    .on_toggle(DeviceExtMsg::ToggleXcamBuildplateMarker)
                    .style(theme::tick),
            ]
            .spacing(8),
        );

        let print_opts_card = card(
            "Print Options & Chamber Lighting",
            column![
                checkbox(self.opt_nozzle_clump)
                    .label("Nozzle clumping / blob detection")
                    .on_toggle(DeviceExtMsg::ToggleOptNozzleClump)
                    .style(theme::tick),
                checkbox(self.opt_air_print)
                    .label("Air printing detection")
                    .on_toggle(DeviceExtMsg::ToggleOptAirPrint)
                    .style(theme::tick),
                checkbox(self.opt_auto_recovery)
                    .label("Step-loss & auto-recovery")
                    .on_toggle(DeviceExtMsg::ToggleOptAutoRecovery)
                    .style(theme::tick),
                checkbox(self.opt_filament_tangle)
                    .label("Filament tangle detection")
                    .on_toggle(DeviceExtMsg::ToggleOptFilamentTangle)
                    .style(theme::tick),
                checkbox(self.opt_auto_switch_filament)
                    .label("AMS auto-refill / switch filament")
                    .on_toggle(DeviceExtMsg::ToggleOptAutoSwitchFilament)
                    .style(theme::tick),
                checkbox(self.opt_sound)
                    .label("Printer prompt sound")
                    .on_toggle(DeviceExtMsg::ToggleOptSound)
                    .style(theme::tick),
                row![
                    checkbox(self.light1_on)
                        .label("Chamber Light 1")
                        .on_toggle(DeviceExtMsg::ToggleLight1)
                        .style(theme::tick),
                    checkbox(self.light2_on)
                        .label("Chamber Light 2")
                        .on_toggle(DeviceExtMsg::ToggleLight2)
                        .style(theme::tick),
                ]
                .spacing(16),
            ]
            .spacing(8),
        );

        let ams_settings_card = card(
            "AMS User Settings",
            column![
                checkbox(self.ams_startup_read)
                    .label("Read RFID on startup")
                    .on_toggle(DeviceExtMsg::AmsOptStartupRead)
                    .style(theme::tick),
                checkbox(self.ams_tray_read)
                    .label("Read RFID on spool insertion")
                    .on_toggle(DeviceExtMsg::AmsOptTrayRead)
                    .style(theme::tick),
                checkbox(self.ams_calibrate_remain)
                    .label("Update remaining capacity")
                    .on_toggle(DeviceExtMsg::AmsOptCalibrateRemain)
                    .style(theme::tick),
                quiet_btn("Apply AMS Settings").on_press(DeviceExtMsg::ApplyAmsUserSettings),
            ]
            .spacing(8),
        );

        let mut bind_col = column![row![
            text_input("Printer PIN code", &self.bind_pin_input)
                .on_input(DeviceExtMsg::BindPinInput)
                .width(180)
                .style(theme::field),
            quiet_btn("PIN Bind").on_press(DeviceExtMsg::SubmitPinBind),
            quiet_btn("Detect LAN (:3000)").on_press(DeviceExtMsg::DetectLanBind),
            quiet_btn("Check Bind Status").on_press(DeviceExtMsg::QueryBindStatus),
            quiet_btn(
                text("Unbind Printer")
                    .size(12)
                    .color(Color::from_rgb8(0xE0, 0x6C, 0x69))
            )
            .on_press(DeviceExtMsg::RequestUnbind),
        ]
        .spacing(6)
        .wrap(),]
        .spacing(8);

        if self.confirm_unbind {
            bind_col = bind_col.push(
                row![
                    text("Confirm unbinding this printer from your cloud account?").size(12),
                    Space::new().width(Fill),
                    quiet_btn("Cancel").on_press(DeviceExtMsg::CancelUnbind),
                    quiet_btn(text("Confirm Unbind").color(Color::from_rgb8(0xE0, 0x6C, 0x69)))
                        .on_press(DeviceExtMsg::ConfirmUnbind),
                ]
                .spacing(6)
                .align_y(Alignment::Center),
            );
        }
        if !self.bind_status.is_empty() {
            bind_col = bind_col.push(
                text(self.bind_status.as_str())
                    .size(11)
                    .color(theme::TEXT_MUTED),
            );
        }
        let bind_card = card("Device Binding", bind_col);

        row![
            column![ai_card, ams_settings_card].spacing(10).width(Fill),
            column![print_opts_card, bind_card].spacing(10).width(Fill),
        ]
        .spacing(12)
        .width(Fill)
        .into()
    }

    /// Sub-tab 4: Firmware OTA, Account/Logout/Rename, Cloud Print History & Cloud Presets Sync.
    pub fn view_firmware_history_subtab<'a>(
        &'a self,
        machine: &'a MachineState,
    ) -> Element<'a, DeviceExtMsg> {
        // --- Firmware OTA Card ---
        let mut ota_col = column![row![
            text(format!(
                "Current OTA: {}",
                if machine.ota_version.is_empty() {
                    "—"
                } else {
                    &machine.ota_version
                }
            ))
            .size(13),
            Space::new().width(Fill),
            quiet_btn("Refresh Modules").on_press(DeviceExtMsg::RequestVersion),
            quiet_btn("Check for Updates").on_press(DeviceExtMsg::CheckCloudFirmware),
        ]
        .spacing(6)
        .align_y(Alignment::Center)
        .wrap(),]
        .spacing(8);

        if machine.upgrade_state.is_in_progress() {
            ota_col = ota_col.push(
                column![
                    text(format!(
                        "Upgrading {} ({}) — {}%",
                        machine.upgrade_state.module,
                        machine.upgrade_state.status,
                        machine.upgrade_state.progress
                    ))
                    .size(12)
                    .color(theme::PREPARE),
                    progress_bar(0.0..=100.0, f32::from(machine.upgrade_state.progress)).girth(8),
                ]
                .spacing(4),
            );
        }

        if !self.ota_status.is_empty() {
            ota_col = ota_col.push(
                text(self.ota_status.as_str())
                    .size(11)
                    .color(theme::TEXT_MUTED),
            );
        }

        // Available updates: ONLY show when strictly newer than installed version (semver compare!)
        let newer_mqtt: Vec<&UpgradeVersionItem> = machine
            .upgrade_state
            .new_ver_list
            .iter()
            .filter(|v| {
                !v.new_ver.is_empty()
                    && compare_fw_version(&v.new_ver, &v.cur_ver) == Ordering::Greater
            })
            .collect();
        let mqtt_ota_newer = !machine.upgrade_state.ota_new_version_number.is_empty()
            && !machine.ota_version.is_empty()
            && compare_fw_version(
                &machine.upgrade_state.ota_new_version_number,
                &machine.ota_version,
            ) == Ordering::Greater;
        let newer_cloud = filter_newer_firmware_updates(&self.cloud_fw_updates, machine);
        let has_real_update = !newer_mqtt.is_empty() || mqtt_ota_newer || !newer_cloud.is_empty();

        if has_real_update {
            let mut upd_box =
                column![text("Available Updates").size(12).color(theme::PREPARE)].spacing(4);
            for item in &newer_mqtt {
                upd_box = upd_box.push(
                    text(format!(
                        "• {} : {} → {}",
                        item.name, item.cur_ver, item.new_ver
                    ))
                    .size(11),
                );
            }
            for item in &newer_cloud {
                upd_box = upd_box.push(
                    text(format!(
                        "• {} v{} ({}) — {}",
                        item.module, item.version, item.status, item.description
                    ))
                    .size(11)
                    .color(theme::TEXT_MUTED),
                );
            }
            upd_box = upd_box.push(
                row![
                    button(text("Install Firmware Update").size(11))
                        .padding([4, 10])
                        .style(|_, s| theme::slice_plate(s))
                        .on_press(DeviceExtMsg::RequestOta(OtaConfirmAction::ConfirmUpgrade)),
                    quiet_btn("WTM Upgrade (ota)").on_press(DeviceExtMsg::RequestOta(
                        OtaConfirmAction::WtmUpgrade("ota".into())
                    )),
                ]
                .spacing(6)
                .wrap(),
            );
            ota_col = ota_col.push(
                container(upd_box)
                    .padding(8)
                    .width(Fill)
                    .style(|_| theme::chip()),
            );
        } else if !machine.ota_version.is_empty() || !self.cloud_fw_updates.is_empty() {
            let ver_label = if !machine.ota_version.is_empty() {
                format!("Up to date ({})", machine.ota_version)
            } else {
                "Up to date".into()
            };
            ota_col = ota_col
                .push(row![status_pill(ver_label, theme::PREPARE)].align_y(Alignment::Center));
        }

        if let Some(pending) = &self.pending_ota {
            let desc = match pending {
                OtaConfirmAction::ConfirmUpgrade => {
                    "Send signed upgrade_confirm to install firmware?".to_string()
                }
                OtaConfirmAction::WtmUpgrade(m) => {
                    format!("Send signed wtm_upgrade for module '{m}'?")
                }
            };
            ota_col = ota_col.push(
                container(
                    row![
                        text(desc).size(12).color(theme::PLATE_ORANGE),
                        Space::new().width(Fill),
                        quiet_btn("Cancel").on_press(DeviceExtMsg::CancelOta),
                        button(text("Confirm Upgrade").size(11))
                            .padding([4, 10])
                            .style(|_, s| theme::print_plate(s))
                            .on_press(DeviceExtMsg::ConfirmOta),
                    ]
                    .spacing(6)
                    .align_y(Alignment::Center),
                )
                .padding(8)
                .width(Fill)
                .style(|_| theme::chip()),
            );
        }

        // Module inventory table
        let mut mod_col = column![text("Module Firmware Inventory")
            .size(12)
            .color(theme::TEXT_MUTED)]
        .spacing(4);
        if machine.module_versions.is_empty() {
            mod_col = mod_col.push(
                text("No module inventory received yet — click Refresh Modules.")
                    .size(11)
                    .color(theme::TEXT_MUTED),
            );
        } else {
            for m in &machine.module_versions {
                mod_col = mod_col.push(
                    container(
                        row![
                            text(&m.name).size(11).width(70),
                            text(if m.product_name.is_empty() {
                                "—"
                            } else {
                                &m.product_name
                            })
                            .size(11)
                            .width(Fill),
                            text(&m.sw_ver).size(11).color(theme::PREPARE).width(95),
                            text(&m.hw_ver).size(10).color(theme::TEXT_MUTED).width(64),
                        ]
                        .spacing(6)
                        .align_y(Alignment::Center),
                    )
                    .padding([4, 8])
                    .width(Fill)
                    .style(|_| theme::chip()),
                );
            }
        }
        ota_col = ota_col.push(mod_col);
        let ota_card = card("Firmware & OTA Inventory", ota_col);

        // --- Account & Printer Rename Card ---
        let profile_line = if let Some(p) = &self.profile {
            format!("{} ({} · UID {})", p.name, p.account, p.user_id)
        } else {
            "Not fetched yet (click Refresh Profile)".into()
        };
        let mut acct_col = column![
            text(profile_line).size(12),
            row![
                quiet_btn("Refresh Profile").on_press(DeviceExtMsg::RefreshProfile),
                quiet_btn(text("Sign Out").color(Color::from_rgb8(0xE0, 0x6C, 0x69)))
                    .on_press(DeviceExtMsg::RequestLogout),
            ]
            .spacing(6),
            row![
                text_input("New printer name", &self.rename_input)
                    .on_input(DeviceExtMsg::RenameInput)
                    .width(Fill)
                    .style(theme::field),
                quiet_btn("Rename Printer").on_press(DeviceExtMsg::RenameDevice),
            ]
            .spacing(6),
        ]
        .spacing(8);
        if self.confirm_logout {
            acct_col = acct_col.push(
                row![
                    text("Log out and clear local cloud token?").size(11),
                    Space::new().width(Fill),
                    quiet_btn("Cancel").on_press(DeviceExtMsg::CancelLogout),
                    quiet_btn(text("Confirm Logout").color(Color::from_rgb8(0xE0, 0x6C, 0x69)))
                        .on_press(DeviceExtMsg::ConfirmLogout),
                ]
                .spacing(6)
                .align_y(Alignment::Center),
            );
        }
        let account_card = card("Account & Printer Management", acct_col);

        // --- Print History Card (/my/tasks) ---
        let mut hist_col = column![row![
            text(format!("Total cloud tasks: {}", self.history_total))
                .size(12)
                .color(theme::TEXT_MUTED),
            Space::new().width(Fill),
            quiet_btn("Refresh History").on_press(DeviceExtMsg::RefreshHistory),
        ]
        .align_y(Alignment::Center),]
        .spacing(6);
        if self.history.is_empty() {
            hist_col = hist_col.push(
                text("No print history loaded yet — click Refresh History.")
                    .size(11)
                    .color(theme::TEXT_MUTED),
            );
        } else {
            for item in &self.history {
                hist_col = hist_col.push(
                    container(
                        row![
                            column![
                                text(&item.title).size(12),
                                text(format!(
                                    "{} · {} · {}",
                                    item.device_name, item.start_time, item.mode
                                ))
                                .size(10)
                                .color(theme::TEXT_MUTED),
                            ]
                            .spacing(2)
                            .width(Fill),
                            status_pill(item.status_label().into(), item.status_color()),
                        ]
                        .spacing(8)
                        .align_y(Alignment::Center),
                    )
                    .padding([6, 8])
                    .width(Fill)
                    .style(|_| theme::chip()),
                );
            }
        }
        let history_card = card("Cloud Print History", hist_col);

        // --- Cloud User Presets Sync Card (/slicer/setting) ---
        let mut preset_col = column![row![
            text(self.presets_status.as_str())
                .size(11)
                .color(theme::TEXT_MUTED),
            Space::new().width(Fill),
            quiet_btn("Sync Cloud Presets").on_press(DeviceExtMsg::RefreshPresets),
        ]
        .align_y(Alignment::Center),]
        .spacing(6);
        for p in &self.presets {
            preset_col = preset_col.push(
                container(
                    row![
                        status_pill(p.preset_type.clone(), theme::PREVIEW),
                        column![
                            text(&p.name).size(12),
                            text(format!(
                                "{} · v{} · {}",
                                p.setting_id, p.version, p.update_time
                            ))
                            .size(10)
                            .color(theme::TEXT_MUTED),
                        ]
                        .spacing(1)
                        .width(Fill),
                    ]
                    .spacing(8)
                    .align_y(Alignment::Center),
                )
                .padding([5, 8])
                .width(Fill)
                .style(|_| theme::chip()),
            );
        }
        let presets_card = card("Cloud Presets Sync", preset_col);

        row![
            column![ota_card, account_card].spacing(10).width(Fill),
            column![history_card, presets_card].spacing(10).width(Fill),
        ]
        .spacing(12)
        .width(Fill)
        .into()
    }

    /// Procedural crisp H2C live chamber camera frame for headless demo screenshots.
    pub fn demo_camera_frame() -> (image::Handle, u32, u32, String) {
        synthetic_h2c_camera_frame()
    }

    /// Filament Manager v2 Cloud Sync card rendered alongside local Spoolman inventory in `inventory.rs`.
    pub fn view_filament_v2_cloud_card<'a>(
        &'a self,
        ams: &'a AmsState,
    ) -> Element<'a, DeviceExtMsg> {
        let mut col = column![
            text(self.filament_v2_status.as_str())
                .size(12)
                .color(theme::TEXT_MUTED),
            row![
                button(text("Sync Cloud Filaments").size(11))
                    .padding([4, 10])
                    .style(|_, s| theme::slice_plate(s))
                    .on_press(DeviceExtMsg::FilamentV2Sync),
                quiet_btn("Fetch Config").on_press(DeviceExtMsg::FilamentV2FetchConfig),
                quiet_btn("Soft-Match Pending").on_press(DeviceExtMsg::FilamentV2CheckSoftMatch),
                quiet_btn("Sync Slot Mappings").on_press(DeviceExtMsg::FilamentV2SyncSlotMappings),
            ]
            .spacing(6)
            .wrap(),
        ]
        .spacing(8);

        if !self.filament_config_summary.is_empty() {
            col = col.push(
                text(self.filament_config_summary.as_str())
                    .size(11)
                    .color(theme::PREVIEW),
            );
        }
        if !self.slot_mapping_summary.is_empty() {
            col = col.push(
                text(self.slot_mapping_summary.as_str())
                    .size(11)
                    .color(theme::PREPARE),
            );
        }

        // Cloud v2 spools list with tray_uuid RFID badge
        col = col.push(text(format!("Cloud Spools ({})", self.cloud_spools.len())).size(13));
        if self.cloud_spools.is_empty() {
            col = col.push(
                text("No cloud v2 spools synced yet.")
                    .size(11)
                    .color(theme::TEXT_MUTED),
            );
        } else {
            for (idx, s) in self.cloud_spools.iter().enumerate() {
                let sw = crate::monitor::parse_tray_color(&s.color_code);
                let rfid = s.cloud_rfid();
                let has_valid_rfid = is_valid_tag_uid(rfid);
                let rfid_badge = if !has_valid_rfid {
                    "manual".to_string()
                } else {
                    let short = &rfid[..rfid.len().min(10)];
                    format!("RFID:{short}…")
                };
                let slot_match = find_tray_for_cloud_spool(s, ams);
                let slot_label = slot_match
                    .map(|t| format_ams_slot_name(t.ams_id, t.id))
                    .unwrap_or_else(|| {
                        if s.in_printer && s.ams_id >= 0 && s.slot_id >= 0 {
                            format_ams_slot_name(s.ams_id as u8, s.slot_id as u8)
                        } else {
                            "Shelf".into()
                        }
                    });
                let in_ams =
                    slot_match.is_some() || (s.in_printer && s.ams_id >= 0 && s.slot_id >= 0);
                col = col.push(
                    container(
                        row![
                            container(Space::new().width(18).height(26)).style(move |_| {
                                container::Style {
                                    background: Some(Background::Color(sw)),
                                    border: Border {
                                        color: theme::CARD_BORDER,
                                        width: 1.0,
                                        radius: 3.0.into(),
                                    },
                                    ..container::Style::default()
                                }
                            }),
                            column![
                                text(format!(
                                    "{} {}",
                                    s.brand,
                                    if s.series.is_empty() {
                                        &s.material_type
                                    } else {
                                        &s.series
                                    }
                                ))
                                .size(12),
                                text(format!(
                                    "{} · {:.0}g / {:.0}g ({}%) · {rfid_badge}",
                                    s.material_type,
                                    s.net_weight,
                                    s.initial_weight,
                                    s.remain_percent
                                ))
                                .size(10)
                                .color(theme::TEXT_MUTED),
                            ]
                            .spacing(2)
                            .width(Fill),
                            status_pill(
                                slot_label,
                                if in_ams {
                                    theme::PREPARE
                                } else {
                                    theme::TEXT_MUTED
                                }
                            ),
                            quiet_btn(text("Bind to Slot").size(10))
                                .on_press(DeviceExtMsg::FilamentV2BindCloudSpool(idx)),
                        ]
                        .spacing(8)
                        .align_y(Alignment::Center),
                    )
                    .padding(8)
                    .width(Fill)
                    .style(|_| theme::chip()),
                );
            }
        }

        // Soft-match pending queue (valid Bambu Cloud v2 enum: accept | link_other | create_new)
        if !self.soft_matches.is_empty() {
            col = col.push(text("Pending Soft-Matches").size(13));
            for m in &self.soft_matches {
                let sid = m.spool.spool_id.parse::<i64>().unwrap_or(m.target_spool_id);
                let tid = m.target_spool_id;
                let alt_target = self
                    .cloud_spools
                    .iter()
                    .filter_map(|s| s.spool_id.parse::<i64>().ok())
                    .find(|&id| id != 0 && id != sid && id != tid)
                    .unwrap_or(tid);
                col = col.push(
                    container(
                        row![
                            text(m.label.as_str()).size(11).width(Fill),
                            button(text("Accept").size(10))
                                .padding([3, 8])
                                .style(|_, s| theme::slice_plate(s))
                                .on_press(DeviceExtMsg::FilamentV2SoftMatchAction {
                                    action: "accept",
                                    spool_id: sid,
                                    target_spool_id: tid,
                                }),
                            quiet_btn(text("Link Other").size(10)).on_press(
                                DeviceExtMsg::FilamentV2SoftMatchAction {
                                    action: "link_other",
                                    spool_id: sid,
                                    target_spool_id: alt_target,
                                }
                            ),
                            quiet_btn(text("Create New").size(10)).on_press(
                                DeviceExtMsg::FilamentV2SoftMatchAction {
                                    action: "create_new",
                                    spool_id: sid,
                                    target_spool_id: 0,
                                }
                            ),
                        ]
                        .spacing(6)
                        .align_y(Alignment::Center),
                    )
                    .padding(6)
                    .width(Fill)
                    .style(|_| theme::chip()),
                );
            }
        }

        card("Bambu Cloud Filaments", col)
    }
}

// =============================================================================
// Persistent MqttSession Stream
// =============================================================================

fn session_stream(key: &SessionSubKey) -> impl iced::futures::Stream<Item = DeviceExtMsg> {
    let key = key.clone();
    iced::stream::channel(16, async move |mut output| {
        use iced::futures::SinkExt;

        let dir = default_config_dir();
        let creds = load_from_dir(&dir).unwrap_or_default();
        let cloud = if key.has_bearer {
            load_cloud_session(&dir).ok().map(|mut c| {
                if !key.serial.is_empty() {
                    c.serial = key.serial.clone();
                }
                c
            })
        } else {
            None
        };
        let serial = if !key.serial.is_empty() {
            key.serial.clone()
        } else {
            cloud.as_ref().map(|c| c.serial.clone()).unwrap_or_default()
        };

        let mut cfg = SessionConfig::new(serial);
        if lan_ready(&key.host, &key.access_code) {
            cfg.lan_host = Some(key.host.clone());
            cfg.lan_access_code = Some(key.access_code.clone());
        }
        cfg.cloud = cloud.filter(|c| c.is_ready());
        cfg.credentials = creds;
        cfg.config_dir = dir;

        let session = MqttSession::spawn(cfg);
        let _ = output
            .send(DeviceExtMsg::SessionReady(SessionHandle(session.clone())))
            .await;

        let _ = session.request_pushall().await;
        let _ = session.request_version().await;

        let mut snap_rx = session.subscribe_snapshots();
        let mut ev_rx = session.subscribe_events();

        loop {
            tokio::select! {
                changed = snap_rx.changed() => {
                    if changed.is_err() {
                        break;
                    }
                    let snap = snap_rx.borrow().clone();
                    if output.send(DeviceExtMsg::SessionSnapshot(Box::new(snap))).await.is_err() {
                        break;
                    }
                }
                ev = ev_rx.recv() => {
                    if let Ok(elysian_protocol::SessionEvent::Error(err)) = ev {
                        let _ = output.send(DeviceExtMsg::SessionError(err)).await;
                    }
                }
            }
        }
        session.shutdown().await;
    })
}

// =============================================================================
// Pure Formatting & Protocol Helpers (unit-tested)
// =============================================================================

pub fn compute_transport_badge(
    lan_connected: bool,
    cloud_connected: bool,
    transport: TransportMode,
    had_lan: bool,
    demo_mode: bool,
) -> TransportBadge {
    if demo_mode {
        return TransportBadge::Demo;
    }
    if lan_connected && transport == TransportMode::LanPreferred {
        TransportBadge::LanPinned
    } else if cloud_connected && had_lan && !lan_connected {
        TransportBadge::Failback
    } else if cloud_connected {
        TransportBadge::CloudMqtt
    } else if lan_connected {
        TransportBadge::LanPinned
    } else {
        TransportBadge::Disconnected
    }
}

/// Extract `(right_actual, right_target, left_actual, left_target)` for H2C dual-nozzle UI.
pub fn h2c_nozzle_temps(machine: &MachineState) -> (f32, f32, f32, f32) {
    let (r_act, r_tar) = machine
        .extruders
        .right()
        .map(|e| (e.temp_c, e.target_temp_c))
        .unwrap_or((machine.nozzle_temp_c, machine.nozzle_target_c));
    let (l_act, l_tar) = machine
        .extruders
        .left()
        .map(|e| (e.temp_c, e.target_temp_c))
        .unwrap_or((0.0, 0.0));
    (r_act, r_tar, l_act, l_tar)
}

pub fn format_h2c_status_line(machine: &MachineState, ams: &AmsState) -> String {
    let state = if machine.gcode_state.is_empty() {
        "IDLE"
    } else {
        machine.gcode_state.as_str()
    };
    let nozzle_part = if machine.extruders.is_dual() {
        let (ra, rt, la, lt) = h2c_nozzle_temps(machine);
        format!("R {ra:.0}/{rt:.0}°C · L {la:.0}/{lt:.0}°C")
    } else {
        format!(
            "nozzle {:.0}/{:.0}°C",
            machine.nozzle_temp_c, machine.nozzle_target_c
        )
    };
    let chamber_part = if machine.chamber_target_c > 0.0 {
        format!(
            "ch {:.0}/{:.0}°C",
            machine.chamber_temp_c, machine.chamber_target_c
        )
    } else {
        format!("ch {:.0}°C", machine.chamber_temp_c)
    };
    let rh = ams
        .units
        .first()
        .and_then(|u| u.humidity_percent)
        .map(|p| format!(" · AMS {p}%RH"))
        .or_else(|| ams.humidity.map(|h| format!(" · RH{h}")))
        .unwrap_or_default();
    format!(
        "{state} · {}% · L{}/{} · {}m · {nozzle_part} · bed {:.0}/{:.0}°C · {chamber_part}{rh}",
        machine.mc_percent,
        machine.layer_num,
        machine.total_layer_num,
        machine.mc_remaining_time_min,
        machine.bed_temp_c,
        machine.bed_target_c
    )
}

pub fn airduct_mode_label(mode_id: i32) -> &'static str {
    match mode_id {
        0 => "Cooling",
        1 => "Heating",
        2 => "Circulation",
        3 => "Laser Exhaust",
        _ => "Custom",
    }
}

pub fn fan_pct_to_u8(pct: u8) -> u8 {
    let clamped = u16::from(pct.min(100));
    ((clamped * 255 + 50) / 100) as u8
}

/// Convert firmware fan telemetry (`0..=15` on H2C / X1 / P1 `push_status`, or `0..=255` PWM) to `0..=100%`.
pub fn fan_u8_to_pct(raw: u8) -> u8 {
    if raw == 0 {
        0
    } else if raw <= 15 {
        ((u16::from(raw) * 100 + 7) / 15).min(100) as u8
    } else {
        ((u16::from(raw) * 100 + 127) / 255).min(100) as u8
    }
}

/// Material-appropriate AMS load temperature (°C), preferring tray metadata over material defaults.
pub fn material_load_temp(tray: Option<&AmsTray>) -> u16 {
    if let Some(t) = tray {
        if let (Some(lo), Some(hi)) = (t.nozzle_temp_min, t.nozzle_temp_max) {
            if lo >= 150 && hi >= lo && hi <= 350 {
                return ((u32::from(lo) + u32::from(hi)) / 2) as u16;
            }
        } else if let Some(lo) = t.nozzle_temp_min {
            if (150..=350).contains(&lo) {
                return lo;
            }
        }
        let mat = t.filament_type.trim().to_ascii_uppercase();
        if mat.contains("PPS") || mat.contains("PPA") || mat.contains("PEEK") {
            return 310;
        }
        if mat.contains("PA")
            || mat.contains("NYLON")
            || mat.contains("PC")
            || mat.contains("PET-CF")
        {
            return 280;
        }
        if mat.contains("ABS") || mat.contains("ASA") || mat.contains("HIPS") {
            return 260;
        }
        if mat.contains("PETG") || mat.contains("PET") {
            return 250;
        }
        if mat.contains("TPU") || mat.contains("TPE") {
            return 230;
        }
    }
    220
}

/// Compare dot-separated Bambu firmware version strings (e.g. `"01.03.00.00"` vs `"1.3.0.0"`).
pub fn compare_fw_version(a: &str, b: &str) -> Ordering {
    let parse_parts = |s: &str| -> Vec<u32> {
        s.trim()
            .trim_start_matches('v')
            .trim_start_matches('V')
            .split('.')
            .map(|p| {
                let digits: String = p.chars().take_while(|c| c.is_ascii_digit()).collect();
                digits.parse::<u32>().unwrap_or(0)
            })
            .collect()
    };
    let pa = parse_parts(a);
    let pb = parse_parts(b);
    let len = pa.len().max(pb.len());
    for i in 0..len {
        let va = pa.get(i).copied().unwrap_or(0);
        let vb = pb.get(i).copied().unwrap_or(0);
        match va.cmp(&vb) {
            Ordering::Equal => continue,
            other => return other,
        }
    }
    Ordering::Equal
}

/// Return only cloud `/device/version` packages strictly newer than the printer's installed firmware.
pub fn filter_newer_firmware_updates(
    updates: &[CloudFirmwareUpdate],
    machine: &MachineState,
) -> Vec<CloudFirmwareUpdate> {
    updates
        .iter()
        .filter(|u| {
            let installed = if u.module.eq_ignore_ascii_case("ota") {
                if !machine.ota_version.is_empty() {
                    Some(machine.ota_version.as_str())
                } else {
                    machine
                        .module_versions
                        .iter()
                        .find(|m| m.name.eq_ignore_ascii_case("ota"))
                        .map(|m| m.sw_ver.as_str())
                }
            } else {
                machine
                    .module_versions
                    .iter()
                    .find(|m| m.name.eq_ignore_ascii_case(&u.module))
                    .map(|m| m.sw_ver.as_str())
            };
            match installed.filter(|v| !v.is_empty()) {
                Some(cur) => compare_fw_version(&u.version, cur) == Ordering::Greater,
                None => true,
            }
        })
        .cloned()
        .collect()
}

pub fn parse_temp_u16(raw: &str, max: u16) -> Result<u16, String> {
    let val: u16 = raw
        .trim()
        .parse()
        .map_err(|_| format!("invalid temperature '{raw}'"))?;
    if val > max {
        return Err(format!("temperature {val}°C exceeds safety limit {max}°C"));
    }
    Ok(val)
}

/// Match a cloud spool to a live AMS tray by valid RFID (`is_valid_tag_uid`) OR explicit cloud slot mapping.
pub fn find_tray_for_cloud_spool<'a>(
    spool: &FilamentSpool,
    ams: &'a AmsState,
) -> Option<&'a AmsTray> {
    let rfid = spool.cloud_rfid().trim();
    if is_valid_tag_uid(rfid) {
        if let Some(found) = ams.trays.iter().find(|t| {
            (is_valid_tag_uid(&t.tray_uuid) && t.tray_uuid.eq_ignore_ascii_case(rfid))
                || (is_valid_tag_uid(&t.tag_uid) && t.tag_uid.eq_ignore_ascii_case(rfid))
        }) {
            return Some(found);
        }
    }
    if spool.in_printer && spool.ams_id >= 0 && spool.slot_id >= 0 {
        return ams
            .trays
            .iter()
            .find(|t| i32::from(t.ams_id) == spool.ams_id && i32::from(t.id) == spool.slot_id);
    }
    None
}

/// Match a live AMS tray to a cloud spool by valid RFID (`is_valid_tag_uid`) OR explicit cloud slot mapping.
pub fn find_cloud_spool_for_tray<'a>(
    spools: &'a [FilamentSpool],
    tray: &AmsTray,
) -> Option<&'a FilamentSpool> {
    let uuid = tray.tray_uuid.trim();
    if is_valid_tag_uid(uuid) {
        if let Some(found) = spools.iter().find(|s| {
            let sr = s.cloud_rfid().trim();
            is_valid_tag_uid(sr) && sr.eq_ignore_ascii_case(uuid)
        }) {
            return Some(found);
        }
    }
    let chip = tray.tag_uid.trim();
    if is_valid_tag_uid(chip) {
        if let Some(found) = spools.iter().find(|s| {
            let sr = s.cloud_rfid().trim();
            is_valid_tag_uid(sr) && sr.eq_ignore_ascii_case(chip)
        }) {
            return Some(found);
        }
    }
    spools.iter().find(|s| {
        s.in_printer && s.ams_id == i32::from(tray.ams_id) && s.slot_id == i32::from(tray.id)
    })
}

pub fn count_ams_tray_uuid_matches(spools: &[FilamentSpool], ams: &AmsState) -> usize {
    ams.trays
        .iter()
        .filter(|t| find_cloud_spool_for_tray(spools, t).is_some())
        .count()
}

/// Build Bambu Cloud v2 `/v1/design-user-service/my/filament/v2/slot-mappings/sync` params.
pub fn build_slot_mappings_sync_params(
    dev_id: &str,
    spools: &[FilamentSpool],
    ams: &AmsState,
    machine: &MachineState,
) -> SlotMappingsSyncParams {
    let mappings: Vec<SlotMappingItem> = ams
        .trays
        .iter()
        .map(|t| {
            let unit = ams.units.iter().find(|u| u.id == t.ams_id);
            let ams_type = unit.map(|u| i32::from(u.ams_type.max(1))).unwrap_or(1);
            let ams_sn = unit
                .map(|u| u.ams_sn.trim())
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .or_else(|| {
                    let ams_key = format!("ams/{}", t.ams_id);
                    let n3f_key = format!("n3f/{}", t.ams_id);
                    machine
                        .module_versions
                        .iter()
                        .find(|m| {
                            (m.name.eq_ignore_ascii_case(&ams_key)
                                || m.name.eq_ignore_ascii_case(&n3f_key))
                                && !m.sn.trim().is_empty()
                        })
                        .map(|m| m.sn.trim().to_string())
                })
                .unwrap_or_else(|| format!("{dev_id}-AMS{}", t.ams_id));
            let rfid = if is_valid_tag_uid(&t.tray_uuid) {
                t.tray_uuid.trim().to_string()
            } else if is_valid_tag_uid(&t.tag_uid) {
                t.tag_uid.trim().to_string()
            } else {
                String::new()
            };
            let spool_id = find_cloud_spool_for_tray(spools, t)
                .and_then(|s| s.spool_id.parse::<i64>().ok())
                .unwrap_or(0);
            SlotMappingItem {
                ams_sn,
                slot_id: t.id.to_string(),
                spool_id,
                rfid,
                ams_id: i32::from(t.ams_id),
                ams_type,
            }
        })
        .collect();
    SlotMappingsSyncParams {
        dev_id: dev_id.to_string(),
        mappings,
    }
}

fn parse_soft_match_items(hits: &[FilamentSpool], candidates: &[Value]) -> Vec<SoftMatchItem> {
    if !candidates.is_empty() {
        let mut out = Vec::new();
        for cand in candidates {
            let sid = cand
                .get("spoolId")
                .or_else(|| cand.get("spool_id"))
                .and_then(|v| {
                    v.as_i64()
                        .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
                })
                .unwrap_or(0);
            let tid = cand
                .get("targetSpoolId")
                .or_else(|| cand.get("target_spool_id"))
                .or_else(|| cand.get("candidateSpoolId"))
                .and_then(|v| {
                    v.as_i64()
                        .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
                })
                .unwrap_or(sid);
            let spool = hits
                .iter()
                .find(|s| s.spool_id.parse::<i64>().ok() == Some(sid))
                .cloned()
                .unwrap_or_else(|| FilamentSpool {
                    spool_id: sid.to_string(),
                    ..FilamentSpool::default()
                });
            let label = cand
                .get("label")
                .or_else(|| cand.get("name"))
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| {
                    let s_label = spool.label();
                    if s_label.trim().is_empty() {
                        format!("Spool #{sid} → Target #{tid}")
                    } else {
                        format!("{s_label} (target #{tid})")
                    }
                });
            out.push(SoftMatchItem {
                spool,
                target_spool_id: tid,
                label,
            });
        }
        return out;
    }
    hits.iter()
        .cloned()
        .map(|spool| {
            let target = spool.spool_id.parse::<i64>().unwrap_or(0);
            let label = spool.label();
            SoftMatchItem {
                spool,
                target_spool_id: target,
                label,
            }
        })
        .collect()
}

pub fn parse_cloud_firmware_updates(v: &Value) -> Vec<CloudFirmwareUpdate> {
    let mut out = Vec::new();
    let devices = v
        .get("devices")
        .and_then(Value::as_array)
        .or_else(|| v.pointer("/data/devices").and_then(Value::as_array));
    if let Some(devs) = devices {
        for dev in devs {
            if let Some(fws) = dev.get("firmware").and_then(Value::as_array) {
                for fw in fws {
                    let version = fw
                        .get("version")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    if version.is_empty() {
                        continue;
                    }
                    out.push(CloudFirmwareUpdate {
                        module: fw
                            .get("module")
                            .or_else(|| fw.get("name"))
                            .and_then(Value::as_str)
                            .unwrap_or("ota")
                            .to_string(),
                        version,
                        description: fw
                            .get("description")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string(),
                        status: fw
                            .get("status")
                            .and_then(Value::as_str)
                            .unwrap_or("release")
                            .to_string(),
                    });
                }
            }
        }
    }
    out
}

/// Run a Bambu Cloud REST call using the persisted session, automatically refreshing on HTTP 401
/// and persisting the refreshed token back to disk.
fn run_cloud<T>(op: impl FnMut(&CloudApi) -> Result<T, CloudApiError>) -> Result<T, String> {
    CloudApi::run_with_refresh(&default_config_dir(), op).map_err(|e| e.to_string())
}

/// Crisp procedural H2C chamber live camera frame for deterministic headless UX screenshots.
fn synthetic_h2c_camera_frame() -> (image::Handle, u32, u32, String) {
    let (handle, w, h) = synthetic_h2c_camera_rgba();
    (handle, w, h, "TUTK 1080p".into())
}

fn synthetic_h2c_camera_rgba() -> (image::Handle, u32, u32) {
    let w = 480u32;
    let h = 270u32;
    let mut rgba = vec![0u8; (w * h * 4) as usize];
    for y in 0..h {
        for x in 0..w {
            let idx = ((y * w + x) * 4) as usize;
            // Subtle dark chamber walls + illuminated buildplate + dual toolhead gantry silhouette
            let gantry = (32..=54).contains(&y) && (36..=444).contains(&x);
            let toolhead = (48..=96).contains(&y) && (210..=284).contains(&x);
            let plate = (170..=248).contains(&y) && (68..=412).contains(&x);
            let plate_grid = plate && ((x - 68) % 28 == 0 || (y - 170) % 20 == 0);
            let part = (122..=202).contains(&y) && (198..=282).contains(&x);
            let led_bar = (8..=13).contains(&y) && (60..=420).contains(&x);
            let (r, g, b) = if led_bar {
                (0xE8, 0xF2, 0xF0)
            } else if part {
                (0x00, 0x9E, 0x42)
            } else if toolhead {
                (0x3B, 0x44, 0x52)
            } else if gantry {
                (0x28, 0x2E, 0x38)
            } else if plate_grid {
                (0x34, 0x3D, 0x48)
            } else if plate {
                (0x1E, 0x22, 0x29)
            } else {
                let grad = ((y * 18) / h) as u8;
                (0x10 + grad / 3, 0x12 + grad / 3, 0x16 + grad / 2)
            };
            rgba[idx] = r;
            rgba[idx + 1] = g;
            rgba[idx + 2] = b;
            rgba[idx + 3] = 255;
        }
    }
    (image::Handle::from_rgba(w, h, rgba), w, h)
}

// =============================================================================
// UI Widget Helpers
// =============================================================================

fn card<'a>(
    title: &'a str,
    body: impl Into<Element<'a, DeviceExtMsg>>,
) -> Element<'a, DeviceExtMsg> {
    container(column![text(title).size(theme::TITLE_SIZE), body.into()].spacing(8))
        .padding(12)
        .width(Fill)
        .style(|_| theme::card())
        .into()
}

fn card_owned<'a>(
    title: String,
    body: impl Into<Element<'a, DeviceExtMsg>>,
) -> Element<'a, DeviceExtMsg> {
    container(column![text(title).size(theme::TITLE_SIZE), body.into()].spacing(8))
        .padding(12)
        .width(Fill)
        .style(|_| theme::card())
        .into()
}

fn quiet_btn<'a>(
    content: impl Into<Element<'a, DeviceExtMsg>>,
) -> button::Button<'a, DeviceExtMsg> {
    button(content)
        .padding([4, 9])
        .style(|_, status| theme::quiet(status))
}

fn status_pill<'a>(label: String, color: Color) -> Element<'a, DeviceExtMsg> {
    container(text(label).size(11).color(color))
        .padding([2, 8])
        .style(move |_| container::Style {
            background: Some(Background::Color(Color { a: 0.14, ..color })),
            border: Border {
                color,
                width: 1.0,
                radius: 10.0.into(),
            },
            ..container::Style::default()
        })
        .into()
}

#[allow(clippy::too_many_arguments)]
fn nozzle_control_box<'a>(
    title: &'a str,
    actual: f32,
    target: f32,
    active: bool,
    input: &'a str,
    on_input: fn(String) -> DeviceExtMsg,
    on_set: DeviceExtMsg,
    on_select: DeviceExtMsg,
) -> Element<'a, DeviceExtMsg> {
    let badge = if active { "ACTIVE" } else { "Standby" };
    let badge_col = if active {
        theme::PREPARE
    } else {
        theme::TEXT_MUTED
    };
    container(
        column![
            row![
                text(title).size(12),
                Space::new().width(Fill),
                status_pill(badge.into(), badge_col),
            ]
            .align_y(Alignment::Center),
            text(format!("{actual:.0} / {target:.0}°C")).size(16),
            row![
                text_input("°C", input)
                    .on_input(on_input)
                    .width(60)
                    .style(theme::field),
                quiet_btn("Set").on_press(on_set),
                quiet_btn(if active { "Selected" } else { "Select" }).on_press(on_select),
            ]
            .spacing(4),
        ]
        .spacing(6),
    )
    .padding(8)
    .width(Fill)
    .style(move |_| {
        let p = theme::tokens();
        container::Style {
            background: Some(Background::Color(p.inactive)),
            border: Border {
                color: if active { p.prepare } else { p.card_border },
                width: if active { 1.5 } else { 1.0 },
                radius: 4.0.into(),
            },
            ..container::Style::default()
        }
    })
    .into()
}

fn fan_slider_row<'a>(
    label: &'a str,
    pct: u8,
    on_change: fn(u8) -> DeviceExtMsg,
    on_send: DeviceExtMsg,
) -> Element<'a, DeviceExtMsg> {
    row![
        text(format!("{label}: {pct}%"))
            .size(11)
            .color(theme::TEXT_MUTED)
            .width(108),
        slider(0u8..=100u8, pct, on_change)
            .step(5u8)
            .style(theme::range),
        quiet_btn(text("Set").size(11)).on_press(on_send),
    ]
    .spacing(8)
    .align_y(Alignment::Center)
    .into()
}

fn hms_severity_color(sev: HmsSeverity) -> Color {
    match sev {
        HmsSeverity::Fatal => Color::from_rgb8(0xE0, 0x6C, 0x69),
        HmsSeverity::Serious => theme::PLATE_ORANGE,
        HmsSeverity::Common => Color::from_rgb8(0xF1, 0xC4, 0x0F),
        HmsSeverity::Info => theme::PREVIEW,
        HmsSeverity::Unknown => theme::TEXT_MUTED,
    }
}

fn hms_alert_box<'a>(
    severity: HmsSeverity,
    code: &'a str,
    message: &'a str,
    wiki_url: &'a str,
    actions: &'a [HmsActionButton],
) -> Element<'a, DeviceExtMsg> {
    let accent = hms_severity_color(severity);
    let mut act_row = row![].spacing(6);
    if actions.is_empty() {
        let code_owned = code.replace('-', "");
        act_row = act_row
            .push(
                quiet_btn(text("Resume").size(11)).on_press(DeviceExtMsg::HmsExecuteAction {
                    err_code: code_owned.clone(),
                    action: HmsActionButton::from_code(2),
                    wiki_url: wiki_url.to_string(),
                }),
            )
            .push(
                quiet_btn(text("Ignore").size(11)).on_press(DeviceExtMsg::HmsExecuteAction {
                    err_code: code_owned.clone(),
                    action: HmsActionButton::from_code(27),
                    wiki_url: wiki_url.to_string(),
                }),
            )
            .push(quiet_btn(text("Dismiss (uiop)").size(11)).on_press(
                DeviceExtMsg::HmsExecuteAction {
                    err_code: code_owned,
                    action: HmsActionButton::from_code(10004),
                    wiki_url: wiki_url.to_string(),
                },
            ));
    } else {
        let err_raw = code.replace('-', "");
        for btn in actions {
            act_row = act_row.push(quiet_btn(text(btn.label.as_str()).size(11)).on_press(
                DeviceExtMsg::HmsExecuteAction {
                    err_code: err_raw.clone(),
                    action: btn.clone(),
                    wiki_url: wiki_url.to_string(),
                },
            ));
        }
    }

    if !wiki_url.trim().is_empty() {
        act_row = act_row.push(
            button(text("Wiki ↗").size(11))
                .padding([4, 9])
                .style(|_, s| theme::slice_plate(s))
                .on_press(DeviceExtMsg::OpenWikiUrl(wiki_url.to_string())),
        );
    }

    container(
        column![
            row![
                status_pill(severity.label().into(), accent),
                text(code).size(11).color(theme::TEXT_MUTED),
            ]
            .spacing(6)
            .align_y(Alignment::Center),
            text(message).size(12),
            act_row.wrap(),
        ]
        .spacing(6),
    )
    .padding(8)
    .width(Fill)
    .style(move |_| container::Style {
        background: Some(Background::Color(Color { a: 0.10, ..accent })),
        border: Border {
            color: accent,
            width: 1.0,
            radius: 4.0.into(),
        },
        ..container::Style::default()
    })
    .into()
}

/// Interactive wrapper around a rendered Skip Objects plate image that converts left-clicks
/// inside the image bounds into normalized `(u, v)` coordinates for [`DeviceExtMsg::SkipCanvasClick`].
struct PickSurface<'a> {
    content: Element<'a, DeviceExtMsg>,
}

impl<'a> PickSurface<'a> {
    fn new(content: Element<'a, DeviceExtMsg>) -> Self {
        Self { content }
    }
}

impl Widget<DeviceExtMsg, iced::Theme, iced::Renderer> for PickSurface<'_> {
    fn size(&self) -> Size<Length> {
        self.content.as_widget().size()
    }

    fn size_hint(&self) -> Size<Length> {
        self.content.as_widget().size_hint()
    }

    fn tag(&self) -> tree::Tag {
        tree::Tag::stateless()
    }

    fn state(&self) -> tree::State {
        tree::State::None
    }

    fn children(&self) -> Vec<Tree> {
        vec![Tree::new(&self.content)]
    }

    fn diff(&self, tree: &mut Tree) {
        tree.diff_children(std::slice::from_ref(&self.content));
    }

    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &iced::Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        self.content
            .as_widget_mut()
            .layout(&mut tree.children[0], renderer, limits)
    }

    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut iced::Renderer,
        theme: &iced::Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        self.content.as_widget().draw(
            &tree.children[0],
            renderer,
            theme,
            style,
            layout,
            cursor,
            viewport,
        );
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &iced::Renderer,
        operation: &mut dyn Operation,
    ) {
        self.content
            .as_widget_mut()
            .operate(&mut tree.children[0], layout, renderer, operation);
    }

    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &iced::Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, DeviceExtMsg>,
        viewport: &Rectangle,
    ) {
        if let Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)) = event {
            let bounds = layout.bounds();
            if let Some(pos) = cursor.position_in(bounds) {
                if bounds.width > 0.0 && bounds.height > 0.0 {
                    let u = (pos.x / bounds.width).clamp(0.0, 1.0);
                    let v = (pos.y / bounds.height).clamp(0.0, 1.0);
                    shell.publish(DeviceExtMsg::SkipCanvasClick(u, v));
                    shell.capture_event();
                    return;
                }
            }
        }
        self.content.as_widget_mut().update(
            &mut tree.children[0],
            event,
            layout,
            cursor,
            renderer,
            clipboard,
            shell,
            viewport,
        );
    }

    fn mouse_interaction(
        &self,
        _tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        _viewport: &Rectangle,
        _renderer: &iced::Renderer,
    ) -> mouse::Interaction {
        if cursor.is_over(layout.bounds()) {
            mouse::Interaction::Pointer
        } else {
            mouse::Interaction::None
        }
    }

    fn overlay<'b>(
        &'b mut self,
        tree: &'b mut Tree,
        layout: Layout<'b>,
        renderer: &iced::Renderer,
        viewport: &Rectangle,
        translation: Vector,
    ) -> Option<overlay::Element<'b, DeviceExtMsg, iced::Theme, iced::Renderer>> {
        self.content.as_widget_mut().overlay(
            &mut tree.children[0],
            layout,
            renderer,
            viewport,
            translation,
        )
    }
}

/// Render a high-contrast dark-theme plate overlay from raw `pick_<N>.png` RGBA8 pixels,
/// highlighting active (green), selected-to-skip (orange), and skipped (crimson hatched) objects.
fn render_skip_pick_display(
    width: u32,
    height: u32,
    pick_rgba: &[u8],
    selected: &BTreeSet<u32>,
    skipped: &BTreeSet<u32>,
) -> image::Handle {
    let mut out = vec![
        0u8;
        (width as usize)
            .saturating_mul(height as usize)
            .saturating_mul(4)
    ];
    for y in 0..height {
        for x in 0..width {
            let idx = ((y * width + x) * 4) as usize;
            let id = pick_image_id_at(pick_rgba, width, height, x, y);
            let (r, g, b) = if id == 0 {
                // Dark buildplate background with subtle 24px grid
                let border = x == 0 || y == 0 || x + 1 == width || y + 1 == height;
                let grid = x % 24 == 0 || y % 24 == 0;
                if border {
                    (0x36, 0x3D, 0x47)
                } else if grid {
                    (0x23, 0x28, 0x30)
                } else {
                    (0x16, 0x19, 0x1E)
                }
            } else {
                // Edge detection for crisp 1px silhouette outline
                let is_edge = x == 0
                    || y == 0
                    || x + 1 == width
                    || y + 1 == height
                    || pick_image_id_at(pick_rgba, width, height, x - 1, y) != id
                    || pick_image_id_at(pick_rgba, width, height, x + 1, y) != id
                    || pick_image_id_at(pick_rgba, width, height, x, y - 1) != id
                    || pick_image_id_at(pick_rgba, width, height, x, y + 1) != id;
                if skipped.contains(&id) {
                    if is_edge {
                        (0xC8, 0x4B, 0x4F)
                    } else if (x + y) % 8 < 2 {
                        (0x52, 0x20, 0x24)
                    } else {
                        (0x74, 0x2D, 0x32)
                    }
                } else if selected.contains(&id) {
                    if is_edge {
                        (0xFF, 0xE2, 0xB8)
                    } else {
                        (0xE8, 0x7A, 0x24)
                    }
                } else if is_edge {
                    (0x63, 0xE6, 0xBE)
                } else {
                    match id % 4 {
                        0 => (0x1B, 0x8F, 0x6A),
                        1 => (0x20, 0xA4, 0x7B),
                        2 => (0x17, 0x7D, 0x68),
                        _ => (0x25, 0x99, 0x82),
                    }
                }
            };
            if idx + 3 < out.len() {
                out[idx] = r;
                out[idx + 1] = g;
                out[idx + 2] = b;
                out[idx + 3] = 255;
            }
        }
    }
    image::Handle::from_rgba(width, height, out)
}

/// Deterministic synthetic `pick_1.png` RGBA buffer for the 3 seeded H2C demo objects (IDs 1, 2, 3).
fn synthetic_skip_pick_canvas(
    objects: &[SkipObjectItem],
    selected: &BTreeSet<u32>,
) -> SkipPickCanvasData {
    let w = 256u32;
    let h = 160u32;
    let mut pick_rgba = vec![0u8; (w * h * 4) as usize];
    for y in 0..h {
        for x in 0..w {
            let idx = ((y * w + x) * 4) as usize;
            // Object 1: main gear housing (left circular/rounded block)
            let dx1 = x as i32 - 68;
            let dy1 = y as i32 - 80;
            // Object 2: planetary carrier (center-right rectangle)
            let in_obj2 = (124..=196).contains(&x) && (32..=118).contains(&y);
            // Object 3: support cap #3 (bottom-right rounded pad)
            let dx3 = x as i32 - 218;
            let dy3 = y as i32 - 118;
            let id: u32 = if dx1 * dx1 + dy1 * dy1 <= 40 * 40 {
                1
            } else if in_obj2 {
                2
            } else if dx3 * dx3 + dy3 * dy3 <= 24 * 24 {
                3
            } else {
                0
            };
            pick_rgba[idx] = (id & 0xFF) as u8;
            pick_rgba[idx + 1] = ((id >> 8) & 0xFF) as u8;
            pick_rgba[idx + 2] = ((id >> 16) & 0xFF) as u8;
            pick_rgba[idx + 3] = 255;
        }
    }
    let bounds = extract_pick_image_bounds(&pick_rgba, w, h);
    let skipped: BTreeSet<u32> = objects.iter().filter(|o| o.skipped).map(|o| o.id).collect();
    let display_handle = render_skip_pick_display(w, h, &pick_rgba, selected, &skipped);
    SkipPickCanvasData {
        width: w,
        height: h,
        pick_rgba: Arc::new(pick_rgba),
        display_handle,
        bounds,
    }
}

/// Blocking worker fetching `Metadata/slice_info.config` + `Metadata/pick_<plate_idx>.png`
/// via LAN `:6000` `mem:/16` (`get_project_file`), with remote TUTK `0x3001` fallback.
#[allow(clippy::too_many_arguments)]
fn fetch_skip_objects_blocking(
    host: &str,
    code: &str,
    serial: &str,
    fw: &str,
    lan_hint: Option<Ipv4Addr>,
    lan_ok: bool,
    tutk_ok: bool,
    plate_idx: u32,
) -> Result<SkipObjectsLoadedPayload, String> {
    let mut slice_xml: Option<String> = None;
    let mut pick_png: Option<Vec<u8>> = None;
    let mut source_note = "LAN :6000 mem:/16";

    if lan_ok {
        let serial_opt = (!serial.is_empty()).then_some(serial);
        match TlsTunnel6000Client::connect_with_timeout(
            host,
            LAN_TUNNEL_PORT,
            code,
            serial_opt,
            Duration::from_secs(10),
        ) {
            Ok(mut client) => match client.download_skip_objects_bundle(plate_idx) {
                Ok(bundle) => {
                    if !bundle.slice_info_xml.is_empty() {
                        slice_xml = Some(bundle.slice_info_xml);
                    }
                    if !bundle.pick_png.is_empty() {
                        pick_png = Some(bundle.pick_png);
                    }
                }
                Err(err) if !tutk_ok => return Err(err.to_string()),
                Err(_) => {}
            },
            Err(err) if !tutk_ok => return Err(err.to_string()),
            Err(_) => {}
        }
    }

    if slice_xml.is_none() && pick_png.is_none() && tutk_ok {
        source_note = "TUTK 0x3001 mem:/16";
        let dir = default_config_dir();
        let mut api = CloudApi::from_config_dir_auto_refresh(&dir).map_err(|e| e.to_string())?;
        let fw_opt = (!fw.is_empty()).then_some(fw);
        let mut creds = api
            .with_retry(|api| api.mint_camera_creds_with(serial, fw_opt))
            .map_err(|e| e.to_string())?;
        if creds.device.is_empty() {
            creds.device = serial.to_string();
        }
        let pick_rel = format!("Metadata/pick_{plate_idx}.png");
        if let Ok(out) =
            tutk_download_project_file(&creds, lan_hint, &pick_rel, Duration::from_secs(15))
        {
            if !out.data.is_empty() {
                pick_png = Some(out.data);
            }
        }
        if let Ok(out) = tutk_download_project_file(
            &creds,
            lan_hint,
            "Metadata/slice_info.config",
            Duration::from_secs(15),
        ) {
            if !out.data.is_empty() {
                slice_xml = Some(String::from_utf8_lossy(&out.data).into_owned());
            }
        }
    }

    if slice_xml.is_none() && pick_png.is_none() {
        return Err(
            "printer returned neither pick_<N>.png nor slice_info.config over mem:/16".into(),
        );
    }

    let (label_object_enabled, objects) = if let Some(xml) = &slice_xml {
        let info = parse_skip_objects_slice_info(xml, plate_idx);
        (
            info.label_object_enabled,
            info.objects
                .into_iter()
                .map(|o| (o.identify_id, o.name))
                .collect(),
        )
    } else {
        (true, Vec::new())
    };

    let (pick_width, pick_height, pick_rgba) = if let Some(png_bytes) = pick_png {
        let (w, h, rgba) = crate::decode_png(&png_bytes)?;
        (w, h, Some(Arc::new(rgba)))
    } else {
        (0, 0, None)
    };

    Ok(SkipObjectsLoadedPayload {
        plate_idx,
        label_object_enabled,
        objects,
        pick_width,
        pick_height,
        pick_rgba,
        source_note: source_note.to_string(),
    })
}

/// Blocking worker fetching the active job's plate cover thumbnail from Bambu Cloud
/// (`GET /v1/iot-service/api/user/task/<subtask_id>` -> `context.plates[plate_idx].thumbnail.url`),
/// falling back to LAN `:6000` `mem:/16` `Metadata/plate_<plate_idx>.png`.
fn fetch_active_job_cover_blocking(
    subtask_id: &str,
    plate_idx: u32,
    has_cloud: bool,
    lan_ok: bool,
    host: &str,
    code: &str,
    serial: &str,
) -> Result<PreviewImage, String> {
    if has_cloud {
        let dir = default_config_dir();
        if let Ok(mut api) = CloudApi::from_config_dir_auto_refresh(&dir) {
            if let Ok(v) = api.with_retry(|api| api.get_subtask_info(subtask_id)) {
                if let Some(cover) = parse_subtask_cover_info(&v, Some(plate_idx)) {
                    if let Ok(bytes) = CloudApi::download_public_url_bytes(&cover.thumbnail_url) {
                        let label = format!("Plate {} cover", cover.plate_index);
                        if let Ok(img) = decode_preview_image(&bytes, &label) {
                            return Ok(img);
                        }
                    }
                }
            }
        }
    }

    if lan_ok {
        let serial_opt = (!serial.is_empty()).then_some(serial);
        let mut client = TlsTunnel6000Client::connect_with_timeout(
            host,
            LAN_TUNNEL_PORT,
            code,
            serial_opt,
            Duration::from_secs(3),
        )
        .map_err(|e| e.to_string())?;
        let rel = format!("Metadata/plate_{plate_idx}.png");
        if let Ok(out) = client.download_project_file(&rel, None) {
            if !out.data.is_empty() {
                if let Ok(img) =
                    decode_preview_image(&out.data, &format!("Plate {plate_idx} cover (mem:/16)"))
                {
                    return Ok(img);
                }
            }
        }
    }

    Err("no active job cover available from cloud subtask or LAN mem:/16".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn h2c_dual_nozzle_and_packed_chamber_formatting() {
        let (machine, ams) = DeviceExtState::seeded_h2c_machine_and_ams();
        let (ra, rt, la, lt) = h2c_nozzle_temps(&machine);
        assert_eq!((ra, rt, la, lt), (220.0, 220.0, 185.0, 190.0));
        let line = format_h2c_status_line(&machine, &ams);
        assert!(line.contains("R 220/220°C"));
        assert!(line.contains("L 185/190°C"));
        assert!(line.contains("ch 44/45°C"));
        assert!(line.contains("AMS 24%RH"));
    }

    #[test]
    fn transport_badge_transitions_cover_lan_cloud_and_failback() {
        assert_eq!(
            compute_transport_badge(true, true, TransportMode::LanPreferred, true, false),
            TransportBadge::LanPinned
        );
        assert_eq!(
            compute_transport_badge(false, true, TransportMode::CloudSubscribed, true, false),
            TransportBadge::Failback
        );
        assert_eq!(
            compute_transport_badge(false, true, TransportMode::CloudSubscribed, false, false),
            TransportBadge::CloudMqtt
        );
        assert_eq!(
            compute_transport_badge(false, false, TransportMode::CloudSubscribed, false, false),
            TransportBadge::Disconnected
        );
    }

    #[test]
    fn hms_31b_demo_alerts_carry_actionable_mqtt_commands() {
        let demo = DeviceExtState::seeded_h2c_demo();
        assert_eq!(demo.hms_model_prefix, "31B");
        assert_eq!(demo.hms_entries.len(), 2);
        let first = &demo.hms_entries[0];
        assert_eq!(first.severity, HmsSeverity::Serious);
        let resume_cmd = first.actions[0]
            .to_mqtt_command(1, &first.long_error_code, "908144201", "", 0)
            .expect("resume MQTT");
        assert!(resume_cmd.contains("\"command\":\"resume\""));
        let uiop_cmd = first.actions[3]
            .to_mqtt_command(2, &first.long_error_code, "908144201", "", 0)
            .expect("uiop MQTT");
        assert!(uiop_cmd.contains("\"command\":\"uiop\""));
    }

    #[test]
    fn ota_and_skip_objects_require_confirmation_guards() {
        let mut st = DeviceExtState::seeded_h2c_demo();
        let (machine, ams) = DeviceExtState::seeded_h2c_machine_and_ams();
        let ctx = DeviceContext {
            host: "",
            access_code: "",
            serial: "31B00A000000001",
            cloud_region: "us",
            cloud_user: "test",
            has_bearer: false,
            camera_live: false,
            machine: &machine,
            ams: &ams,
        };

        // OTA request only arms guard
        let _ = st.update(
            DeviceExtMsg::RequestOta(OtaConfirmAction::ConfirmUpgrade),
            &ctx,
        );
        assert_eq!(st.pending_ota, Some(OtaConfirmAction::ConfirmUpgrade));
        let _ = st.update(DeviceExtMsg::CancelOta, &ctx);
        assert!(st.pending_ota.is_none());

        // Skip objects requires selection + confirmation
        let _ = st.update(DeviceExtMsg::ToggleSkipObject(2), &ctx);
        let _ = st.update(DeviceExtMsg::RequestSkipObjects, &ctx);
        assert!(st.confirm_skip_open);
        assert!(!st.skip_objects[1].skipped);
        let _ = st.update(DeviceExtMsg::CancelSkipObjects, &ctx);
        assert!(!st.confirm_skip_open);
        assert!(!st.skip_objects[1].skipped);
    }

    #[test]
    fn temp_and_fan_conversions_enforce_safety_bounds() {
        assert_eq!(parse_temp_u16("220", 350).unwrap(), 220);
        assert!(parse_temp_u16("500", 350).is_err());
        assert!(parse_temp_u16("abc", 350).is_err());
        assert_eq!(fan_pct_to_u8(0), 0);
        assert_eq!(fan_pct_to_u8(100), 255);
        // Real H2C 0..=15 push_status scale
        assert_eq!(fan_u8_to_pct(0), 0);
        assert_eq!(fan_u8_to_pct(15), 100);
        assert_eq!(fan_u8_to_pct(5), 33);
        // Legacy 0..=255 PWM scale
        assert_eq!(fan_u8_to_pct(255), 100);
        assert_eq!(fan_u8_to_pct(128), 50);
    }

    #[test]
    fn ota_version_compare_prevents_up_to_date_false_positive() {
        assert_eq!(
            compare_fw_version("01.03.00.00", "1.3.0.0"),
            Ordering::Equal
        );
        assert_eq!(
            compare_fw_version("01.03.01.00", "01.03.00.00"),
            Ordering::Greater
        );
        assert_eq!(
            compare_fw_version("01.02.99.00", "01.03.00.00"),
            Ordering::Less
        );

        let machine = MachineState {
            ota_version: "01.03.00.00".into(),
            ..MachineState::default()
        };
        let same = vec![CloudFirmwareUpdate {
            module: "ota".into(),
            version: "01.03.00.00".into(),
            description: "current".into(),
            status: "release".into(),
        }];
        assert!(filter_newer_firmware_updates(&same, &machine).is_empty());

        let newer = vec![CloudFirmwareUpdate {
            module: "ota".into(),
            version: "01.03.01.00".into(),
            description: "next".into(),
            status: "release".into(),
        }];
        assert_eq!(filter_newer_firmware_updates(&newer, &machine).len(), 1);
    }

    #[test]
    fn material_load_temp_uses_tray_metadata_and_material_defaults() {
        let petg = AmsTray {
            filament_type: "PETG".into(),
            nozzle_temp_min: Some(230),
            nozzle_temp_max: Some(260),
            ..Default::default()
        };
        assert_eq!(material_load_temp(Some(&petg)), 245);

        let paht = AmsTray {
            filament_type: "PAHT-CF".into(),
            ..Default::default()
        };
        assert_eq!(material_load_temp(Some(&paht)), 280);

        let abs = AmsTray {
            filament_type: "ABS".into(),
            ..Default::default()
        };
        assert_eq!(material_load_temp(Some(&abs)), 260);
        assert_eq!(material_load_temp(None), 220);
    }

    #[test]
    fn live_snapshot_syncs_print_options_light2_ams_settings_s_obj_and_protects_slider_drag() {
        let mut st = DeviceExtState::new();
        let (mut machine, mut ams) = DeviceExtState::seeded_h2c_machine_and_ams();
        machine.cooling_fan = 15; // 100% on 0..15 H2C scale
        machine.aux_fan = 5; // 33%
        machine.chamber_light2_on = false;
        machine.print_options.parsed = true;
        machine.print_options.nozzle_blob_detect = false;
        machine.print_options.air_print_detect = false;
        machine.print_options.auto_recovery = false;
        machine.print_options.filament_tangle_detect = false;
        machine.print_options.auto_switch_filament = false;
        machine.print_options.sound_enable = false;
        machine.skipped_objects = vec![7, 12];
        ams.startup_read_option = Some(false);
        ams.tray_read_option = Some(false);
        ams.calibrate_remain_flag = true;

        // Simulate user actively dragging Part Fan slider to 75%
        let ctx = DeviceContext {
            host: "",
            access_code: "",
            serial: "31B00A000000001",
            cloud_region: "us",
            cloud_user: "test",
            has_bearer: false,
            camera_live: false,
            machine: &machine,
            ams: &ams,
        };
        let _ = st.update(DeviceExtMsg::PartFanPct(75), &ctx);

        st.apply_session_snapshot(SessionSnapshot {
            serial: "31B00A000000001".into(),
            machine,
            ams,
            lan_connected: true,
            cloud_connected: true,
            transport: TransportMode::LanPreferred,
            lan_ip: Some("192.168.1.165".into()),
            app_cert_installed_lan: false,
            app_cert_installed_cloud: false,
        });

        // Active Part Fan drag is preserved; Aux Fan syncs 5/15 -> 33%
        assert_eq!(st.part_fan_pct, 75);
        assert_eq!(st.aux_fan_pct, 33);
        // Live thermal targets initialize inputs
        assert_eq!(st.nozzle_right_input, "220");
        assert_eq!(st.nozzle_left_input, "190");
        assert_eq!(st.bed_temp_input, "60");
        assert_eq!(st.chamber_temp_input, "45");
        // Live print options, light 2, AMS user settings, and s_obj synced
        assert!(!st.opt_nozzle_clump);
        assert!(!st.opt_air_print);
        assert!(!st.opt_auto_recovery);
        assert!(!st.opt_filament_tangle);
        assert!(!st.opt_auto_switch_filament);
        assert!(!st.opt_sound);
        assert!(!st.light2_on);
        assert!(!st.ams_startup_read);
        assert!(!st.ams_tray_read);
        assert!(st.ams_calibrate_remain);
        assert!(st.skip_objects.iter().any(|o| o.id == 7 && o.skipped));
        assert!(st.skip_objects.iter().any(|o| o.id == 12 && o.skipped));
    }

    #[test]
    fn tray_uuid_matching_counts_h2c_cloud_spools_and_non_rfid_slot_mappings() {
        let demo = DeviceExtState::seeded_h2c_demo();
        let (machine, mut ams) = DeviceExtState::seeded_h2c_machine_and_ams();
        assert_eq!(count_ams_tray_uuid_matches(&demo.cloud_spools, &ams), 3);

        // Add a non-RFID cloud spool mapped to AMS1:S2 (with all-zero invalid tray_uuid on tray)
        ams.trays.push(AmsTray {
            ams_id: 1,
            id: 2,
            filament_type: "PETG".into(),
            tray_uuid: "00000000000000000000000000000000".into(),
            ..Default::default()
        });
        let mut spools = demo.cloud_spools.clone();
        spools.push(FilamentSpool {
            spool_id: "990001".into(),
            tray_uuid: "00000000000000000000000000000000".into(),
            in_printer: true,
            ams_id: 1,
            slot_id: 2,
            ..Default::default()
        });
        assert_eq!(count_ams_tray_uuid_matches(&spools, &ams), 4);

        let params = build_slot_mappings_sync_params("31B00A000000001", &spools, &ams, &machine);
        assert!(elysian_protocol::slot_mappings_valid(&params));
        let non_rfid_entry = params
            .mappings
            .iter()
            .find(|m| m.ams_id == 1 && m.slot_id == "2")
            .expect("non-RFID slot mapping");
        assert_eq!(non_rfid_entry.spool_id, 990001);
        assert!(non_rfid_entry.rfid.is_empty());
    }

    #[test]
    fn skip_objects_canvas_click_limit_and_all_skipped_abort_guard() {
        let mut st = DeviceExtState::seeded_h2c_demo();
        let (machine, ams) = DeviceExtState::seeded_h2c_machine_and_ams();
        let ctx = DeviceContext {
            host: "",
            access_code: "",
            serial: "31B00A000000001",
            cloud_region: "us",
            cloud_user: "test",
            has_bearer: false,
            camera_live: false,
            machine: &machine,
            ams: &ams,
        };

        // Clicking object 1 center (68/256 ≈ 0.265, 80/160 = 0.5) toggles object 1
        let _ = st.update(DeviceExtMsg::SkipCanvasClick(68.0 / 256.0, 0.5), &ctx);
        assert!(st.selected_skip_ids.contains(&1));
        assert!(!st.skip_would_abort_print()); // object 2 is still active

        // Clicking object 2 center (160/256 = 0.625, 75/160 ≈ 0.47) selects last remaining object
        // (object 3 is already skipped in demo) => skipping all remaining objects triggers abort!
        let _ = st.update(
            DeviceExtMsg::SkipCanvasClick(160.0 / 256.0, 75.0 / 160.0),
            &ctx,
        );
        assert!(st.selected_skip_ids.contains(&2));
        assert!(st.skip_would_abort_print());

        // Clicking already-skipped object 3 (218/256, 118/160) does not add it to selection
        let _ = st.update(
            DeviceExtMsg::SkipCanvasClick(218.0 / 256.0, 118.0 / 160.0),
            &ctx,
        );
        assert!(!st.selected_skip_ids.contains(&3));

        // Loading slice_info with label_object_enabled=false blocks RequestSkipObjects
        let _ = st.update(
            DeviceExtMsg::SkipObjectsLoaded(Ok(SkipObjectsLoadedPayload {
                plate_idx: 1,
                label_object_enabled: false,
                objects: vec![(1, "PartA".into()), (2, "PartB".into())],
                pick_width: 0,
                pick_height: 0,
                pick_rgba: None,
                source_note: "test".into(),
            })),
            &ctx,
        );
        assert!(!st.skip_label_object_enabled);
        let _ = st.update(DeviceExtMsg::RequestSkipObjects, &ctx);
        assert!(!st.confirm_skip_open);

        // Loading > 64 objects blocks RequestSkipObjects
        let many: Vec<(u32, String)> = (1..=65).map(|i| (i, format!("Obj {i}"))).collect();
        let _ = st.update(
            DeviceExtMsg::SkipObjectsLoaded(Ok(SkipObjectsLoadedPayload {
                plate_idx: 1,
                label_object_enabled: true,
                objects: many,
                pick_width: 0,
                pick_height: 0,
                pick_rgba: None,
                source_note: "test".into(),
            })),
            &ctx,
        );
        let _ = st.update(DeviceExtMsg::RequestSkipObjects, &ctx);
        assert!(!st.confirm_skip_open);
    }

    #[test]
    fn h2c_hardware_modules_card_visibility() {
        let st = DeviceExtState::seeded_h2c_demo();
        let (machine, _) = DeviceExtState::seeded_h2c_machine_and_ams();
        assert!(st.view_h2c_hardware_modules_card(&machine).is_some());
        assert!(st
            .view_h2c_hardware_modules_card(&MachineState::default())
            .is_none());
    }
}
