#![forbid(unsafe_code)]

mod chrome;
#[cfg(target_os = "linux")]
mod desktop;
pub mod device_ext;
mod filament;
pub mod files_pane;
mod inventory;
mod monitor;
mod plater;
pub mod prefs;
pub mod prepare_ext;
pub mod preview_pane;
pub mod print_modal;
mod sidebar;
mod snapshot;
pub mod theme;

pub use snapshot::{
    decode_png, encode_png, header_has_fill, png_delta, scale_rgba, sidebar_is_width, write_png,
    GuiSnapshot,
};

use elysian_alloc as _;
use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Instant, UNIX_EPOCH};

use elysian_config::{
    apply_sku_with_generic_base, clone_filament_as_user, delete_user_filament,
    discover_studio_presets, discover_studio_presets_in, list_filament_json_dir,
    list_studio_user_filaments, load_bbl_process, load_default_catalog, overlay_bbl_profile,
    patch_filament_colour, patch_user_filament_settings, profile_filament_id,
    project_settings_json, read_bambu_studio_bootstrap, read_bambu_studio_bootstrap_from,
    resolve_ams_filament, BambuStudioBootstrap, BblProfileEntry, BblProfileKind, CatalogFilament,
    CatalogIndex, FilamentMapMode, SeamPosition, SliceSettings, TopOneWallType,
};
use elysian_device::{AmsState, AmsTray, AmsUnit, MachineState};
use elysian_gcode::{
    parse_gcode, process_gcode_moves, write_gcode, write_gcode_and_process,
    write_gcode_for_objects, GcodeOptions, MoveRole, ProcessedToolpath,
};
use elysian_gpu::{
    force_vulkan_env, paint_overlay_color, probe_vulkan, screen_axis_len, slice_mesh_on_cuda,
    slice_volumes_on_cuda, AxisGizmo, CameraView, CudaContourJob, CudaError, CudaKernel,
    ExtrusionRole, FilamentMeta, Meshlet, PaintStrokePhase, PlaterTool, ShadedSolids, SolidKind,
    SolidStyle, ToolpathBuffer, ViewportEvent, ViewportScene,
};
use elysian_io::{
    load_mesh, load_model_with_progress, load_project_3mf_with_progress, read_3mf_thumbnail,
    write_model_3mf_bytes_with_thumbnail, write_project_3mf, write_stl, LoadStage,
    ProjectFilamentSlot, ProjectMeta3mf,
};
use elysian_model::{
    build_flow_rate_coupons, build_max_volumetric_tower, build_pa_calibration,
    build_retraction_towers, build_temp_tower, Model, TrianglePaint,
};
use elysian_protocol::cloud_print::{
    start_print_with_policy, AmsSlotPair, CloudPrintParams, PrintTransportPolicy,
};
use elysian_protocol::{
    auto_import_if_needed, camera_serial_from_bind, describe_hms, is_dummy_serial,
    load_cached_catalog, load_cloud_session, load_inventory, load_lan_codes, pack_config_3mf,
    pack_sliced_3mf, refresh_catalog, save_cloud_session, save_inventory, save_lan_codes, CloudApi,
    CloudDevice, CloudSession, FilamentSpool, Inventory, LanBackend, LayerFilamentList,
    LoginResult, MqttSession, PlatePackInput, ProjectFileOpts, SessionConfig, SliceFilamentInfo,
    SliceNozzleInfo, SliceObjectInfo, Sliced3mfInput, StudioPrinter,
};
use elysian_slicer::{
    check_print_path_conflicts, compute_filament_map, run_with_threads, slice_objects_parallel,
    slice_plates_parallel, slice_volumes_with_progress, slice_with_progress, GroupSlot, GroupTray,
    LayerHeightProfile,
};
use iced::widget::{button, checkbox, column, container, row, text};
use iced::{window, Element, Fill, Settings, Size, Subscription, Task, Theme};

/// Studio `MainFrame::SetSize(FromDIP(1200), FromDIP(800))` — 3:2, not iced's 4:3.
pub const WINDOW_SIZE: Size = Size::new(1200.0, 800.0);
const WINDOW_MIN: Size = Size::new(960.0, 640.0);
pub const SIDEBAR_WIDTH: f32 = 300.0;

use plater::{CoordSpace, XformField};

pub fn run() -> iced::Result {
    // KWin reads app_id from the session XDG dirs, not from winit's pixel icon.
    // Publish before the Vulkan re-exec so kded can index the files while the
    // child probes the GPU.
    #[cfg(target_os = "linux")]
    desktop::publish();
    // ICD + loader lookup must be set before the WGPU_BACKEND re-exec so the
    // child inherits NVIDIA's JSON instead of Mesa nouveau/lvp.
    force_vulkan_env();
    reexec_with_vulkan_if_needed();

    tracing_subscriber::fmt()
        .with_env_filter({
            let filter = tracing_subscriber::EnvFilter::from_default_env()
                .add_directive("elysian_ui=info".parse().unwrap())
                .add_directive("elysian_gpu=info".parse().unwrap());
            #[cfg(debug_assertions)]
            let filter = filter
                .add_directive("elysian_protocol=debug".parse().unwrap())
                .add_directive("elysian_ui=debug".parse().unwrap());
            filter
        })
        .init();

    force_vulkan_env();
    let report = probe_vulkan().unwrap_or_else(|err| {
        panic!("Vulkan adapter required on this host: {err}");
    });

    #[cfg(target_os = "linux")]
    if !report.is_vulkan {
        panic!(
            "expected Vulkan backend, got {} ({})",
            report.backend, report.name
        );
    }

    tracing::info!("GPU adapter: {} backend={}", report.name, report.backend);

    let adapter = format!("{} / {}", report.backend, report.name);
    let mut window = window::Settings {
        size: WINDOW_SIZE,
        min_size: Some(WINDOW_MIN),
        icon: window_icon(),
        ..window::Settings::default()
    };
    #[cfg(target_os = "linux")]
    {
        window.platform_specific.application_id = String::from(desktop::APP_ID);
    }
    iced::application(
        move || {
            let app = App::new(adapter.clone());
            let boot = if app.has_bearer {
                Task::done(Message::RefreshDevices)
            } else {
                Task::none()
            };
            (app, boot)
        },
        App::update,
        App::view,
    )
    .subscription(App::subscription)
    .title("Elysian Studio")
    .theme(App::theme)
    .style(|_, t| theme::window(t))
    .settings(Settings {
        antialiasing: true,
        default_text_size: iced::Pixels(13.0),
        id: Some(String::from("elysian-studio")),
        ..Settings::default()
    })
    .window(window)
    .centered()
    .run()
}

fn window_icon() -> Option<window::Icon> {
    let (width, height, rgba) = decode_png(include_bytes!("../assets/icon.png")).ok()?;
    window::icon::from_rgba(rgba, width, height).ok()
}

fn reexec_with_vulkan_if_needed() {
    if std::env::var("WGPU_BACKEND").ok().as_deref() == Some("vulkan") {
        return;
    }

    let current_exe = std::env::current_exe().expect("current_exe");
    let mut cmd = Command::new(&current_exe);
    cmd.env("WGPU_BACKEND", "vulkan")
        .args(std::env::args_os().skip(1));

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let err = cmd.exec();
        panic!("failed to re-exec with WGPU_BACKEND=vulkan: {err}");
    }

    #[cfg(not(unix))]
    {
        let status = cmd.status().expect("re-exec with WGPU_BACKEND=vulkan");
        std::process::exit(status.code().unwrap_or(1));
    }
}

pub struct App {
    #[allow(dead_code)]
    adapter: String,
    scene: ViewportScene,
    workspace: Workspace,
    busy: bool,
    status: String,
    host: String,
    access_code: String,
    serial: String,
    last_gcode: Option<String>,
    estimated_seconds: Option<f64>,
    settings: SliceSettings,
    model: Option<Arc<Model>>,
    plate: usize,
    by_object: bool,
    paint_kind: Option<PaintKind>,
    paint_blocker: bool,
    brush_mm: f32,
    show_axes: bool,
    gizmo_hover: bool,
    meshlet_gen: u64,
    load_gen: u64,
    load_progress: Option<LoadProgress>,
    object_aabbs: Vec<elysian_geom::Aabb3>,
    needs_display_pack: bool,
    pack_inflight: bool,
    pack_gen: u64,
    mqtt_status: String,
    process_profiles: Vec<BblProfileEntry>,
    filament_profiles: Vec<BblProfileEntry>,
    user_filaments: Vec<BblProfileEntry>,
    studio_filaments: Vec<BblProfileEntry>,
    machine_profiles: Vec<BblProfileEntry>,
    process_name: Option<String>,
    filament_name: Option<String>,
    machine_name: Option<String>,
    filament_slots: Vec<FilamentSlot>,
    active_filament: usize,
    user_preset_name: String,
    filament_page: FilamentPage,
    inventory: Inventory,
    catalog: CatalogIndex,
    catalog_query: String,
    show_bbl_presets: bool,
    show_archived: bool,
    spool_search: String,
    selected_spool: Option<usize>,
    draft_spool: FilamentSpool,
    draft_location: String,
    draft_archived: bool,
    draft_use: String,
    draft_measure: String,
    selected_object: usize,
    selected_volume: usize,
    drag_last_bed: Option<(f32, f32)>,
    drag_last_ndc: Option<(f32, f32)>,
    drag_axis: Option<elysian_gpu::GizmoAxis>,
    machine: MachineState,
    ams: AmsState,
    hms_lines: Vec<String>,
    live_monitor: bool,
    monitor_fetching: bool,
    camera_live: bool,
    stop_confirm: bool,
    slice_all_next: Option<usize>,
    send_via: SendVia,
    cloud_session: CloudSession,
    cloud_user: String,
    cloud_region: String,
    has_bearer: bool,
    imported_printers: Vec<StudioPrinter>,
    cloud_devices: Vec<CloudDevice>,
    selected_device: Option<String>,
    login_account: String,
    login_password: String,
    login_code: String,
    chamber_handle: Option<iced::widget::image::Handle>,
    chamber_width: u32,
    chamber_height: u32,
    camera_note: String,
    camera_fps: f32,
    camera_frame_count: u64,
    camera_fps_window_start: Option<Instant>,
    camera_fps_window_frames: u32,
    camera_active_transport: Option<elysian_protocol::CameraTransport>,
    camera_fec_recovered: usize,
    camera_fec_lost: usize,
    camera_frames_dropped: usize,
    camera_generation: u64,
    control_bed: String,
    control_nozzle: String,
    control_fan: u8,
    project_opts: ProjectFileOpts,
    coord_space: CoordSpace,
    uniform_scale: bool,
    rotate_open_deg: glam::Vec3,
    pos_edit: [String; 3],
    rot_rel_edit: [String; 3],
    rot_abs_edit: [String; 3],
    scale_pct_edit: [String; 3],
    size_edit: [String; 3],
    quality_tab: ProcessTab,
    process_search: String,
    process_objects: bool,
    fps: f32,
    toasts: Vec<String>,
    slice_menu_open: bool,
    print_menu_open: bool,
    file_menu_open: bool,
    edit_menu_open: bool,
    view_menu_open: bool,
    help_menu_open: bool,
    show_shortcuts_modal: bool,
    show_about_modal: bool,
    context_menu: Option<ContextMenuState>,
    calibration_confirm: Option<(u32, &'static str)>,
    clipboard_object: Option<elysian_model::ModelObject>,
    calibration_layer_gcode: Option<String>,
    slice_all: bool,
    /// Session-only CUDA kernel for live slicing; `None` is the default
    /// backend. Never persisted to prefs, print profiles, or 3MF.
    slice_cuda: Option<CudaKernel>,
    print_export: bool,
    export_scope: ExportPlatesScope,
    recent_models: Vec<PathBuf>,
    recent_thumbs: HashMap<(PathBuf, u64), iced::widget::image::Handle>,
    project_file: Option<PathBuf>,
    dry_ams: Option<u8>,
    dry_temp: String,
    dry_hours: String,
    dry_rotate: bool,
    rack_pending: Option<RackPending>,
    sidebar_collapsed: bool,
    printer_open: bool,
    filament_open: bool,
    process_open: bool,
    pub(crate) prefs_state: prefs::PrefsState,
    pub(crate) preview_pane: preview_pane::PreviewPaneState,
    pub(crate) print_modal: print_modal::PrintModalState,
    pub(crate) device_ext: device_ext::DeviceExtState,
    pub(crate) prepare_ext: prepare_ext::PrepareExtState,
    pub(crate) project_meta: ProjectMeta,
    pub(crate) calibration: CalibrationState,
    slice_gen: u64,
    slice_dirty_gen: u64,
    plate_dirty_gens: HashMap<usize, u64>,
    slice_cancel: Option<Arc<AtomicBool>>,
    pub(crate) slice_progress: Option<SliceProgressUi>,
    pub(crate) plate_slice_cache: HashMap<usize, CachedPlateSlice>,
    gui_test_mode: bool,
}

/// Target plate scope for `.gcode.3mf` export actions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExportPlatesScope {
    /// Export only the currently active plate.
    CurrentPlate,
    /// Export every fresh sliced plate in the project cache.
    AllSlicedPlates,
}

#[allow(private_interfaces)]
#[derive(Debug, Clone)]
pub enum Message {
    Viewport(ViewportEvent),
    Workspace(Workspace),
    OpenModel,
    ImportModel,
    NewProject,
    SaveProject,
    SaveProjectAs,
    ToggleFileMenu,
    ToggleEditMenu,
    ToggleViewMenu,
    ToggleHelpMenu,
    AccountPillClick,
    ShowShortcutsModal(bool),
    ShowAboutModal(bool),
    CloseContextMenu,
    ContextMenuAction(ContextAction),
    CopySelected,
    PasteSelected,
    SelectAllObjects,
    CenterSelected,
    CameraBottom,
    ExportGcode3mf,
    ExportAllPlatesGcode3mf,
    ExportStl,
    ExportStlPicked(Option<PathBuf>),
    ExportGcode,
    ExportGcodePicked(Option<PathBuf>),
    ImportPicked(Option<PathBuf>),
    FileDropped(PathBuf),
    ProjectPicked(Option<PathBuf>),
    ProjectSaved(Result<PathBuf, String>),
    OpenRecent(PathBuf),
    MeshPicked(Option<PathBuf>),
    LoadProgress {
        gen: u64,
        label: String,
        fraction: f32,
    },
    ModelLoaded(Result<Box<LoadedModel>, String>),
    Slice,
    ToggleSliceMenu,
    SliceAll(bool),
    SliceCuda(Option<CudaKernel>),
    TogglePrintMenu,
    PrintExport(bool),
    Sliced(Result<Box<SliceOutcome>, String>),
    ResetCamera,
    CameraView(CameraView),
    CollapseSidebar,
    ExtractKeys,
    KeysExtracted(Result<ExtractUi, String>),
    Discover,
    Discovered(Result<Vec<elysian_protocol::DiscoveredPrinter>, String>),
    Host(String),
    AccessCode(String),
    Serial(String),
    Send,
    Sent(Result<(), String>),
    ExportPicked(Option<PathBuf>),
    Chamber,
    CameraPlay,
    CameraStop,
    CameraReconnect,
    CameraLan(Result<Vec<elysian_protocol::DiscoveredPrinter>, String>),
    ChamberShot(Result<ChamberResult, String>),
    WallLoops(u32),
    Infill(f64),
    LayerHeight(f64),
    NozzleTemp(f64),
    Plate(usize),
    PreviewLayer(u32),
    HideInfill(bool),
    HideSupport(bool),
    Realistic(bool),
    ByObject(bool),
    PaintSupport,
    PaintSeam,
    PaintFuzzy,
    PaintClear,
    PaintBlocker(bool),
    BrushRadius(f32),
    ShowAxes(bool),
    MeshletsReady {
        gen: u64,
        meshlets: Vec<Vec<Meshlet>>,
    },
    DisplayPacked {
        gen: u64,
        shaded: Box<ShadedSolids>,
    },
    PreviewMove(u32),
    EnableSupport(bool),
    RefreshStatus,
    Status(Result<Box<MonitorSnapshot>, String>),
    Pause,
    Resume,
    Stop,
    StopConfirm,
    StopCancel,
    PrintControl(Result<String, String>),
    LiveMonitor(bool),
    SendVia(SendVia),
    ImportStudio,
    StudioImported(Result<Box<StudioImportUi>, String>),
    RefreshDevices,
    DevicesLoaded(Result<Vec<CloudDevice>, String>),
    PickDevice(String),
    LoginAccount(String),
    LoginPassword(String),
    LoginCode(String),
    CloudLogin,
    CloudOAuth,
    CloudLogged(Result<String, String>),
    PrintSpeed(u8),
    ChamberLight(bool),
    BedSet(String),
    NozzleSet(String),
    FanSet(f64),
    SendBed,
    SendNozzle,
    SendFan,
    AmsLoad {
        ams_id: u8,
        slot_id: u8,
    },
    AmsUnload {
        ams_id: u8,
    },
    AmsDryToggle(u8),
    AmsDryTemp(String),
    AmsDryHours(String),
    AmsDryRotate(bool),
    AmsDryStart(u8),
    AmsDryStop(u8),
    RackMove(u8),
    RackReadAll,
    RackConfirmAll,
    RackWarnConfirm,
    RackWarnCancel,
    HmsResume,
    HmsIgnore,
    ProjectBedLevel(bool),
    ProjectFlowCali(bool),
    ProjectVibrationCali(bool),
    ProjectLayerInspect(bool),
    ProjectTimelapse(bool),
    ProcessProfile(String),
    AddFilamentSlot,
    RemoveFilamentSlot,
    SelectFilamentSlot(usize),
    FilamentSlotPreset {
        slot: usize,
        label: String,
    },
    FilamentSlotColour {
        slot: usize,
        colour: String,
    },
    CycleFilamentColour(usize),
    UserPresetName(String),
    SaveUserPreset,
    DeleteUserPreset,
    MachineProfile(String),
    SelectObject(usize),
    SelectVolume(usize),
    HideVolume(bool),
    CycleAmsMap(usize),
    RefreshHms,
    HmsCatalog(Result<String, String>),
    Calibration,
    SyncAms,
    FilamentPage(FilamentPage),
    FilamentMapMode(FilamentMapMode),
    AssignSlotExtruder {
        slot: usize,
        extruder: i32,
    },
    ParamSoluble(bool),
    ParamSupport(bool),
    ParamPaEnable(bool),
    ParamPa(f64),
    ParamRangeLow(f64),
    ParamCost(f64),
    ParamNotes(String),
    ParamAdaptiveVol(bool),
    ParamPrime(f64),
    ParamFlushTemp(f64),
    ParamFlushTempFast(f64),
    ParamFlushVol(f64),
    ParamRammingVol(f64),
    ParamRammingTravel(f64),
    ParamPrecool(f64),
    ParamPrintable(bool),
    ParamStartGcode(String),
    ParamEndGcode(String),
    ParamRetract(f64),
    ParamWipe(bool),
    ParamLongEc(bool),
    CoolingFanMin(f64),
    CoolingFanMax(f64),
    CoolingSlowdown(f64),
    CatalogQuery(String),
    CatalogAdd(String),
    ShowBblPresets(bool),
    ShowArchived(bool),
    SpoolLocation(String),
    SpoolArchived(bool),
    SpoolUseGrams(String),
    SpoolMeasureGross(String),
    ApplySpoolUse,
    ApplySpoolMeasure,
    InventorySearch(String),
    InventoryNew,
    InventorySelect(usize),
    InventorySave,
    InventoryDelete,
    InventoryPull,
    InventoryPush,
    InventoryPulled(Result<Vec<FilamentSpool>, String>),
    InventoryPushed(Result<String, String>),
    BindSpoolToSlot,
    SpoolBrand(String),
    SpoolMaterial(String),
    SpoolSeries(String),
    SpoolColor(String),
    SpoolFilamentId(String),
    SpoolNote(String),
    PlaterTool(PlaterTool),
    Arrange,
    AutoOrient,
    Mirror(u8),
    Rotate90,
    CoordSpace(CoordSpace),
    UniformScale(bool),
    XformDraft {
        field: XformField,
        text: String,
    },
    XformCommit(XformField),
    DropToBed,
    ResetRotation,
    ResetScale,
    ProcessTab(ProcessTab),
    ProcessSearch(String),
    ProcessObjects(bool),
    Seam(SeamPosition),
    SeamAway(bool),
    ScarfConditional(bool),
    ScarfEntireLoop(bool),
    ScarfInnerWalls(bool),
    OverrideScarf(bool),
    FirstLayerHeight(f64),
    PreciseOuterWall(bool),
    OnlyOneWallFirst(bool),
    OnlyOneWallTop(bool),
    PlatePrev,
    PlateNext,
    Toast(String),
    TogglePrinterSection,
    ToggleFilamentSection,
    ToggleProcessSection,
    Prefs(prefs::PrefsMsg),
    Preview(preview_pane::PreviewMsg),
    PrintModal(print_modal::PrintModalMsg),
    DeviceExt(device_ext::DeviceExtMsg),
    PrepareExt(prepare_ext::PrepareExtMsg),
    Project(ProjectMsg),
    CalibrationTool(CalibrationMsg),
    KeyShortcut(KeyAction),
    SliceAllNow,
    CancelSlice,
    SliceProgress {
        gen: u64,
        title: String,
        label: String,
        fraction: f32,
    },
    SliceBatchDone {
        gen: u64,
        result: Result<Vec<PlateSliceOutput>, String>,
    },
    ExportFinished(Result<PathBuf, String>),
}

impl From<ViewportEvent> for Message {
    fn from(event: ViewportEvent) -> Self {
        Message::Viewport(event)
    }
}

#[derive(Debug, Clone)]
struct MonitorSnapshot {
    line: String,
    machine: MachineState,
    ams: AmsState,
    hms_lines: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum SendVia {
    #[default]
    LanFtps,
    CloudUpload,
}

impl SendVia {
    fn label(self) -> &'static str {
        match self {
            SendVia::LanFtps => "LAN FTPS",
            SendVia::CloudUpload => "Cloud upload",
        }
    }
}

impl std::fmt::Display for SendVia {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.label())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Workspace {
    Home,
    #[default]
    Prepare,
    Preview,
    Device,
    Project,
    Calibration,
    Filament,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ProcessTab {
    #[default]
    Quality,
    Strength,
    Speed,
    Support,
    Others,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FilamentSource {
    System,
    User,
    Studio,
    Catalog,
    Inventory,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct FilamentSlotOverrides {
    pub diameter_mm: f64,
    pub density_g_cm3: f64,
    pub cost_per_kg: f64,
    pub temperature_c: u16,
    pub bed_temp_c: u16,
    pub flow_ratio: f64,
    pub enable_pressure_advance: bool,
    pub pressure_advance: f64,
    pub prime_volume: f64,
    pub retraction_length_mm: f64,
    pub wipe: bool,
    pub fan_min_speed: u32,
    pub fan_max_speed: u32,
    pub slow_down_layer_time_s: f64,
    pub filament_notes: String,
}

impl FilamentSlotOverrides {
    fn capture_from(settings: &SliceSettings) -> Self {
        Self {
            diameter_mm: settings.filament_diameter_mm,
            density_g_cm3: settings.filament_density_g_cm3,
            cost_per_kg: settings.filament_cost,
            temperature_c: settings.temperature_c,
            bed_temp_c: settings.bed_temperature_c,
            flow_ratio: settings.flow_ratio,
            enable_pressure_advance: settings.enable_pressure_advance,
            pressure_advance: settings.pressure_advance,
            prime_volume: settings.filament_prime_volume,
            retraction_length_mm: settings.retraction_length_mm,
            wipe: settings.wipe,
            fan_min_speed: settings.fan_min_speed,
            fan_max_speed: settings.fan_max_speed,
            slow_down_layer_time_s: settings.slow_down_layer_time_s,
            filament_notes: settings.filament_notes.clone(),
        }
    }

    fn apply_to(&self, settings: &mut SliceSettings) {
        if self.diameter_mm > 0.0 {
            settings.filament_diameter_mm = self.diameter_mm;
        }
        if self.density_g_cm3 > 0.0 {
            settings.filament_density_g_cm3 = self.density_g_cm3;
        }
        if self.cost_per_kg > 0.0 {
            settings.filament_cost = self.cost_per_kg;
        }
        if self.temperature_c > 0 {
            settings.temperature_c = self.temperature_c;
        }
        if self.bed_temp_c > 0 {
            settings.bed_temperature_c = self.bed_temp_c;
        }
        if self.flow_ratio > 0.0 {
            settings.flow_ratio = self.flow_ratio;
        }
        settings.enable_pressure_advance = self.enable_pressure_advance;
        settings.pressure_advance = self.pressure_advance;
        settings.filament_prime_volume = self.prime_volume;
        settings.retraction_length_mm = self.retraction_length_mm;
        settings.wipe = self.wipe;
        settings.fan_min_speed = self.fan_min_speed;
        settings.fan_max_speed = self.fan_max_speed;
        settings.slow_down_layer_time_s = self.slow_down_layer_time_s;
        settings.filament_notes = self.filament_notes.clone();
    }
}

#[derive(Debug, Clone)]
pub(crate) struct FilamentSlot {
    name: String,
    colour: String,
    source: FilamentSource,
    filament_id: String,
    filament_type: String,
    is_support: bool,
    ams_id: Option<u8>,
    slot_id: Option<u8>,
    external_id: String,
    spool_id: String,
    overrides: Option<FilamentSlotOverrides>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct ContextMenuState {
    pub x: f32,
    pub y: f32,
    pub hit_object: Option<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContextAction {
    Clone,
    Delete,
    Split,
    Center,
    LayOnFace,
    Cut,
    AddModifier,
    AddNegative,
    Arrange,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum FilamentPage {
    #[default]
    Filament,
    Cooling,
    Overrides,
    Advanced,
    Notes,
    Multi,
}

impl FilamentPage {
    fn label(self) -> &'static str {
        match self {
            Self::Filament => "Filament",
            Self::Cooling => "Cooling",
            Self::Overrides => "Overrides",
            Self::Advanced => "Advanced",
            Self::Notes => "Notes",
            Self::Multi => "Multi",
        }
    }
}

impl std::fmt::Display for FilamentPage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.label())
    }
}

#[derive(Debug, Clone)]
struct ExtractUi {
    can_sign: bool,
    note: String,
}

#[derive(Debug, Clone)]
struct LoadedModel {
    label: String,
    path: PathBuf,
    model: Model,
    apply_settings: bool,
    append: bool,
    meta: Option<ProjectMeta3mf>,
    filament_slots: Vec<ProjectFilamentSlot>,
    load_ms: u128,
    shaded: ShadedSolids,
    object_aabbs: Vec<elysian_geom::Aabb3>,
}

#[derive(Debug, Clone)]
struct LoadProgress {
    label: String,
    fraction: f32,
}

#[derive(Clone)]
struct LoadJob {
    gen: u64,
    path: PathBuf,
    apply_settings: bool,
    append: bool,
    bed: elysian_config::BedShape,
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
enum SliceOutcome {
    Single {
        result: elysian_slicer::SliceResult,
        backend: String,
        settings: SliceSettings,
    },
    Objects {
        results: Vec<elysian_slicer::SliceResult>,
        settings: SliceSettings,
    },
}

#[allow(dead_code)]
struct SliceJob {
    settings: SliceSettings,
    mesh: elysian_geom::TriangleMesh,
    volumes: Option<Vec<elysian_model::ModelVolume>>,
    objects: Option<Vec<Vec<elysian_model::ModelVolume>>>,
}

#[derive(Debug, Clone)]
pub(crate) struct CachedPlateSlice {
    pub dirty_gen: u64,
    pub gcode: String,
    pub estimated_seconds: Option<f64>,
    pub toolpaths: ToolpathBuffer,
    pub status: String,
}

#[derive(Debug, Clone)]
pub(crate) struct SliceProgressUi {
    pub title: String,
    pub label: String,
    pub fraction: f32,
}

#[derive(Clone)]
struct PlateSliceInput {
    plate: usize,
    dirty_gen: u64,
    mesh: elysian_geom::TriangleMesh,
    volumes: Option<Vec<elysian_model::ModelVolume>>,
    objects: Option<Vec<Vec<elysian_model::ModelVolume>>>,
}

#[derive(Debug, Clone)]
pub struct PlateSliceOutput {
    pub plate: usize,
    pub dirty_gen: u64,
    pub gcode: String,
    pub estimated_seconds: Option<f64>,
    pub toolpaths: ToolpathBuffer,
    pub status: String,
}

#[derive(Clone)]
struct AsyncSliceJob {
    gen: u64,
    settings: SliceSettings,
    filaments: Vec<FilamentMeta>,
    plates: Vec<PlateSliceInput>,
    layer_height_profile: Option<LayerHeightProfile>,
    slice_threads: usize,
    layer_change_gcode: Option<String>,
    cuda: Option<CudaKernel>,
    cancel: Arc<AtomicBool>,
}

#[derive(Debug, Clone)]
pub(crate) struct ProjectMeta {
    pub title: String,
    pub author: String,
    pub description: String,
    pub license: String,
    pub notes: String,
}

impl Default for ProjectMeta {
    fn default() -> Self {
        Self {
            title: "Untitled Project".into(),
            author: String::new(),
            description: String::new(),
            license: "CC BY 4.0".into(),
            notes: String::new(),
        }
    }
}

#[derive(Debug, Clone)]
pub enum ProjectMsg {
    Title(String),
    Author(String),
    Description(String),
    License(String),
    Notes(String),
    OpenPlatePrepare(usize),
    OpenPlatePreview(usize),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CalibrationKind {
    FlowDynamics,
    FlowRatePass1,
    FlowRatePass2,
    MaxVolumetric,
    TempTower,
    Retraction,
}

impl CalibrationKind {
    pub const ALL: &'static [Self] = &[
        Self::FlowDynamics,
        Self::FlowRatePass1,
        Self::FlowRatePass2,
        Self::MaxVolumetric,
        Self::TempTower,
        Self::Retraction,
    ];

    pub fn short_label(self) -> &'static str {
        match self {
            Self::FlowDynamics => "Flow Dynamics (PA)",
            Self::FlowRatePass1 => "Flow Rate 1",
            Self::FlowRatePass2 => "Flow Rate 2",
            Self::MaxVolumetric => "Max Volumetric",
            Self::TempTower => "Temp Tower",
            Self::Retraction => "Retraction",
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct CalibrationState {
    pub active_kind: CalibrationKind,
    pub pa_start: String,
    pub pa_end: String,
    pub pa_step: String,
    pub flow_ratio: String,
    pub vol_start: String,
    pub vol_end: String,
    pub vol_step: String,
    pub temp_start: String,
    pub temp_end: String,
    pub temp_step: String,
    pub retract_start: String,
    pub retract_end: String,
    pub retract_step: String,
    pub status_note: String,
}

impl Default for CalibrationState {
    fn default() -> Self {
        Self {
            active_kind: CalibrationKind::FlowDynamics,
            pa_start: "0.00".into(),
            pa_end: "0.08".into(),
            pa_step: "0.005".into(),
            flow_ratio: "0.98".into(),
            vol_start: "5".into(),
            vol_end: "25".into(),
            vol_step: "1.0".into(),
            temp_start: "230".into(),
            temp_end: "190".into(),
            temp_step: "5".into(),
            retract_start: "0.2".into(),
            retract_end: "2.0".into(),
            retract_step: "0.2".into(),
            status_note: "Select a calibration test or run an on-device printer routine.".into(),
        }
    }
}

#[derive(Debug, Clone)]
pub enum CalibrationMsg {
    SelectKind(CalibrationKind),
    PaStart(String),
    PaEnd(String),
    PaStep(String),
    FlowRatio(String),
    VolStart(String),
    VolEnd(String),
    VolStep(String),
    TempStart(String),
    TempEnd(String),
    TempStep(String),
    RetractStart(String),
    RetractEnd(String),
    RetractStep(String),
    GeneratePlate,
    RequestPrinterCalibration { bitmask: u32, label: &'static str },
    ConfirmPrinterCalibration,
    CancelPrinterCalibration,
    RunPrinterCalibration(u32),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyAction {
    ToolMove,
    ToolRotate,
    ToolScale,
    LayOnFace,
    ToolCut,
    ToolPaint,
    ToolSupportPaint,
    ToolSeamPaint,
    ToolMeasure,
    Arrange,
    Copy,
    Paste,
    SelectAll,
    DeleteSelected,
    Undo,
    Redo,
    CameraPreset(CameraView),
    CameraBottom,
    StepLayer(i32),
    StepMove(i32),
    TogglePlayback,
    Escape,
}

#[derive(Debug, Clone)]
enum ChamberResult {
    Jpeg {
        bytes: usize,
        width: u32,
        height: u32,
        rgba: Vec<u8>,
        stats: elysian_protocol::CameraFrameStats,
    },
    Rtsps {
        detail: String,
    },
}

impl ChamberResult {
    fn from_frame(bytes: usize, frame: elysian_device::Frame) -> Self {
        Self::from_frame_with_stats(bytes, frame, elysian_protocol::CameraFrameStats::default())
    }

    fn from_frame_with_stats(
        bytes: usize,
        frame: elysian_device::Frame,
        stats: elysian_protocol::CameraFrameStats,
    ) -> Self {
        Self::Jpeg {
            bytes,
            width: frame.width,
            height: frame.height,
            rgba: frame.rgba,
            stats,
        }
    }
}

#[derive(Debug, Clone)]
struct StudioImportUi {
    user_id: String,
    region: String,
    has_token: bool,
    printers: Vec<StudioPrinter>,
    default_serial: String,
    status: String,
    discovered: Vec<elysian_protocol::DiscoveredPrinter>,
}

impl App {
    pub fn new(adapter: String) -> Self {
        Self::new_internal(adapter, true)
    }

    fn new_internal(adapter: String, bootstrap_from_disk: bool) -> Self {
        let settings = default_slice_settings();
        let bed = settings.bed_shape();
        let mut scene = ViewportScene::with_cube_on_bed(adapter.clone(), bed.orbit_mm());
        scene.set_bed_shape(bed.clone());
        let mut model = Model::from_mesh("cube", elysian_geom::TriangleMesh::cube(20.0));
        model.place_on_bed_if_needed(&bed);
        if let Some(mesh) = model.mesh_for_plate(0) {
            scene.set_mesh(mesh);
        }
        scene.pack_gpu();
        let (discovered_processes, discovered_filaments, discovered_machines, studio_filaments) =
            if bootstrap_from_disk {
                let discovered = discover_studio_presets();
                (
                    discovered.processes,
                    discovered.filaments,
                    discovered.machines,
                    list_studio_user_filaments(),
                )
            } else {
                (Vec::new(), Vec::new(), Vec::new(), Vec::new())
            };
        let mut app = Self {
            adapter,
            scene,
            workspace: Workspace::Prepare,
            busy: false,
            status: format!("20mm cube on {:.0}×{:.0} mm bed", bed.width(), bed.height()),
            host: String::new(),
            access_code: String::new(),
            serial: String::new(),
            last_gcode: None,
            estimated_seconds: None,
            settings,
            model: Some(Arc::new(model)),
            plate: 0,
            by_object: false,
            paint_kind: None,
            paint_blocker: false,
            brush_mm: 2.0,
            show_axes: true,
            gizmo_hover: false,
            meshlet_gen: 0,
            load_gen: 0,
            load_progress: None,
            object_aabbs: Vec::new(),
            needs_display_pack: false,
            pack_inflight: false,
            pack_gen: 0,
            mqtt_status: String::new(),
            process_profiles: discovered_processes,
            filament_profiles: discovered_filaments,
            user_filaments: Vec::new(),
            studio_filaments,
            machine_profiles: discovered_machines,
            process_name: None,
            filament_name: None,
            machine_name: None,
            filament_slots: Vec::new(),
            active_filament: 0,
            user_preset_name: String::new(),
            filament_page: FilamentPage::Filament,
            inventory: Inventory::default(),
            catalog: CatalogIndex::default(),
            catalog_query: String::new(),
            show_bbl_presets: true,
            show_archived: false,
            spool_search: String::new(),
            selected_spool: None,
            draft_spool: FilamentSpool::default(),
            draft_location: String::new(),
            draft_archived: false,
            draft_use: String::new(),
            draft_measure: String::new(),
            selected_object: 0,
            selected_volume: 0,
            drag_last_bed: None,
            drag_last_ndc: None,
            drag_axis: None,
            machine: MachineState::default(),
            ams: AmsState::default(),
            hms_lines: Vec::new(),
            live_monitor: false,
            monitor_fetching: false,
            camera_live: false,
            stop_confirm: false,
            slice_all_next: None,
            send_via: SendVia::LanFtps,
            cloud_session: CloudSession::default(),
            cloud_user: String::new(),
            cloud_region: String::new(),
            has_bearer: false,
            imported_printers: Vec::new(),
            cloud_devices: Vec::new(),
            selected_device: None,
            login_account: String::new(),
            login_password: String::new(),
            login_code: String::new(),
            chamber_handle: None,
            chamber_width: 0,
            chamber_height: 0,
            camera_note: String::new(),
            camera_fps: 0.0,
            camera_frame_count: 0,
            camera_fps_window_start: None,
            camera_fps_window_frames: 0,
            camera_active_transport: None,
            camera_fec_recovered: 0,
            camera_fec_lost: 0,
            camera_frames_dropped: 0,
            camera_generation: 0,
            control_bed: String::new(),
            control_nozzle: String::new(),
            control_fan: 0,
            project_opts: ProjectFileOpts::default(),
            coord_space: CoordSpace::World,
            uniform_scale: true,
            rotate_open_deg: glam::Vec3::ZERO,
            pos_edit: std::array::from_fn(|_| "0.00".into()),
            rot_rel_edit: std::array::from_fn(|_| "0.00".into()),
            rot_abs_edit: std::array::from_fn(|_| "0.00".into()),
            scale_pct_edit: std::array::from_fn(|_| "100.00".into()),
            size_edit: std::array::from_fn(|_| "0.00".into()),
            quality_tab: ProcessTab::Quality,
            process_search: String::new(),
            process_objects: false,
            fps: 60.0,
            toasts: vec!["Tip: right-drag to orbit, scroll to zoom.".into()],
            slice_menu_open: false,
            print_menu_open: false,
            file_menu_open: false,
            edit_menu_open: false,
            view_menu_open: false,
            help_menu_open: false,
            show_shortcuts_modal: false,
            show_about_modal: false,
            context_menu: None,
            calibration_confirm: None,
            clipboard_object: None,
            calibration_layer_gcode: None,
            slice_all: false,
            slice_cuda: None,
            print_export: false,
            export_scope: ExportPlatesScope::CurrentPlate,
            recent_models: Vec::new(),
            recent_thumbs: HashMap::new(),
            project_file: None,
            dry_ams: None,
            dry_temp: "55".into(),
            dry_hours: "8".into(),
            dry_rotate: false,
            rack_pending: None,
            sidebar_collapsed: false,
            printer_open: true,
            filament_open: true,
            process_open: true,
            prefs_state: prefs::PrefsState::default(),
            preview_pane: preview_pane::PreviewPaneState::default(),
            print_modal: print_modal::PrintModalState::default(),
            device_ext: device_ext::DeviceExtState::new(),
            prepare_ext: prepare_ext::PrepareExtState::default(),
            project_meta: ProjectMeta::default(),
            calibration: CalibrationState::default(),
            slice_gen: 0,
            slice_dirty_gen: 1,
            plate_dirty_gens: HashMap::new(),
            slice_cancel: None,
            slice_progress: None,
            plate_slice_cache: HashMap::new(),
            gui_test_mode: !bootstrap_from_disk,
        };
        if bootstrap_from_disk {
            app.reload_user_filaments();
            app.catalog = load_default_catalog();
            app.inventory =
                load_inventory(elysian_protocol::default_config_dir()).unwrap_or_default();
            if let Some(first) = app.inventory.spools.first() {
                app.draft_spool = app.inventory.flatten(first);
                app.draft_location = first.location.clone();
                app.draft_archived = first.archived;
                app.selected_spool = Some(0);
            }
        }
        app.init_filament_slots();
        app.sync_keep_solid();
        app.scene.viewport_height = WINDOW_SIZE.height;
        if bootstrap_from_disk {
            app.load_ui_prefs();
            app.bootstrap_from_bambu_studio();
        }
        app.sync_solid_styles();
        app.sync_gizmo();
        app.fill_xform_edits();
        app.object_aabbs = app
            .model
            .as_deref()
            .and_then(|m| m.objects.first())
            .and_then(|o| o.mesh.aabb())
            .into_iter()
            .collect();
        if bootstrap_from_disk {
            app.load_account_from_disk();
            app.load_recents();
        }
        app
    }

    /// Construct a hermetic `App` bootstrapped from an explicit Bambu Studio
    /// directory fixture (e.g. a tempdir containing `BambuStudio.conf` and/or
    /// `system/BBL/`) without reading or mutating host `$HOME`.
    pub fn new_with_bootstrap_fixture(adapter: String, studio_dir: &std::path::Path) -> Self {
        let mut app = Self::new_internal(adapter, false);
        let discovered = discover_studio_presets_in(studio_dir);
        app.process_profiles = discovered.processes;
        app.filament_profiles = discovered.filaments;
        app.machine_profiles = discovered.machines;
        app.init_filament_slots();
        let boot = read_bambu_studio_bootstrap_from(&studio_dir.join("BambuStudio.conf"));
        app.apply_bambu_studio_bootstrap(boot);
        app.sync_solid_styles();
        app.sync_gizmo();
        app.sync_filament_map();
        app
    }

    fn bootstrap_from_bambu_studio(&mut self) {
        // Auto-import Bambu Studio credentials & LAN access codes on first run or when
        // config has a stale placeholder serial (e.g. `01H2C0000000001`).
        let _ = auto_import_if_needed(&elysian_protocol::default_config_dir());
        let boot = read_bambu_studio_bootstrap();
        self.apply_bambu_studio_bootstrap(boot);
    }

    fn apply_bambu_studio_bootstrap(&mut self, boot: Option<BambuStudioBootstrap>) {
        if let Some(boot) = boot {
            if let Some(machine) = boot.machine.as_deref().filter(|s| !s.trim().is_empty()) {
                if self.machine_profiles.iter().any(|p| p.name == machine) {
                    self.apply_named_profile(BblProfileKind::Machine, machine);
                } else {
                    self.machine_name = Some(machine.to_string());
                }
            }
            if let Some(process) = boot.process.as_deref().filter(|s| !s.trim().is_empty()) {
                if let Some(path) = self
                    .process_profiles
                    .iter()
                    .find(|p| p.name == process)
                    .map(|p| p.path.clone())
                {
                    if let Ok(mut s) = load_bbl_process(&path) {
                        if let Some(mname) = self.machine_name.as_deref() {
                            if let Some(mpath) = self
                                .machine_profiles
                                .iter()
                                .find(|p| p.name == mname)
                                .map(|p| p.path.clone())
                            {
                                let _ = overlay_bbl_profile(&mut s, &mpath);
                            }
                        }
                        self.settings = s;
                        self.process_name = Some(process.to_string());
                        self.apply_bed_from_settings();
                    }
                } else {
                    self.process_name = Some(process.to_string());
                }
            }
            if !boot.filaments.is_empty() {
                let mut slots = Vec::with_capacity(boot.filaments.len());
                for (i, fname) in boot.filaments.iter().enumerate() {
                    let colour = boot
                        .filament_colors
                        .get(i)
                        .filter(|c| !c.trim().is_empty())
                        .cloned()
                        .unwrap_or_else(|| "#FFFFFFFF".into());
                    let source = if self.studio_filaments.iter().any(|p| p.name == *fname) {
                        FilamentSource::Studio
                    } else if self.user_filaments.iter().any(|p| p.name == *fname) {
                        FilamentSource::User
                    } else {
                        FilamentSource::System
                    };
                    let mut slot = Self::empty_slot();
                    slot.name = fname.clone();
                    slot.colour = slot_colour_hex(&colour);
                    slot.source = source;
                    slot.filament_type = infer_material_from_name(fname);
                    slots.push(slot);
                }
                self.filament_slots = slots;
                self.active_filament = 0;
                self.select_filament_slot(0);
            }
            for recent in boot.recent_projects {
                if !self.recent_models.contains(&recent) {
                    self.recent_models.push(recent);
                }
            }
            self.recent_models.truncate(12);
        }

        // Ensure machine_name and process_name are populated with real profile names
        // rather than empty placeholders ("machine JSON" / "process JSON").
        if self.machine_name.is_none() {
            let preferred = self
                .machine_profiles
                .iter()
                .find(|p| p.name.contains("H2C") && p.name.contains("0.4"))
                .or_else(|| self.machine_profiles.first())
                .map(|p| p.name.clone())
                .unwrap_or_else(|| "Bambu Lab H2C 0.4 nozzle".into());
            if self.machine_profiles.iter().any(|p| p.name == preferred) {
                self.apply_named_profile(BblProfileKind::Machine, &preferred);
            } else {
                self.machine_name = Some(preferred);
            }
        }
        if self.process_name.is_none() {
            let preferred = self
                .process_profiles
                .iter()
                .find(|p| p.name.contains("0.20mm Standard") && p.name.contains("H2C"))
                .or_else(|| {
                    self.process_profiles
                        .iter()
                        .find(|p| p.name.contains("0.20mm Standard"))
                })
                .or_else(|| self.process_profiles.first())
                .map(|p| p.name.clone())
                .unwrap_or_else(|| "0.20mm Standard @BBL H2C".into());
            self.process_name = Some(preferred);
        }
    }

    pub fn new_for_gui_test() -> Self {
        let mut app = Self::new_internal("test-adapter".into(), false);
        app.settings = default_slice_settings();
        app.scene.set_bed_shape(app.settings.bed_shape());
        app.host.clear();
        app.access_code.clear();
        app.serial.clear();
        app.cloud_session = CloudSession::default();
        app.cloud_user.clear();
        app.cloud_region.clear();
        app.inventory = Inventory::default();
        app.filament_slots = vec![Self::empty_slot()];
        app.active_filament = 0;
        app.machine_name = None;
        app.process_name = None;
        app.process_search.clear();
        app.process_objects = false;
        app.quality_tab = ProcessTab::Quality;
        app.status = "20mm cube on bed".into();
        app.has_bearer = false;
        app.live_monitor = false;
        app.camera_live = false;
        app.selected_device = None;
        app.cloud_devices.clear();
        app.imported_printers.clear();
        app.stop_confirm = false;
        app.slice_all_next = None;
        app.recent_models.clear();
        app.recent_thumbs.clear();
        app.project_file = None;
        app.file_menu_open = false;
        app.edit_menu_open = false;
        app.view_menu_open = false;
        app.help_menu_open = false;
        app.slice_menu_open = false;
        app.print_menu_open = false;
        app.show_shortcuts_modal = false;
        app.show_about_modal = false;
        app.context_menu = None;
        app.calibration_confirm = None;
        app.clipboard_object = None;
        app.calibration_layer_gcode = None;
        app.dry_ams = None;
        app.rack_pending = None;
        app.show_axes = true;
        app.gizmo_hover = false;
        app.prefs_state = prefs::PrefsState::default();
        theme::set_active(app.prefs_state.prefs.appearance);
        app.scene.show_grid = app.prefs_state.prefs.show_grid;
        app.preview_pane = preview_pane::PreviewPaneState::default();
        app.print_modal = print_modal::PrintModalState::default();
        app.device_ext = device_ext::DeviceExtState::new();
        app.prepare_ext = prepare_ext::PrepareExtState::default();
        app.project_meta = ProjectMeta::default();
        app.calibration = CalibrationState::default();
        app.slice_progress = None;
        app.plate_slice_cache.clear();
        app.plate_dirty_gens.clear();
        app.sync_solid_styles();
        app.sync_gizmo();
        app.sync_filament_map();
        app
    }

    pub fn seed_print_modal_demo(&mut self) {
        self.seed_device_monitor();
        self.host = "192.168.1.165".into();
        self.access_code = "demo1234".into();
        self.serial = "31B00A492900001".into();
        self.machine.nozzle_rack.supported = true;
        self.machine_name = Some("Bambu Lab H2C 0.4 nozzle".into());
        self.settings.nozzle_diameters_mm = vec![0.4, 0.4];
        if self.last_gcode.is_none() {
            self.slice_cpu_blocking();
        }
        self.open_print_modal();
    }

    pub fn seed_project_demo(&mut self) {
        self.project_meta = ProjectMeta {
            title: "H2C Dual-Nozzle Calibration Assembly".into(),
            author: "Elysian Engineering".into(),
            description: "Multi-plate functional enclosure with PVA/PLA-S interface supports."
                .into(),
            license: "CC BY 4.0".into(),
            notes:
                "Use Textured PEI Plate at 55°C; Left (T0) PLA Basic Green, Right (T1) Support W."
                    .into(),
        };
        if let Some(model) = self.model.as_mut().map(Arc::make_mut) {
            if model.plates.len() < 2 {
                model.plates.push(elysian_model::PartPlate {
                    name: "Plate 2 — Lid".into(),
                    object_indices: vec![0],
                    locked: false,
                });
            }
        }
        if self.last_gcode.is_none() {
            self.slice_cpu_blocking();
        }
        self.workspace = Workspace::Project;
    }

    pub fn seed_calibration_demo(&mut self) {
        self.seed_device_monitor();
        self.host = "192.168.1.165".into();
        self.access_code = "demo1234".into();
        self.serial = "31B00A492900001".into();
        self.machine.nozzle_rack.supported = true;
        self.machine_name = Some("Bambu Lab H2C 0.4 nozzle".into());
        self.process_name = Some("0.20mm Standard @BBL H2C".into());
        self.calibration.status_note = "H2C LAN :8883 ready for calibration".into();
        self.workspace = Workspace::Calibration;
    }

    pub fn seed_prefs_demo(&mut self) {
        self.prefs_state = prefs::PrefsState::seeded_demo();
    }

    /// Seed consistent H2C 0.4 nozzle + 0.20mm Standard profile labels for UX screenshot demos.
    pub fn seed_h2c_profile_labels(&mut self) {
        self.machine_name = Some("Bambu Lab H2C 0.4 nozzle".into());
        self.process_name = Some("0.20mm Standard @BBL H2C".into());
    }

    pub fn seed_h2c_device_demo(&mut self, subtab: device_ext::DeviceSubTab) {
        let (machine, ams) = device_ext::DeviceExtState::seeded_h2c_machine_and_ams();
        self.machine = machine;
        self.ams = ams;
        self.device_ext = device_ext::DeviceExtState::seeded_h2c_demo();
        self.device_ext.set_subtab(subtab);
        let (handle, w, h, note) = device_ext::DeviceExtState::demo_camera_frame();
        self.chamber_handle = Some(handle);
        self.chamber_width = w;
        self.chamber_height = h;
        self.camera_note = note;
        self.camera_active_transport = Some(elysian_protocol::CameraTransport::TutkP2p);
        self.camera_fps = 30.0;
        self.camera_frame_count = 120;
        self.host = "192.168.1.165".into();
        self.serial = "31B00A492900001".into();
        self.machine.nozzle_rack.supported = true;
        self.machine_name = Some("Bambu Lab H2C 0.4 nozzle".into());
        self.process_name = Some("0.20mm Standard @BBL H2C".into());
        self.settings.nozzle_diameters_mm = vec![0.4, 0.4];
        self.cloud_devices = vec![
            CloudDevice {
                dev_id: "31B00A492900001".into(),
                name: "Bambu Lab H2C".into(),
                online: true,
                dev_name: "Bambu Lab H2C".into(),
                access_code: String::new(),
                dev_ver: "01.03.00.00".into(),
            },
            CloudDevice {
                dev_id: "00M09A351200002".into(),
                name: "Bambu Lab X1C".into(),
                online: false,
                dev_name: "Bambu Lab X1C".into(),
                access_code: String::new(),
                dev_ver: "01.08.02.00".into(),
            },
        ];
        self.selected_device = Some("31B00A492900001".into());
        self.workspace = Workspace::Device;
    }

    pub fn paint_overlay_count(&self) -> usize {
        self.scene.paint_overlay.len()
    }

    pub fn gizmo_visible(&self) -> bool {
        self.scene.gizmo.is_some()
    }

    pub fn show_axes(&self) -> bool {
        self.show_axes
    }

    /// Cube with support-paint blockers for overlay goldens / unit tests.
    pub fn seed_support_paint_cube(&mut self) {
        let mut model = Model::from_mesh("paint", elysian_geom::TriangleMesh::cube(20.0));
        model.place_on_bed_if_needed(&self.scene.bed);
        if let Some(vol) = model.objects.get_mut(0).and_then(|o| o.volumes.get_mut(0)) {
            let n = vol.mesh.indices.len();
            vol.triangle_support = vec![TrianglePaint::None; n];
            vol.triangle_support[0] = TrianglePaint::Blocker;
            vol.triangle_support[1] = TrianglePaint::Blocker;
        }
        self.model = Some(Arc::new(model));
        self.selected_object = 0;
        self.paint_kind = None;
        self.sync_scene_mesh();
    }

    pub fn seed_home_recents(&mut self, path: PathBuf) {
        self.recent_models = vec![path];
        self.refresh_recent_thumbs();
    }

    /// Tiny 3MF with `Metadata/plate_1.png` for Home recents goldens.
    pub fn write_recent_preview_3mf(path: &std::path::Path) -> Result<(), String> {
        let model = Model::from_mesh("preview_cube", elysian_geom::TriangleMesh::cube(20.0));
        let bytes = write_model_3mf_bytes_with_thumbnail(&model, Some(TINY_PNG))
            .map_err(|e| e.to_string())?;
        std::fs::write(path, bytes).map_err(|e| e.to_string())
    }

    /// Deterministic Device StatusPanel for headless goldens (no live MQTT).
    pub fn seed_device_monitor(&mut self) {
        self.has_bearer = false;
        self.host.clear();
        self.access_code.clear();
        self.live_monitor = false;
        self.camera_live = false;
        self.stop_confirm = false;
        self.machine = MachineState {
            online: true,
            gcode_state: "RUNNING".into(),
            gcode_file: "cube.gcode".into(),
            mc_percent: 42,
            layer_num: 48,
            total_layer_num: 120,
            mc_remaining_time_min: 73,
            nozzle_temp_c: 219.0,
            nozzle_target_c: 220.0,
            bed_temp_c: 59.0,
            bed_target_c: 60.0,
            chamber_temp_c: 32.0,
            wifi_signal: "-44dBm".into(),
            spd_lvl: 2,
            cooling_fan: 128,
            ..MachineState::default()
        };
        self.ams = AmsState {
            slot_count: 8,
            active_slot: Some(1),
            humidity: Some(2),
            unit_temp: Some(32.0),
            trays: vec![
                seed_tray(0, 0, "PLA", "00AE42FF", Some(80)),
                seed_tray(0, 1, "PLA", "FF0000FF", Some(55)),
                seed_tray(0, 2, "PETG", "2979FFFF", Some(30)),
                seed_tray(0, 3, "", "", None),
                seed_tray(1, 0, "PLA", "FFFFFFFF", Some(90)),
                seed_tray(1, 1, "ABS", "000000FF", Some(40)),
                seed_tray(1, 2, "TPU", "FF9800FF", Some(20)),
                seed_tray(1, 3, "PLA", "9C27B0FF", Some(10)),
            ],
            units: vec![
                AmsUnit {
                    id: 0,
                    humidity: Some(2),
                    humidity_percent: Some(28),
                    temp: Some(32.0),
                    dry_time_min: Some(90),
                    dry_status: 2,
                    ams_type: 3,
                    ..Default::default()
                },
                AmsUnit {
                    id: 1,
                    humidity: Some(4),
                    humidity_percent: Some(55),
                    temp: Some(27.0),
                    dry_time_min: None,
                    dry_status: 0,
                    ams_type: 3,
                    ..Default::default()
                },
            ],
            ..AmsState::default()
        };
        self.mqtt_status = "RUNNING · 42% · L48/120 · 73m · nozzle 219/220°C · bed 59/60°C · wifi -44dBm · spd 2 RH2".into();
        self.control_bed = "60".into();
        self.control_nozzle = "220".into();
        self.control_fan = 128;
        self.hms_lines.clear();
        self.camera_note.clear();
        self.chamber_handle = None;
        self.chamber_width = 0;
        self.chamber_height = 0;
    }

    /// Keep Preview chrome goldens from auto-reslicing (`drive` drops the slice Task).
    pub fn seed_preview_gcode_placeholder(&mut self) {
        if self.last_gcode.is_none() {
            self.last_gcode = Some("; unsliced".into());
        }
    }

    fn load_account_from_disk(&mut self) {
        let dir = elysian_protocol::default_config_dir();
        if let Ok(session) = load_cloud_session(&dir) {
            self.cloud_session = session.clone();
            self.cloud_user = session.user_id;
            self.cloud_region = session.region;
            self.has_bearer = !session.access_token.is_empty();
            if (self.serial.is_empty() || is_dummy_serial(&self.serial))
                && !session.serial.is_empty()
                && !is_dummy_serial(&session.serial)
            {
                self.serial = session.serial;
            }
        }
        let codes = load_lan_codes(&dir);
        self.imported_printers = codes
            .iter()
            .map(|(serial, access_code)| StudioPrinter {
                serial: serial.clone(),
                access_code: access_code.clone(),
            })
            .collect();
        // Auto-heal stale dummy serial (e.g. `01H2C0000000001`) to a real imported printer serial.
        if self.serial.is_empty() || is_dummy_serial(&self.serial) {
            if let Some(real) = self
                .imported_printers
                .iter()
                .find(|p| !p.serial.is_empty() && !is_dummy_serial(&p.serial))
            {
                self.serial = real.serial.clone();
            }
        }
        if self.access_code.is_empty() {
            if let Some(code) = codes.get(&self.serial) {
                self.access_code = code.clone();
            }
        }
        if !self.serial.is_empty() {
            let serial = self.serial.clone();
            self.apply_device(&serial);
        }
    }

    fn apply_studio_import(&mut self, imported: StudioImportUi) {
        self.imported_printers = imported.printers;
        self.load_account_from_disk();
        if self.serial.is_empty() || is_dummy_serial(&self.serial) {
            self.serial = imported.default_serial.clone();
        }
        let serial = self.serial.clone();
        self.apply_device(&serial);
        if self.host.is_empty() {
            if let Some(found) = imported
                .discovered
                .iter()
                .find(|p| p.dev_id == serial)
                .or_else(|| imported.discovered.first())
            {
                self.host = found.dev_ip.clone();
                if self.serial.is_empty() {
                    self.serial = found.dev_id.clone();
                    let serial = self.serial.clone();
                    self.apply_device(&serial);
                }
            }
        }
        self.cloud_user = if imported.user_id.is_empty() {
            self.cloud_user.clone()
        } else {
            imported.user_id
        };
        if !imported.region.is_empty() {
            self.cloud_region = imported.region;
        }
        self.has_bearer = imported.has_token || self.has_bearer;
        self.status = imported.status;
    }

    fn persist_bind_lan_codes(devices: &[CloudDevice]) {
        let dir = elysian_protocol::default_config_dir();
        let mut codes = load_lan_codes(&dir);
        let mut changed = false;
        for device in devices {
            if device.access_code.is_empty() {
                continue;
            }
            if codes.get(&device.dev_id) != Some(&device.access_code) {
                codes.insert(device.dev_id.clone(), device.access_code.clone());
                changed = true;
            }
        }
        if changed {
            let _ = save_lan_codes(&dir, &codes);
        }
    }

    fn apply_device(&mut self, serial: &str) {
        if serial.is_empty() {
            return;
        }
        let switched = !self.serial.is_empty() && self.serial != serial;
        if switched {
            // Switching printers MUST clear stale host, access code, telemetry, camera, and files.
            self.host.clear();
            self.access_code.clear();
            self.machine = MachineState::default();
            self.ams = AmsState::default();
            self.hms_lines.clear();
            self.mqtt_status.clear();
            self.chamber_handle = None;
            self.chamber_width = 0;
            self.chamber_height = 0;
            self.camera_note.clear();
            self.control_bed.clear();
            self.control_nozzle.clear();
            self.device_ext.on_printer_changed();
        }
        self.serial = serial.to_string();
        self.selected_device = Some(serial.to_string());
        if let Some(p) = self
            .imported_printers
            .iter()
            .find(|p| p.serial == serial && !p.access_code.is_empty())
        {
            self.access_code = p.access_code.clone();
        }
        if self.access_code.is_empty() {
            if let Some(dev) = self
                .cloud_devices
                .iter()
                .find(|d| d.dev_id == serial && !d.access_code.is_empty())
            {
                self.access_code = dev.access_code.clone();
            }
        }
        if self.access_code.is_empty() {
            if let Some(code) = load_lan_codes(elysian_protocol::default_config_dir()).get(serial) {
                self.access_code = code.clone();
            }
        }
        if self.cloud_session.serial != serial && !is_dummy_serial(serial) {
            self.cloud_session.serial = serial.to_string();
            if self.cloud_session.has_bearer() {
                let _ =
                    save_cloud_session(elysian_protocol::default_config_dir(), &self.cloud_session);
            }
        }
    }

    fn close_all_menus(&mut self) {
        self.file_menu_open = false;
        self.edit_menu_open = false;
        self.view_menu_open = false;
        self.help_menu_open = false;
        self.slice_menu_open = false;
        self.print_menu_open = false;
        self.context_menu = None;
    }

    pub fn subscription(&self) -> Subscription<Message> {
        let mut subs = vec![iced::event::listen_with(on_window_event)];
        if self.live_monitor {
            subs.push(
                self.device_ext
                    .session_subscription(
                        &self.host,
                        &self.access_code,
                        &self.serial,
                        self.has_bearer,
                    )
                    .map(Message::DeviceExt),
            );
        }
        if self.camera_live && self.camera_job_ready() {
            let job = self.camera_job();
            subs.push(Subscription::run_with(job, |job| {
                monitor::camera_frames(job.clone())
            }));
        }
        if self.workspace == Workspace::Preview && self.preview_pane.playing {
            subs.push(
                iced::time::every(std::time::Duration::from_millis(50))
                    .map(|_| Message::Preview(preview_pane::PreviewMsg::PlaybackTick)),
            );
        }
        Subscription::batch(subs)
    }

    pub fn update(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::Viewport(event) => match event {
                ViewportEvent::ContextMenu {
                    screen_pos,
                    hit_object,
                } => {
                    self.close_all_menus();
                    if let Some(obj_idx) = hit_object {
                        self.select_plate_object_by_solid(obj_idx);
                    }
                    self.context_menu = Some(ContextMenuState {
                        x: screen_pos.0,
                        y: screen_pos.1,
                        hit_object,
                    });
                }
                ViewportEvent::SelectObject { hit_object, .. } => {
                    self.context_menu = None;
                    if let Some(solid_idx) = hit_object {
                        self.select_plate_object_by_solid(solid_idx);
                    }
                }
                ViewportEvent::PaintStroke {
                    ndc_x,
                    ndc_y,
                    aspect,
                    phase,
                } => {
                    self.context_menu = None;
                    if phase == PaintStrokePhase::Start {
                        self.ext_paint_stroke_begin();
                    }
                    if self.prepare_ext.color_paint_active
                        || self.prepare_ext.is_support_seam_paint_active()
                    {
                        self.ext_paint_stroke(ndc_x, ndc_y, aspect);
                    } else if self.paint_kind.is_some() {
                        self.paint_pick(ndc_x, ndc_y, aspect);
                    }
                    self.mark_plate_dirty(self.plate);
                }
                other => {
                    if matches!(
                        other,
                        ViewportEvent::Click { .. } | ViewportEvent::DragStart { .. }
                    ) {
                        self.context_menu = None;
                    }
                    if matches!(other, ViewportEvent::DragEnd) {
                        self.mark_plate_dirty(self.plate);
                    }
                    self.handle_viewport(other);
                }
            },
            Message::Workspace(workspace) => {
                let left_device =
                    self.workspace == Workspace::Device && workspace != Workspace::Device;
                let entered_device =
                    workspace == Workspace::Device && self.workspace != Workspace::Device;
                let entered_filament =
                    workspace == Workspace::Filament && self.workspace != Workspace::Filament;
                let entered_preview =
                    workspace == Workspace::Preview && self.workspace != Workspace::Preview;
                if left_device {
                    self.device_ext.on_leave_device(&mut self.camera_live);
                }
                self.workspace = workspace;
                self.close_all_menus();
                self.sync_keep_solid();
                if entered_preview
                    && self.last_gcode.is_none()
                    && self.model.is_some()
                    && !self.busy
                {
                    if self.prefs_state.prefs.auto_slice {
                        return self.slice_current();
                    } else {
                        self.status =
                            "Click Slice plate to preview toolpaths (Auto-slice is off)".into();
                    }
                }
                if entered_device {
                    self.sync_active_plate_objects_to_device();
                    let live_task = self.start_live_sync();
                    let ctx = device_ext::DeviceContext {
                        host: &self.host,
                        access_code: &self.access_code,
                        serial: &self.serial,
                        cloud_region: &self.cloud_region,
                        cloud_user: &self.cloud_user,
                        has_bearer: self.has_bearer,
                        camera_live: self.camera_live,
                        machine: &self.machine,
                        ams: &self.ams,
                    };
                    let subtab_task = self
                        .device_ext
                        .auto_fetch_active_subtab(&ctx)
                        .map(Message::DeviceExt);
                    return Task::batch([live_task, subtab_task]);
                }
                if entered_filament {
                    let ctx = device_ext::DeviceContext {
                        host: &self.host,
                        access_code: &self.access_code,
                        serial: &self.serial,
                        cloud_region: &self.cloud_region,
                        cloud_user: &self.cloud_user,
                        has_bearer: self.has_bearer,
                        camera_live: self.camera_live,
                        machine: &self.machine,
                        ams: &self.ams,
                    };
                    return self
                        .device_ext
                        .auto_fetch_filament_v2(&ctx)
                        .map(Message::DeviceExt);
                }
            }
            Message::OpenModel => {
                if self.busy {
                    self.status = "busy…".into();
                    return Task::none();
                }
                self.close_all_menus();
                return Task::perform(pick_mesh_path(), Message::MeshPicked);
            }
            Message::ImportModel => {
                if self.busy {
                    self.status = "busy…".into();
                    return Task::none();
                }
                self.close_all_menus();
                return Task::perform(pick_import_path(), Message::ImportPicked);
            }
            Message::ImportPicked(None) => {}
            Message::ImportPicked(Some(path)) => {
                return self.begin_import_append(path);
            }
            Message::NewProject => {
                self.close_all_menus();
                return self.new_project();
            }
            Message::SaveProject => {
                self.close_all_menus();
                return self.save_project(false);
            }
            Message::SaveProjectAs => {
                self.close_all_menus();
                return self.save_project(true);
            }
            Message::ToggleFileMenu => {
                let next = !self.file_menu_open;
                self.close_all_menus();
                self.file_menu_open = next;
            }
            Message::ToggleEditMenu => {
                let next = !self.edit_menu_open;
                self.close_all_menus();
                self.edit_menu_open = next;
            }
            Message::ToggleViewMenu => {
                let next = !self.view_menu_open;
                self.close_all_menus();
                self.view_menu_open = next;
            }
            Message::ToggleHelpMenu => {
                let next = !self.help_menu_open;
                self.close_all_menus();
                self.help_menu_open = next;
            }
            Message::AccountPillClick => {
                self.close_all_menus();
                if self.workspace != Workspace::Device {
                    return self.update(Message::Workspace(Workspace::Device));
                }
            }
            Message::ShowShortcutsModal(open) => {
                self.close_all_menus();
                self.show_shortcuts_modal = open;
            }
            Message::ShowAboutModal(open) => {
                self.close_all_menus();
                self.show_about_modal = open;
            }
            Message::CloseContextMenu => {
                self.context_menu = None;
            }
            Message::ContextMenuAction(action) => {
                self.context_menu = None;
                return self.handle_context_action(action);
            }
            Message::CopySelected => {
                self.close_all_menus();
                self.copy_selected_object();
            }
            Message::PasteSelected => {
                self.close_all_menus();
                self.paste_clipboard_object();
            }
            Message::SelectAllObjects => {
                self.close_all_menus();
                self.process_objects = true;
                self.workspace = Workspace::Prepare;
                let count = self
                    .model
                    .as_ref()
                    .map(|m| m.plate_object_indices(self.plate).len())
                    .unwrap_or(0);
                self.push_toast(format!("{count} object(s) on {}", self.plate_label()));
            }
            Message::CenterSelected => {
                self.close_all_menus();
                self.center_selected_on_bed();
            }
            Message::CameraBottom => {
                self.close_all_menus();
                let (cx, cy) = self.scene.bed.center();
                self.scene.camera.target = glam::Vec3::new(cx, cy, 0.0);
                self.scene.camera.yaw = 0.0;
                self.scene.camera.pitch = -1.45;
                self.scene.camera.distance = self.scene.bed_mm * 1.45;
            }
            Message::ExportGcode3mf => {
                self.close_all_menus();
                if self
                    .build_sliced_3mf_for_scope(ExportPlatesScope::CurrentPlate)
                    .is_none()
                {
                    self.push_toast("Slice plate before exporting .gcode.3mf.".into());
                    return Task::none();
                }
                self.export_scope = ExportPlatesScope::CurrentPlate;
                return Task::perform(
                    pick_export_path(ExportPlatesScope::CurrentPlate),
                    Message::ExportPicked,
                );
            }
            Message::ExportAllPlatesGcode3mf => {
                self.close_all_menus();
                if self
                    .build_sliced_3mf_for_scope(ExportPlatesScope::AllSlicedPlates)
                    .is_none()
                {
                    self.push_toast("Slice at least one plate before exporting .gcode.3mf.".into());
                    return Task::none();
                }
                self.export_scope = ExportPlatesScope::AllSlicedPlates;
                return Task::perform(
                    pick_export_path(ExportPlatesScope::AllSlicedPlates),
                    Message::ExportPicked,
                );
            }
            Message::ExportStl => {
                self.close_all_menus();
                return Task::perform(pick_export_stl_path(), Message::ExportStlPicked);
            }
            Message::ExportStlPicked(None) => {}
            Message::ExportStlPicked(Some(path)) => {
                let mesh = self
                    .model
                    .as_ref()
                    .and_then(|m| m.mesh_for_plate(self.plate))
                    .unwrap_or_else(|| self.scene.mesh.clone());
                self.status = format!("exporting STL {}…", path.display());
                return offload(
                    move || {
                        write_stl(&path, &mesh).map_err(|e| e.to_string())?;
                        Ok(path)
                    },
                    Message::ExportFinished,
                );
            }
            Message::ExportGcode => {
                self.close_all_menus();
                if self.last_gcode.is_none() {
                    self.push_toast("Slice plate before exporting G-code.".into());
                    return Task::none();
                }
                return Task::perform(pick_export_gcode_path(), Message::ExportGcodePicked);
            }
            Message::ExportGcodePicked(None) => {}
            Message::ExportGcodePicked(Some(path)) => {
                let Some(gcode) = self.last_gcode.clone() else {
                    self.status = "slice before export".into();
                    return Task::none();
                };
                self.status = format!("exporting G-code {}…", path.display());
                return offload(
                    move || {
                        std::fs::write(&path, gcode.as_bytes()).map_err(|e| e.to_string())?;
                        Ok(path)
                    },
                    Message::ExportFinished,
                );
            }
            Message::FileDropped(path) => {
                if self.busy {
                    self.status = "busy…".into();
                    return Task::none();
                }
                let apply_settings = is_project_3mf(&path);
                return self.begin_open(path, apply_settings, "loading model…");
            }
            Message::ProjectPicked(None) => {}
            Message::ProjectPicked(Some(path)) => return self.write_project_to(path),
            Message::ProjectSaved(Ok(path)) => {
                self.busy = false;
                self.project_file = Some(path.clone());
                self.remember_recent(path.clone());
                self.status = format!("saved {}", path.display());
            }
            Message::ProjectSaved(Err(err)) => {
                self.busy = false;
                self.status = format!("save failed: {err}");
            }
            Message::OpenRecent(path) => {
                let apply_settings = is_project_3mf(&path);
                return self.begin_open(path, apply_settings, "loading model…");
            }
            Message::MeshPicked(None) => {}
            Message::MeshPicked(Some(path)) => {
                let apply_settings = is_project_3mf(&path);
                return self.begin_open(path, apply_settings, "loading model…");
            }
            Message::LoadProgress {
                gen,
                label,
                fraction,
            } => {
                if gen == self.load_gen {
                    self.status = label.clone();
                    self.load_progress = Some(LoadProgress { label, fraction });
                }
            }
            Message::ModelLoaded(result) => {
                self.busy = false;
                self.load_progress = None;
                match result {
                    Ok(loaded) => return self.apply_loaded_model(*loaded),
                    Err(err) => {
                        self.sync_scene_mesh();
                        self.status = format!("open failed: {err}");
                    }
                }
            }
            Message::ToggleSliceMenu => {
                let next = !self.slice_menu_open;
                self.close_all_menus();
                self.slice_menu_open = next;
            }
            Message::SliceAll(all) => {
                self.slice_all = all;
                self.slice_menu_open = false;
            }
            Message::SliceCuda(choice) => {
                self.slice_menu_open = false;
                if self.slice_cuda != choice {
                    self.set_slice_cuda(choice);
                }
            }
            Message::TogglePrintMenu => {
                let next = !self.print_menu_open;
                self.close_all_menus();
                self.print_menu_open = next;
            }
            Message::PrintExport(export) => {
                self.print_export = export;
                self.print_menu_open = false;
            }
            Message::Slice => {
                if self.slice_all {
                    return self.slice_all_plates();
                }
                self.slice_all_next = None;
                return self.slice_current();
            }
            Message::SliceAllNow => {
                return self.slice_all_plates();
            }
            Message::CancelSlice => {
                if let Some(cancel) = self.slice_cancel.take() {
                    cancel.store(true, Ordering::Relaxed);
                }
                self.slice_gen = self.slice_gen.wrapping_add(1);
                self.slice_progress = None;
                self.slice_all_next = None;
                self.busy = false;
                self.status = "slice cancelled".into();
                self.push_toast("Slice cancelled.".into());
            }
            Message::SliceProgress {
                gen,
                title,
                label,
                fraction,
            } => {
                if gen == self.slice_gen {
                    self.slice_progress = Some(SliceProgressUi {
                        title,
                        label: label.clone(),
                        fraction,
                    });
                    self.status = label;
                }
            }
            Message::SliceBatchDone { gen, result } => {
                if gen != self.slice_gen {
                    return Task::none();
                }
                self.busy = false;
                self.slice_progress = None;
                self.slice_cancel = None;
                self.slice_all_next = None;
                match result {
                    Ok(outputs) => {
                        let count = outputs.len();
                        for out in outputs {
                            self.plate_slice_cache.insert(
                                out.plate,
                                CachedPlateSlice {
                                    dirty_gen: out.dirty_gen,
                                    gcode: out.gcode,
                                    estimated_seconds: out.estimated_seconds,
                                    toolpaths: out.toolpaths,
                                    status: out.status,
                                },
                            );
                        }
                        if !self.apply_cached_plate_slice(self.plate) {
                            if let Some(&first_plate) = self.plate_slice_cache.keys().min() {
                                self.plate = first_plate;
                                self.sync_scene_mesh();
                                self.apply_cached_plate_slice(first_plate);
                            }
                        }
                        if count > 1 {
                            self.push_toast(match self.slice_cuda {
                                None => format!("Sliced {count} plates in parallel."),
                                Some(k) => format!("Sliced {count} plates ({}).", k.as_str()),
                            });
                        }
                        self.workspace = Workspace::Preview;
                        self.sync_keep_solid();
                    }
                    Err(err) => {
                        if err.contains("cancelled") {
                            self.status = "slice cancelled".into();
                        } else {
                            self.status = format!("slice failed: {err}");
                        }
                    }
                }
            }
            Message::Sliced(result) => {
                self.busy = false;
                match result {
                    Ok(outcome) => {
                        let _ = self.apply_slice_outcome(*outcome);
                        return self.continue_slice_all();
                    }
                    Err(err) => {
                        self.slice_all_next = None;
                        self.slice_all = false;
                        self.status = format!("slice failed: {err}");
                    }
                }
            }
            Message::ResetCamera => {
                let (cx, cy) = self.scene.bed.center();
                self.scene.camera = elysian_gpu::OrbitCamera::looking_at_center(
                    glam::Vec3::new(cx, cy, 0.0),
                    self.scene.bed_mm,
                );
            }
            Message::CameraView(view) => {
                self.close_all_menus();
                let (cx, cy) = self.scene.bed.center();
                self.scene
                    .camera
                    .apply_view(view, glam::Vec3::new(cx, cy, 0.0), self.scene.bed_mm);
            }
            Message::CollapseSidebar => {
                self.sidebar_collapsed = !self.sidebar_collapsed;
            }
            Message::ExtractKeys => {
                if !self.begin_work("extracting keys…") {
                    return Task::none();
                }
                return offload(
                    || {
                        elysian_protocol::extract_keys(elysian_protocol::ExtractKeysOpts::default())
                            .map(|report| ExtractUi {
                                can_sign: report.credentials.can_sign(),
                                note: report.notes.last().cloned().unwrap_or_default(),
                            })
                            .map_err(|err| err.to_string())
                    },
                    Message::KeysExtracted,
                );
            }
            Message::KeysExtracted(result) => {
                self.busy = false;
                match result {
                    Ok(report) => {
                        let dir = elysian_protocol::default_config_dir();
                        self.status = format!(
                            "keys → {} · sign={} · {}",
                            dir.display(),
                            if report.can_sign {
                                "ready"
                            } else {
                                "missing slicer_key.pem"
                            },
                            report.note
                        );
                    }
                    Err(err) => self.status = format!("extract failed: {err}"),
                }
            }
            Message::ImportStudio => {
                self.status = "Import Studio…".into();
                return Task::perform(
                    async {
                        std::thread::spawn(|| {
                            let imported = elysian_protocol::import_studio(None, None)
                                .map_err(|err| err.to_string())?;
                            let discovered =
                                elysian_protocol::discover(std::time::Duration::from_secs(3))
                                    .unwrap_or_default();
                            let status = imported
                                .status_lines()
                                .into_iter()
                                .take(8)
                                .collect::<Vec<_>>()
                                .join(" · ");
                            Ok(Box::new(StudioImportUi {
                                user_id: imported.user_id,
                                region: imported.region,
                                has_token: imported.has_token,
                                printers: imported.printers,
                                default_serial: imported.default_serial,
                                status,
                                discovered,
                            }))
                        })
                        .join()
                        .unwrap_or_else(|_| Err("import thread panicked".into()))
                    },
                    Message::StudioImported,
                );
            }
            Message::StudioImported(Ok(imported)) => {
                self.apply_studio_import(*imported);
                if self.workspace == Workspace::Device {
                    return self.start_live_sync();
                }
            }
            Message::StudioImported(Err(err)) => {
                self.status = format!("import failed: {err}");
            }
            Message::RefreshDevices => {
                self.status = "cloud bind list…".into();
                return Task::perform(
                    async {
                        std::thread::spawn(|| {
                            let dir = elysian_protocol::default_config_dir();
                            CloudApi::run_with_refresh(&dir, |api| api.list_devices())
                                .map_err(|err| err.to_string())
                        })
                        .join()
                        .unwrap_or_else(|_| Err("devices thread panicked".into()))
                    },
                    Message::DevicesLoaded,
                );
            }
            Message::DevicesLoaded(Ok(devices)) => {
                self.cloud_devices = devices;
                Self::persist_bind_lan_codes(&self.cloud_devices);
                let restored = self.restore_bound_printer();
                self.status = format!("{} cloud device(s)", self.cloud_devices.len());
                // Only start live MQTT/camera automatically when on the Device tab —
                // never spawn background camera streams while the user is on Prepare!
                if restored && self.workspace == Workspace::Device {
                    return self.start_live_sync();
                }
            }
            Message::DevicesLoaded(Err(err)) => {
                self.status = format!("devices: {err}");
            }
            Message::PickDevice(label) => {
                if let Some(dev) = self
                    .cloud_devices
                    .iter()
                    .find(|d| d.label() == label)
                    .cloned()
                {
                    self.apply_device(&dev.dev_id);
                    if self.workspace == Workspace::Device {
                        return self.start_live_sync();
                    }
                }
            }
            Message::LoginAccount(s) => self.login_account = s,
            Message::LoginPassword(s) => self.login_password = s,
            Message::LoginCode(s) => self.login_code = s,
            Message::CloudLogin => {
                let account = self.login_account.clone();
                let password = self.login_password.clone();
                let code = self.login_code.clone();
                let region = if self.cloud_region.is_empty() {
                    "us".into()
                } else {
                    self.cloud_region.clone()
                };
                self.status = "cloud login…".into();
                return Task::perform(
                    async move {
                        std::thread::spawn(move || {
                            let code_opt = if code.is_empty() { None } else { Some(code) };
                            let result =
                                CloudApi::login(&region, &account, &password, code_opt.as_deref())
                                    .map_err(|err| err.to_string())?;
                            match result {
                                LoginResult::NeedsCode { login_type } => {
                                    Err(format!("enter email code ({login_type})"))
                                }
                                LoginResult::Tokens {
                                    access_token,
                                    refresh_token,
                                    user_id,
                                } => {
                                    let dir = elysian_protocol::default_config_dir();
                                    let mut session = load_cloud_session(&dir).unwrap_or_default();
                                    session.region = region;
                                    session.access_token = access_token;
                                    if !refresh_token.is_empty() {
                                        session.refresh_token = refresh_token;
                                    }
                                    if !user_id.is_empty() {
                                        session.user_id = user_id;
                                    }
                                    save_cloud_session(&dir, &session)
                                        .map_err(|err| err.to_string())?;
                                    Ok("logged in (token stored, not shown)".into())
                                }
                            }
                        })
                        .join()
                        .unwrap_or_else(|_| Err("login thread panicked".into()))
                    },
                    Message::CloudLogged,
                );
            }
            Message::CloudOAuth => {
                let region = if self.cloud_region.is_empty() {
                    "us".into()
                } else {
                    self.cloud_region.clone()
                };
                self.status = "browser OAuth… sign in, then return here".into();
                return Task::perform(
                    async move {
                        std::thread::spawn(move || {
                            let result = elysian_protocol::oauth_login(
                                &region,
                                true,
                                std::time::Duration::from_secs(300),
                            )
                            .map_err(|err| err.to_string())?;
                            let dir = elysian_protocol::default_config_dir();
                            elysian_protocol::persist_login(&dir, &region, result)
                                .map_err(|err| err.to_string())?;
                            Ok("logged in via OAuth (token stored, not shown)".into())
                        })
                        .join()
                        .unwrap_or_else(|_| Err("oauth thread panicked".into()))
                    },
                    Message::CloudLogged,
                );
            }
            Message::CloudLogged(Ok(msg)) => {
                self.load_account_from_disk();
                self.login_password.clear();
                self.login_code.clear();
                self.status = msg;
                return Task::done(Message::RefreshDevices);
            }
            Message::CloudLogged(Err(err)) => self.status = format!("login: {err}"),
            Message::Discover => {
                self.status = "SSDP discover on UDP 2021…".into();
                return Task::perform(discover_lan_job(), Message::Discovered);
            }
            Message::Discovered(Ok(list)) if list.is_empty() => {
                self.status = "no printers on UDP 2021 (3s)".into();
            }
            Message::Discovered(Ok(list)) => {
                if let Some(first) = list.first().cloned() {
                    self.host = first.dev_ip.clone();
                    self.apply_device(&first.dev_id);
                }
                self.status = list
                    .iter()
                    .map(|p| format!("{} {}", p.dev_ip, p.dev_name))
                    .collect::<Vec<_>>()
                    .join(" · ");
                return self.start_live_sync();
            }
            Message::Discovered(Err(err)) => {
                self.status = format!("discover failed: {err}");
            }
            Message::Host(s) => {
                self.host = s;
                if self.can_monitor() && !self.live_monitor {
                    return self.start_live_sync();
                }
            }
            Message::AccessCode(s) => {
                self.access_code = s;
                if self.can_monitor() && !self.live_monitor {
                    return self.start_live_sync();
                }
            }
            Message::Serial(s) => self.serial = s,
            Message::Send => {
                if self.last_gcode.is_none() {
                    self.status = "slice before send".into();
                    return Task::none();
                }
                if self.print_export {
                    self.export_scope = ExportPlatesScope::CurrentPlate;
                    return Task::perform(
                        pick_export_path(ExportPlatesScope::CurrentPlate),
                        Message::ExportPicked,
                    );
                }
                self.open_print_modal();
                return Task::none();
            }
            Message::Sent(Ok(())) => {
                self.status = "print command sent".into();
                self.push_toast("Print job sent to printer.".into());
            }
            Message::Sent(Err(err)) => {
                self.status = format!("send failed: {err}");
            }
            Message::ExportPicked(None) => {}
            Message::ExportPicked(Some(path)) => {
                let Some(sliced_input) = self.build_sliced_3mf_for_scope(self.export_scope) else {
                    self.status = "slice before send".into();
                    return Task::none();
                };
                self.status = format!("exporting {}…", path.display());
                return offload(
                    move || {
                        let bytes = pack_sliced_3mf(&sliced_input).map_err(|e| e.to_string())?;
                        std::fs::write(&path, bytes).map_err(|e| e.to_string())?;
                        Ok(path)
                    },
                    Message::ExportFinished,
                );
            }
            Message::ExportFinished(Ok(path)) => {
                self.status = format!("exported {}", path.display());
                self.push_toast(format!(
                    "Exported {}",
                    path.file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("plate.gcode.3mf")
                ));
            }
            Message::ExportFinished(Err(err)) => {
                self.status = format!("export failed: {err}");
            }
            Message::Chamber => {
                if self.host.is_empty() || self.access_code.is_empty() {
                    self.status = "printer IP and LAN access code required".into();
                    return Task::none();
                }
                if self.camera_live {
                    self.status = "live camera already running".into();
                    return Task::none();
                }
                let host = self.host.clone();
                let code = self.access_code.clone();
                self.status = format!("chamber JPEG :6000 / RTSPS :322 {host}…");
                return Task::perform(
                    async move {
                        std::thread::spawn(move || monitor::grab_chamber(host, code))
                            .join()
                            .unwrap_or_else(|_| Err("camera thread panicked".into()))
                    },
                    Message::ChamberShot,
                );
            }
            Message::CameraPlay => return self.play_camera(),
            Message::CameraStop => {
                self.camera_live = false;
                self.reset_camera_metrics();
                self.device_ext.camera_transport_label = "Stopped".into();
                self.status = "camera stopped".into();
            }
            Message::CameraReconnect => {
                self.camera_generation = self.camera_generation.wrapping_add(1);
                self.reset_camera_metrics();
                self.camera_note.clear();
                self.status = "reconnecting camera…".into();
                return self.play_camera();
            }
            Message::CameraLan(result) => return self.on_camera_lan(result),
            Message::ChamberShot(Ok(ChamberResult::Jpeg {
                bytes,
                width,
                height,
                rgba,
                stats,
            })) => {
                self.chamber_handle = Some(monitor::camera_preview_handle(width, height, rgba));
                self.chamber_width = width;
                self.chamber_height = height;
                self.camera_note.clear();
                self.camera_frame_count = self.camera_frame_count.saturating_add(1);
                let now = Instant::now();
                match self.camera_fps_window_start {
                    Some(start) => {
                        self.camera_fps_window_frames =
                            self.camera_fps_window_frames.saturating_add(1);
                        let elapsed = now.duration_since(start).as_secs_f32();
                        if elapsed >= 0.5 {
                            self.camera_fps = self.camera_fps_window_frames as f32 / elapsed;
                            self.camera_fps_window_start = Some(now);
                            self.camera_fps_window_frames = 0;
                        } else if self.camera_fps == 0.0 && elapsed >= 0.1 {
                            self.camera_fps = self.camera_fps_window_frames as f32 / elapsed;
                        }
                    }
                    None => {
                        self.camera_fps_window_start = Some(now);
                        self.camera_fps_window_frames = 0;
                    }
                }
                if let Some(transport) = stats.transport {
                    self.camera_active_transport = Some(transport);
                    self.device_ext.camera_transport_label = transport.label().into();
                }
                self.camera_fec_recovered = stats.fec_recovered;
                self.camera_fec_lost = stats.fec_lost;
                self.camera_frames_dropped = stats.frames_dropped;
                if !self.live_monitor {
                    self.status = format!("chamber JPEG {width}×{height} ({bytes} bytes)");
                }
            }
            Message::ChamberShot(Ok(ChamberResult::Rtsps { detail })) => {
                self.chamber_handle = None;
                self.chamber_width = 0;
                self.chamber_height = 0;
                self.camera_note = detail.clone();
                self.status = detail;
            }
            Message::ChamberShot(Err(err)) => {
                self.camera_note = if err.starts_with("camera:") {
                    err.clone()
                } else {
                    format!("camera: {err}")
                };
                if !self.live_monitor {
                    self.status = format!("camera failed: {err}");
                }
            }
            Message::WallLoops(n) => {
                self.settings.wall_loops = n.clamp(1, 10);
                self.mark_slice_dirty();
            }
            Message::Infill(v) => {
                self.settings.infill_density = v.clamp(0.0, 1.0);
                self.mark_slice_dirty();
            }
            Message::LayerHeight(v) => {
                self.settings.layer_height_mm = v.clamp(0.08, 0.4);
                self.mark_slice_dirty();
            }
            Message::NozzleTemp(v) => {
                self.settings.temperature_c = v.round().clamp(160.0, 300.0) as u16;
                self.capture_active_filament_overrides();
                self.mark_slice_dirty();
            }
            Message::Plate(i) => self.set_plate(i),
            Message::PreviewLayer(i) => {
                self.preview_pane
                    .update(preview_pane::PreviewMsg::SetMaxLayer(i), &mut self.scene);
            }
            Message::HideInfill(v) => {
                self.preview_pane
                    .visibility
                    .set_visible(ExtrusionRole::SparseInfill, !v);
                self.preview_pane.apply_to_scene(&mut self.scene);
            }
            Message::HideSupport(v) => {
                self.preview_pane
                    .visibility
                    .set_visible(ExtrusionRole::Support, !v);
                self.preview_pane.apply_to_scene(&mut self.scene);
            }
            Message::Realistic(v) => {
                self.preview_pane
                    .update(preview_pane::PreviewMsg::SetRealistic(v), &mut self.scene);
            }
            Message::ByObject(v) => {
                self.by_object = v;
                self.settings.print_sequence = if v {
                    String::from("by object")
                } else {
                    String::from("by layer")
                };
                self.mark_slice_dirty();
            }
            Message::PaintSupport => {
                self.close_all_prepare_tools();
                self.paint_kind = Some(PaintKind::Support);
                self.scene.tool = PlaterTool::Orbit;
                self.scene.paint_stroke_mode = true;
                self.scene.keep_solid = true;
                self.status = "click or drag on triangles to paint support".into();
                self.refresh_paint_overlay();
            }
            Message::PaintSeam => {
                self.close_all_prepare_tools();
                self.paint_kind = Some(PaintKind::Seam);
                self.scene.tool = PlaterTool::Orbit;
                self.scene.paint_stroke_mode = true;
                self.scene.keep_solid = true;
                self.status = "click or drag on triangles to paint seam".into();
                self.refresh_paint_overlay();
            }
            Message::PaintFuzzy => {
                self.close_all_prepare_tools();
                self.paint_kind = Some(PaintKind::Fuzzy);
                self.scene.tool = PlaterTool::Orbit;
                self.scene.paint_stroke_mode = true;
                self.scene.keep_solid = true;
                self.status = "click or drag on triangles to paint fuzzy".into();
                self.refresh_paint_overlay();
            }
            Message::PaintClear => {
                self.paint_kind = None;
                self.scene.paint_stroke_mode = false;
                self.scene.keep_solid = false;
                self.status = "paint mode off".into();
                self.refresh_paint_overlay();
            }
            Message::PaintBlocker(v) => self.paint_blocker = v,
            Message::BrushRadius(v) => self.brush_mm = v.clamp(0.5, 12.0),
            Message::ShowAxes(v) => {
                self.show_axes = v;
                self.save_ui_prefs();
                self.sync_gizmo();
            }
            Message::MeshletsReady { gen, meshlets } => {
                if gen == self.meshlet_gen {
                    self.scene.apply_meshlets(meshlets);
                }
            }
            Message::DisplayPacked { gen, shaded } => {
                self.pack_inflight = false;
                if gen == self.pack_gen {
                    let keep = self.scene.keep_solid;
                    self.scene.apply_shaded(*shaded);
                    self.scene.keep_solid = keep;
                    self.sync_solid_styles();
                    self.refresh_paint_overlay();
                    self.sync_gizmo();
                }
                if self.needs_display_pack {
                    return self.flush_display_pack();
                }
            }
            Message::PreviewMove(i) => {
                self.scene.preview_vertices = i;
                self.scene.preview_layer =
                    self.scene.toolpaths.layer_index_for_vertices(i as usize) as u32;
            }
            Message::EnableSupport(v) => {
                self.settings.enable_support = v;
                self.mark_slice_dirty();
            }
            Message::RefreshStatus => return self.refresh_monitor(),
            Message::Status(Ok(snap)) => {
                self.monitor_fetching = false;
                if self.control_bed.is_empty() && snap.machine.bed_target_c > 0.0 {
                    self.control_bed = format!("{:.0}", snap.machine.bed_target_c);
                }
                if self.control_nozzle.is_empty() && snap.machine.nozzle_target_c > 0.0 {
                    self.control_nozzle = format!("{:.0}", snap.machine.nozzle_target_c);
                }
                self.machine = monitor::retain_machine(&self.machine, snap.machine.clone());
                self.ams = monitor::retain_ams(&self.ams, snap.ams.clone());
                self.hms_lines = snap.hms_lines.clone();
                self.mqtt_status = snap.line.clone();
                self.status = snap.line.clone();
            }
            Message::Status(Err(err)) => {
                self.monitor_fetching = false;
                self.status = format!("status failed: {err}");
            }
            Message::Pause => return self.run_print_cmd(PrintCmd::Pause),
            Message::Resume => return self.run_print_cmd(PrintCmd::Resume),
            Message::Stop => {
                self.stop_confirm = true;
            }
            Message::StopCancel => {
                self.stop_confirm = false;
            }
            Message::StopConfirm => {
                self.stop_confirm = false;
                return self.run_print_cmd(PrintCmd::Stop);
            }
            Message::PrintSpeed(level) => {
                if !monitor::print_speed_active(&self.machine.gcode_state) {
                    self.push_toast("This only takes effect during printing".into());
                    return Task::none();
                }
                return self.run_print_cmd(PrintCmd::Speed(level));
            }
            Message::ChamberLight(on) => return self.run_print_cmd(PrintCmd::Light(on)),
            Message::BedSet(s) => self.control_bed = s,
            Message::NozzleSet(s) => self.control_nozzle = s,
            Message::FanSet(v) => self.control_fan = v.round().clamp(0.0, 255.0) as u8,
            Message::SendBed => {
                let temp = parse_temp_c(&self.control_bed);
                return self.run_print_cmd(PrintCmd::Bed(temp));
            }
            Message::SendNozzle => {
                let temp = parse_temp_c(&self.control_nozzle);
                return self.run_print_cmd(PrintCmd::Nozzle(temp));
            }
            Message::SendFan => {
                return self.run_print_cmd(PrintCmd::Fan {
                    index: 1,
                    speed: self.control_fan,
                });
            }
            Message::AmsLoad { ams_id, slot_id } => {
                let (old_temp, new_temp) = self.ams_filament_temps(ams_id, slot_id);
                return self.run_print_cmd(PrintCmd::AmsLoad {
                    ams_id,
                    slot_id,
                    old_temp,
                    new_temp,
                });
            }
            Message::AmsUnload { ams_id } => {
                return self.run_print_cmd(PrintCmd::AmsUnload { ams_id });
            }
            Message::AmsDryToggle(ams_id) => {
                if self.dry_ams == Some(ams_id) {
                    self.dry_ams = None;
                } else {
                    self.dry_ams = Some(ams_id);
                    let filament = self
                        .ams
                        .trays
                        .iter()
                        .find(|t| t.ams_id == ams_id)
                        .map(|t| t.filament_type.as_str())
                        .unwrap_or("PLA");
                    let (temp, hours) = monitor::drying_preset(filament);
                    if self.dry_temp.is_empty() {
                        self.dry_temp = temp.to_string();
                    }
                    if self.dry_hours.is_empty() {
                        self.dry_hours = hours.to_string();
                    }
                }
            }
            Message::AmsDryTemp(s) => self.dry_temp = s,
            Message::AmsDryHours(s) => self.dry_hours = s,
            Message::AmsDryRotate(v) => self.dry_rotate = v,
            Message::AmsDryStart(ams_id) => {
                let filament = self
                    .ams
                    .trays
                    .iter()
                    .find(|t| t.ams_id == ams_id)
                    .map(|t| t.filament_type.clone())
                    .unwrap_or_else(|| "PLA".into());
                let temp = parse_temp_c(&self.dry_temp);
                let hours = parse_temp_c(&self.dry_hours).min(48);
                return self.run_print_cmd(PrintCmd::AmsDry {
                    ams_id,
                    filament,
                    temp,
                    hours,
                    rotate: self.dry_rotate,
                });
            }
            Message::AmsDryStop(ams_id) => {
                return self.run_print_cmd(PrintCmd::AmsDryStop { ams_id });
            }
            Message::RackMove(action) => {
                self.rack_pending = Some(RackPending::Move(action));
            }
            Message::RackWarnCancel => {
                self.rack_pending = None;
            }
            Message::RackWarnConfirm => {
                let Some(pending) = self.rack_pending.take() else {
                    return Task::none();
                };
                return self.run_print_cmd(match pending {
                    RackPending::Move(action) => PrintCmd::RackMove(action),
                    RackPending::ReadAll => PrintCmd::RackRead(0xff),
                });
            }
            Message::RackReadAll => {
                self.rack_pending = Some(RackPending::ReadAll);
            }
            Message::RackConfirmAll => {
                return self.run_print_cmd(PrintCmd::RackConfirm(0xff));
            }
            Message::HmsResume => {
                let Some(cmd) = self.hms_cmd(true) else {
                    self.status = "no HMS item to resume".into();
                    return Task::none();
                };
                return self.run_print_cmd(cmd);
            }
            Message::HmsIgnore => {
                let Some(cmd) = self.hms_cmd(false) else {
                    self.status = "no HMS item to ignore".into();
                    return Task::none();
                };
                return self.run_print_cmd(cmd);
            }
            Message::ProjectBedLevel(v) => self.project_opts.bed_leveling = v,
            Message::ProjectFlowCali(v) => self.project_opts.flow_cali = v,
            Message::ProjectVibrationCali(v) => self.project_opts.vibration_cali = v,
            Message::ProjectLayerInspect(v) => self.project_opts.layer_inspect = v,
            Message::ProjectTimelapse(v) => self.project_opts.timelapse = v,
            Message::PrintControl(Ok(msg)) => {
                self.status = msg;
                return self.refresh_monitor();
            }
            Message::PrintControl(Err(err)) => self.status = format!("command failed: {err}"),
            Message::LiveMonitor(v) => {
                self.live_monitor = v;
                if v {
                    return self.refresh_monitor();
                }
            }
            Message::SendVia(v) => self.send_via = v,
            Message::ProcessProfile(name) => {
                if let Some(path) = self
                    .process_profiles
                    .iter()
                    .find(|p| p.name == name)
                    .map(|p| p.path.clone())
                {
                    match load_bbl_process(&path) {
                        Ok(s) => {
                            self.settings = s;
                            self.process_name = Some(name);
                            if let Some(slot) =
                                self.filament_slots.get(self.active_filament).cloned()
                            {
                                let label = filament::filament_pick_label(slot.source, &slot.name);
                                self.apply_filament_slot_preset(self.active_filament, &label);
                            }
                            if let Some(mac) = self.machine_name.clone() {
                                self.apply_named_profile(BblProfileKind::Machine, &mac);
                            }
                            self.sync_filament_map();
                            self.mark_slice_dirty();
                            self.status = format!("process {path:?}");
                        }
                        Err(err) => self.status = format!("process profile: {err}"),
                    }
                }
            }
            Message::AddFilamentSlot => self.add_filament_slot(),
            Message::RemoveFilamentSlot => self.remove_filament_slot(),
            Message::SelectFilamentSlot(i) => self.select_filament_slot(i),
            Message::FilamentSlotPreset { slot, label } => {
                self.apply_filament_slot_preset(slot, &label);
                self.sync_solid_styles();
                self.mark_slice_dirty();
            }
            Message::FilamentSlotColour { slot, colour } => {
                self.set_filament_slot_colour(slot, colour);
                self.sync_solid_styles();
            }
            Message::CycleFilamentColour(slot) => {
                if let Some(current) = self.filament_slots.get(slot).map(|s| s.colour.clone()) {
                    self.set_filament_slot_colour(slot, filament::next_palette_colour(&current));
                    self.sync_solid_styles();
                }
            }
            Message::UserPresetName(s) => self.user_preset_name = s,
            Message::SaveUserPreset => self.save_active_as_user_preset(),
            Message::DeleteUserPreset => self.delete_active_user_preset(),
            Message::MachineProfile(name) => {
                self.apply_named_profile(BblProfileKind::Machine, &name);
                self.mark_slice_dirty();
            }
            Message::SelectObject(i) => {
                self.selected_object = i;
                self.selected_volume = 0;
                self.sync_solid_styles();
                self.sync_gizmo();
                self.fill_xform_edits();
            }
            Message::SelectVolume(i) => self.selected_volume = i,
            Message::HideVolume(hidden) => {
                if let Some(vol) = self.selected_vol_mut() {
                    vol.hidden = hidden;
                    self.sync_scene_mesh();
                    self.mark_plate_dirty(self.plate);
                }
            }
            Message::CycleAmsMap(i) => {
                if self.settings.filament_map.is_empty() {
                    self.settings.filament_map = vec![1];
                }
                if let Some(slot) = self.settings.filament_map.get_mut(i) {
                    let max = self.ams.slot_count.max(4) as i32;
                    *slot = if *slot >= max { 0 } else { *slot + 1 };
                }
            }
            Message::RefreshHms => {
                self.status = "HMS catalog e.bambulab.com…".into();
                return Task::perform(
                    async {
                        std::thread::spawn(|| {
                            refresh_catalog(elysian_protocol::default_config_dir(), "en")
                                .map(|_| "HMS catalog cached".to_string())
                                .map_err(|err| err.to_string())
                        })
                        .join()
                        .unwrap_or_else(|_| Err("HMS thread panicked".into()))
                    },
                    Message::HmsCatalog,
                );
            }
            Message::HmsCatalog(Ok(msg)) => {
                self.status = msg;
                if !self.machine.hms.is_empty() {
                    let catalog = load_cached_catalog(elysian_protocol::default_config_dir(), "en");
                    self.hms_lines = self
                        .machine
                        .hms
                        .iter()
                        .map(|h| describe_hms(catalog.as_ref(), *h, "en"))
                        .collect();
                }
            }
            Message::HmsCatalog(Err(err)) => self.status = format!("HMS catalog: {err}"),
            Message::Calibration => {
                if self.busy {
                    self.status = "busy…".into();
                    return Task::none();
                }
                if let Some(path) = calibration_block_path() {
                    return self.begin_open(path, false, "loading calibration…");
                }
                self.status = "tests/calibration_block not found".into();
            }
            Message::SyncAms => self.sync_ams(),
            Message::FilamentPage(page) => self.filament_page = page,
            Message::FilamentMapMode(mode) => {
                self.settings.filament_map_mode = mode;
                self.apply_group_mode();
                self.mark_slice_dirty();
            }
            Message::AssignSlotExtruder { slot, extruder } => {
                self.settings.filament_map_mode = FilamentMapMode::Manual;
                if let Some(mapped) = self.settings.filament_map.get_mut(slot) {
                    *mapped = extruder.clamp(1, 2);
                }
                self.mark_slice_dirty();
            }
            Message::ParamSoluble(v) => {
                self.settings.filament_soluble = v;
                self.mark_active_support_flags();
                self.capture_active_filament_overrides();
                self.mark_slice_dirty();
            }
            Message::ParamSupport(v) => {
                self.settings.filament_is_support = v;
                if let Some(s) = self.filament_slots.get_mut(self.active_filament) {
                    s.is_support = v;
                }
                self.capture_active_filament_overrides();
                self.mark_slice_dirty();
            }
            Message::ParamPaEnable(v) => {
                self.settings.enable_pressure_advance = v;
                self.capture_active_filament_overrides();
                self.mark_slice_dirty();
            }
            Message::ParamPa(v) => {
                self.settings.pressure_advance = v.max(0.0);
                self.capture_active_filament_overrides();
                self.mark_slice_dirty();
            }
            Message::ParamRangeLow(v) => {
                self.settings.nozzle_temperature_range_low = v.round().clamp(0.0, 500.0) as u16;
                self.capture_active_filament_overrides();
            }
            Message::ParamCost(v) => {
                self.settings.filament_cost = v.max(0.0);
                self.capture_active_filament_overrides();
            }
            Message::ParamNotes(s) => {
                self.settings.filament_notes = s;
                self.capture_active_filament_overrides();
            }
            Message::ParamAdaptiveVol(v) => {
                self.settings.filament_adaptive_volumetric_speed = v;
                self.capture_active_filament_overrides();
                self.mark_slice_dirty();
            }
            Message::ParamPrime(v) => {
                self.settings.filament_prime_volume = v.max(0.0);
                self.capture_active_filament_overrides();
                self.mark_slice_dirty();
            }
            Message::ParamFlushTemp(v) => {
                self.settings.filament_flush_temp = v.round() as i32;
                self.mark_slice_dirty();
            }
            Message::ParamFlushTempFast(v) => {
                self.settings.filament_flush_temp_fast = v.round() as i32;
                self.mark_slice_dirty();
            }
            Message::ParamFlushVol(v) => {
                self.settings.filament_flush_volumetric_speed = v.max(0.0);
                self.mark_slice_dirty();
            }
            Message::ParamRammingVol(v) => {
                self.settings.filament_ramming_volumetric_speed = v;
                self.mark_slice_dirty();
            }
            Message::ParamRammingTravel(v) => {
                self.settings.filament_ramming_travel_time = v.max(0.0);
                self.mark_slice_dirty();
            }
            Message::ParamPrecool(v) => {
                self.settings.filament_pre_cooling_temperature = v.round() as i32;
                self.mark_slice_dirty();
            }
            Message::ParamPrintable(v) => {
                self.settings.filament_printable = if v { 1 } else { 0 };
            }
            Message::ParamStartGcode(s) => {
                self.settings.filament_start_gcode = s;
                self.mark_slice_dirty();
            }
            Message::ParamEndGcode(s) => {
                self.settings.filament_end_gcode = s;
                self.mark_slice_dirty();
            }
            Message::ParamRetract(v) => {
                self.settings.retraction_length_mm = v.max(0.0);
                self.capture_active_filament_overrides();
                self.mark_slice_dirty();
            }
            Message::ParamWipe(v) => {
                self.settings.wipe = v;
                self.capture_active_filament_overrides();
                self.mark_slice_dirty();
            }
            Message::ParamLongEc(v) => {
                self.settings.long_retraction_when_ec = v;
                self.mark_slice_dirty();
            }
            Message::CoolingFanMin(v) => {
                self.settings.fan_min_speed = v.round().clamp(0.0, 100.0) as u32;
                self.capture_active_filament_overrides();
                self.mark_slice_dirty();
            }
            Message::CoolingFanMax(v) => {
                self.settings.fan_max_speed = v.round().clamp(0.0, 100.0) as u32;
                self.capture_active_filament_overrides();
                self.mark_slice_dirty();
            }
            Message::CoolingSlowdown(v) => {
                self.settings.slow_down_layer_time_s = v.max(0.0);
                self.capture_active_filament_overrides();
                self.mark_slice_dirty();
            }
            Message::CatalogQuery(s) => self.catalog_query = s,
            Message::CatalogAdd(id) => self.add_catalog_spool(&id),
            Message::ShowBblPresets(v) => self.show_bbl_presets = v,
            Message::ShowArchived(v) => self.show_archived = v,
            Message::InventorySearch(s) => self.spool_search = s,
            Message::InventoryNew => {
                self.draft_spool = FilamentSpool::default();
                self.draft_location.clear();
                self.draft_archived = false;
                self.selected_spool = None;
            }
            Message::InventorySelect(i) => {
                if let Some(spool) = self.inventory.spools.get(i) {
                    self.selected_spool = Some(i);
                    self.draft_spool = self.inventory.flatten(spool);
                    self.draft_location = spool.location.clone();
                    self.draft_archived = spool.archived;
                }
            }
            Message::InventorySave => self.save_draft_spool(),
            Message::InventoryDelete => self.delete_selected_spool(),
            Message::InventoryPull => {
                if !self.begin_work("pulling cloud filaments…") {
                    return Task::none();
                }
                return offload(pull_cloud_filaments, Message::InventoryPulled);
            }
            Message::InventoryPush => {
                if !self.begin_work("pushing filaments…") {
                    return Task::none();
                }
                let spools: Vec<FilamentSpool> = self
                    .inventory
                    .spools
                    .iter()
                    .map(|s| self.inventory.flatten(s))
                    .collect();
                return offload(
                    move || push_cloud_filaments(&spools),
                    Message::InventoryPushed,
                );
            }
            Message::InventoryPulled(result) => {
                self.busy = false;
                match result {
                    Ok(list) => {
                        self.merge_pulled_spools(list);
                        self.status = format!("{} spool(s)", self.inventory.spools.len());
                    }
                    Err(err) => self.status = format!("pull failed: {err}"),
                }
            }
            Message::InventoryPushed(result) => {
                self.busy = false;
                match result {
                    Ok(msg) => self.status = msg,
                    Err(err) => self.status = format!("push failed: {err}"),
                }
            }
            Message::BindSpoolToSlot => self.bind_spool_to_active_slot(),
            Message::SpoolBrand(s) => self.draft_spool.brand = s,
            Message::SpoolMaterial(s) => self.draft_spool.material_type = s,
            Message::SpoolSeries(s) => self.draft_spool.series = s,
            Message::SpoolColor(s) => self.draft_spool.color_code = s,
            Message::SpoolFilamentId(s) => self.draft_spool.filament_id = s,
            Message::SpoolNote(s) => self.draft_spool.note = s,
            Message::SpoolLocation(s) => self.draft_location = s,
            Message::SpoolArchived(v) => self.draft_archived = v,
            Message::SpoolUseGrams(s) => self.draft_use = s,
            Message::SpoolMeasureGross(s) => self.draft_measure = s,
            Message::ApplySpoolUse => self.apply_spool_use(),
            Message::ApplySpoolMeasure => self.apply_spool_measure(),
            Message::PlaterTool(tool) => {
                if tool != PlaterTool::Orbit {
                    self.paint_kind = None;
                    self.close_all_prepare_tools();
                    self.scene.paint_stroke_mode = false;
                }
                self.apply_plater_tool(tool);
                self.refresh_paint_overlay();
                self.sync_gizmo();
            }
            Message::Arrange => {
                self.arrange_plate();
                self.mark_plate_dirty(self.plate);
            }
            Message::AutoOrient => {
                self.auto_orient_selected();
                self.mark_plate_dirty(self.plate);
            }
            Message::Mirror(axis) => {
                self.mirror_selected(axis);
                self.mark_plate_dirty(self.plate);
            }
            Message::Rotate90 => {
                self.rotate_selected_90();
                self.mark_plate_dirty(self.plate);
            }
            Message::CoordSpace(space) => self.set_coord_space(space),
            Message::UniformScale(v) => self.set_uniform_scale(v),
            Message::XformDraft { field, text } => self.set_xform_draft(field, text),
            Message::XformCommit(field) => {
                self.commit_xform_field(field);
                self.mark_plate_dirty(self.plate);
            }
            Message::DropToBed => {
                self.drop_selected_to_bed();
                self.mark_plate_dirty(self.plate);
            }
            Message::ResetRotation => {
                self.reset_selected_rotation();
                self.mark_plate_dirty(self.plate);
            }
            Message::ResetScale => {
                self.reset_selected_scale();
                self.mark_plate_dirty(self.plate);
            }
            Message::ProcessTab(tab) => self.quality_tab = tab,
            Message::ProcessSearch(q) => self.process_search = q,
            Message::ProcessObjects(v) => self.process_objects = v,
            Message::TogglePrinterSection => self.printer_open = !self.printer_open,
            Message::ToggleFilamentSection => self.filament_open = !self.filament_open,
            Message::ToggleProcessSection => self.process_open = !self.process_open,
            Message::Seam(pos) => {
                self.settings.seam = pos;
                self.mark_slice_dirty();
            }
            Message::SeamAway(v) => {
                self.settings.seam_placement_away_from_overhangs = v;
                self.mark_slice_dirty();
            }
            Message::ScarfConditional(v) => {
                self.settings.seam_slope_conditional = v;
                self.mark_slice_dirty();
            }
            Message::ScarfEntireLoop(v) => {
                self.settings.seam_slope_entire_loop = v;
                self.mark_slice_dirty();
            }
            Message::ScarfInnerWalls(v) => {
                self.settings.seam_slope_inner_walls = v;
                self.mark_slice_dirty();
            }
            Message::OverrideScarf(v) => {
                self.settings.override_filament_scarf_seam_setting = v;
                self.mark_slice_dirty();
            }
            Message::FirstLayerHeight(v) => {
                self.settings.first_layer_height_mm = v.clamp(0.08, 0.4);
                self.mark_slice_dirty();
            }
            Message::PreciseOuterWall(v) => {
                self.settings.precise_outer_wall = v;
                self.mark_slice_dirty();
            }
            Message::OnlyOneWallFirst(v) => {
                self.settings.only_one_wall_first_layer = v;
                self.mark_slice_dirty();
            }
            Message::OnlyOneWallTop(v) => {
                self.settings.top_one_wall = if v {
                    TopOneWallType::AllTop
                } else {
                    TopOneWallType::None
                };
                self.mark_slice_dirty();
            }
            Message::PlatePrev => {
                let n = self.plate_count();
                self.set_plate(self.plate.checked_sub(1).unwrap_or(n.saturating_sub(1)));
            }
            Message::PlateNext => {
                let n = self.plate_count();
                self.set_plate(if n == 0 { 0 } else { (self.plate + 1) % n });
            }
            Message::Toast(msg) => self.push_toast(msg),
            Message::Prefs(msg) => return self.handle_prefs_msg(msg),
            Message::Preview(msg) => {
                self.preview_pane.update(msg, &mut self.scene);
            }
            Message::PrintModal(msg) => return self.handle_print_modal_msg(msg),
            Message::DeviceExt(msg) => {
                let ctx = device_ext::DeviceContext {
                    host: &self.host,
                    access_code: &self.access_code,
                    serial: &self.serial,
                    cloud_region: &self.cloud_region,
                    cloud_user: &self.cloud_user,
                    has_bearer: self.has_bearer,
                    camera_live: self.camera_live,
                    machine: &self.machine,
                    ams: &self.ams,
                };
                let task = self.device_ext.update(msg, &ctx);
                self.device_ext.sync_into(&mut device_ext::AppSyncTargets {
                    machine: &mut self.machine,
                    ams: &mut self.ams,
                    hms_lines: &mut self.hms_lines,
                    host: &mut self.host,
                    mqtt_status: &mut self.mqtt_status,
                    status: &mut self.status,
                    has_bearer: &mut self.has_bearer,
                    cloud_user: &mut self.cloud_user,
                    chamber_handle: &mut self.chamber_handle,
                    chamber_width: &mut self.chamber_width,
                    chamber_height: &mut self.chamber_height,
                    camera_note: &mut self.camera_note,
                    camera_live: &mut self.camera_live,
                });
                let downloaded = self.device_ext.take_downloaded_presets();
                if !downloaded.is_empty() {
                    self.ingest_cloud_presets(downloaded);
                }
                if let Some(spools) = self.device_ext.take_synced_cloud_spools() {
                    self.merge_pulled_spools(spools);
                }
                if let Some(spool) = self.device_ext.take_bind_spool_to_slicer_slot() {
                    self.bind_cloud_spool_to_active_slot(&spool);
                }
                return task.map(Message::DeviceExt);
            }
            Message::PrepareExt(msg) => {
                self.handle_prepare_ext(msg);
                self.scene.paint_stroke_mode = self.prepare_ext.color_paint_active
                    || self.prepare_ext.is_support_seam_paint_active()
                    || self.paint_kind.is_some();
                self.sync_solid_styles();
                self.mark_plate_dirty(self.plate);
            }
            Message::Project(msg) => return self.handle_project_msg(msg),
            Message::CalibrationTool(msg) => return self.handle_calibration_msg(msg),
            Message::KeyShortcut(action) => return self.handle_key_shortcut(action),
        }
        self.flush_display_pack()
    }

    pub fn theme(&self) -> Theme {
        theme::theme_for(self.prefs_state.prefs.appearance)
    }

    pub fn view(&self) -> Element<'_, Message> {
        let body: Element<'_, Message> = match self.workspace {
            Workspace::Home => self.home_page(),
            Workspace::Device => self.device_page(),
            Workspace::Filament => self.inventory_page(),
            Workspace::Project => self.project_page(),
            Workspace::Calibration => self.calibration_page(),
            Workspace::Prepare | Workspace::Preview => {
                let stage = self.viewport_stage();
                if self.sidebar_collapsed {
                    stage
                } else {
                    let sidebar = container(match self.workspace {
                        Workspace::Preview => self
                            .preview_pane
                            .view_sidebar(&self.scene)
                            .map(Message::Preview),
                        _ => self.prepare_sidebar(),
                    })
                    .style(|_| theme::sidebar_pane())
                    .width(SIDEBAR_WIDTH)
                    .height(Fill);
                    // Bambu Studio docks the Prepare/Preview sidebar on the LEFT.
                    row![sidebar, stage].height(Fill).into()
                }
            }
        };
        let body_layer: Element<'_, Message> = column![
            iced::widget::Space::new().height(34),
            container(body).height(Fill),
        ]
        .height(Fill)
        .width(Fill)
        .into();

        let header_layer: Element<'_, Message> = container(self.top_bar())
            .width(Fill)
            .style(|_| theme::header_bar())
            .into();

        let mut layers: Vec<Element<'_, Message>> = vec![body_layer, header_layer];
        if let Some(overlay) = self.header_menu_overlay() {
            layers.push(overlay);
        }
        if let Some(ctx_menu) = self.context_menu_overlay() {
            layers.push(ctx_menu);
        }
        if let Some(fil_modal) = self.filament_edit_modal() {
            layers.push(fil_modal);
        }
        if self.print_modal.open {
            layers.push(self.render_print_modal_overlay());
        }
        if self.prefs_state.open {
            layers.push(self.prefs_state.view().map(Message::Prefs));
        }
        if let Some(shortcuts) = self.shortcuts_modal_overlay() {
            layers.push(shortcuts);
        }
        if let Some(about) = self.about_modal_overlay() {
            layers.push(about);
        }
        if let Some(cal_confirm) = self.calibration_confirm_overlay() {
            layers.push(cal_confirm);
        }
        iced::widget::Stack::with_children(layers)
            .width(Fill)
            .height(Fill)
            .into()
    }

    fn render_print_modal_overlay(&self) -> Element<'_, Message> {
        let printer_name = self.machine_name.as_deref().unwrap_or("Bambu Lab Printer");
        let data = print_modal::PrintModalViewData {
            printer_name,
            serial: &self.serial,
            host: &self.host,
            has_lan_code: !self.access_code.is_empty(),
            has_bearer: self.has_bearer,
            is_dual_nozzle: self.settings.nozzle_count() > 1,
            plate_name: self.plate_label(),
            plate_index: self.plate,
            summary: self.scene.preview_summary(),
            machine: &self.machine,
            ams: &self.ams,
            opts: self.project_opts,
        };
        self.print_modal.view(data).map(Message::PrintModal)
    }

    pub fn slice_cpu_blocking(&mut self) {
        let mut settings = self.settings.clone();
        if let Some(ref cal_gcode) = self.calibration_layer_gcode {
            if !cal_gcode.is_empty() {
                if !settings.layer_change_gcode.is_empty() {
                    settings.layer_change_gcode.push('\n');
                }
                settings.layer_change_gcode.push_str(cal_gcode);
            }
        }
        let mesh = self.scene.mesh.clone();
        let filaments = self.filament_metas();
        let profile = self.prepare_ext.active_slicer_layer_height_profile(
            self.model.as_deref(),
            self.plate,
            &self.settings,
        );
        let cancel = AtomicBool::new(false);
        let sliced_res = if let Some(model) = &self.model {
            let vols = model.world_volumes_for_plate(self.plate);
            if !vols.is_empty()
                && (vols.len() > 1
                    || vols
                        .iter()
                        .any(elysian_model::ModelVolume::needs_volume_slice))
            {
                slice_volumes_with_progress(&vols, &settings, profile.as_ref(), &cancel, &|_| {})
            } else {
                slice_with_progress(&mesh, &settings, profile.as_ref(), &cancel, &|_| {})
            }
        } else {
            slice_with_progress(&mesh, &settings, profile.as_ref(), &cancel, &|_| {})
        };
        match sliced_res {
            Ok(result) => {
                match write_gcode_and_process(&settings, &result, &GcodeOptions::default()) {
                    Ok((gcode, processed)) => {
                        let est = (processed.summary.time_s > 0.0)
                            .then_some(processed.summary.time_s)
                            .or_else(|| parse_gcode(&gcode).estimated_seconds);
                        let toolpaths =
                            preview_pane::toolpath_from_processed(&processed, filaments);
                        let status = format!(
                            "sliced {} layers @ {}mm (cpu)",
                            result.layers.len(),
                            settings.layer_height_mm
                        );
                        let plate_gen = self.plate_dirty_gen(self.plate);
                        self.plate_slice_cache.insert(
                            self.plate,
                            CachedPlateSlice {
                                dirty_gen: plate_gen,
                                gcode: gcode.clone(),
                                estimated_seconds: est,
                                toolpaths: toolpaths.clone(),
                                status: status.clone(),
                            },
                        );
                        self.preview_pane.set_gcode_source(&gcode);
                        self.last_gcode = Some(gcode);
                        self.estimated_seconds = est;
                        self.status = status;
                        self.scene.set_toolpaths(toolpaths);
                        self.preview_pane.apply_to_scene(&mut self.scene);
                        self.workspace = Workspace::Preview;
                        self.sync_keep_solid();
                    }
                    Err(err) => self.status = format!("gcode failed: {err}"),
                }
            }
            Err(err) => self.status = format!("cpu slice failed: {err}"),
        }
    }

    pub(crate) fn plate_count(&self) -> usize {
        self.model
            .as_ref()
            .map(|m| m.plates.len().max(1))
            .unwrap_or(1)
    }

    pub(crate) fn plate_label(&self) -> String {
        self.model
            .as_ref()
            .and_then(|m| m.plates.get(self.plate))
            .map(|p| p.name.clone())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| format!("Plate {}", self.plate + 1))
    }

    pub(crate) fn show_left_nozzle_only(&self) -> bool {
        self.settings.nozzle_count() > 1
    }

    pub(crate) fn plate_dirty_gen(&self, plate: usize) -> u64 {
        self.plate_dirty_gens
            .get(&plate)
            .copied()
            .unwrap_or(self.slice_dirty_gen)
    }

    pub(crate) fn plate_is_fresh(&self, plate: usize) -> bool {
        self.plate_slice_cache
            .get(&plate)
            .is_some_and(|c| c.dirty_gen == self.plate_dirty_gen(plate))
    }

    pub(crate) fn mark_plate_dirty(&mut self, plate: usize) {
        // Bump ONLY this plate's generation so other sliced plates stay fresh in `plate_slice_cache`.
        let next = self.plate_dirty_gen(plate).wrapping_add(1);
        self.plate_dirty_gens.insert(plate, next);
    }

    pub(crate) fn mark_slice_dirty(&mut self) {
        // Advance global generation strictly past every per-plate generation so all plates invalidate.
        let max_gen = self
            .plate_dirty_gens
            .values()
            .copied()
            .fold(self.slice_dirty_gen, u64::max);
        self.slice_dirty_gen = max_gen.wrapping_add(1);
        self.plate_dirty_gens.clear();
    }

    /// Switch the session slice backend. Every plate result from the previous
    /// backend goes stale, the shown slice is dropped, and an in-flight slice
    /// is cancelled so its result can never land under the new label.
    fn set_slice_cuda(&mut self, choice: Option<CudaKernel>) {
        if let Some(cancel) = self.slice_cancel.take() {
            cancel.store(true, Ordering::Relaxed);
            self.slice_gen = self.slice_gen.wrapping_add(1);
            self.slice_progress = None;
            self.slice_all_next = None;
            self.busy = false;
        }
        self.slice_cuda = choice;
        self.mark_slice_dirty();
        self.last_gcode = None;
        self.estimated_seconds = None;
        self.preview_pane.set_gcode_source("");
        self.scene.set_toolpaths(ToolpathBuffer::default());
        self.status = format!("slice backend: {} (needs slice)", backend_label(choice));
    }

    fn apply_cached_plate_slice(&mut self, plate: usize) -> bool {
        let expected_gen = self.plate_dirty_gen(plate);
        let Some(cached) = self.plate_slice_cache.get(&plate).cloned() else {
            return false;
        };
        if cached.dirty_gen != expected_gen {
            return false;
        }
        self.preview_pane.set_gcode_source(&cached.gcode);
        self.last_gcode = Some(cached.gcode);
        self.estimated_seconds = cached.estimated_seconds;
        self.status = cached.status;
        self.scene.set_toolpaths(cached.toolpaths);
        self.preview_pane.apply_to_scene(&mut self.scene);
        true
    }

    fn set_plate(&mut self, i: usize) {
        let n = self.plate_count();
        self.plate = i.min(n.saturating_sub(1));
        self.sync_scene_mesh();
        self.sync_solid_styles();
        if !self.apply_cached_plate_slice(self.plate) {
            self.last_gcode = None;
            self.estimated_seconds = None;
            self.status = format!("plate {} (needs slice)", self.plate + 1);
        }
    }

    fn push_toast(&mut self, msg: String) {
        self.status = msg.clone();
        self.toasts.push(msg);
        if self.toasts.len() > 4 {
            self.toasts.remove(0);
        }
    }

    fn filament_metas(&self) -> Vec<FilamentMeta> {
        let default_cost = (self.settings.filament_cost as f32).max(1.0);
        let default_diam = if self.settings.filament_diameter_mm > 0.0 {
            self.settings.filament_diameter_mm as f32
        } else {
            1.75
        };
        let default_dens = if self.settings.filament_density_g_cm3 > 0.0 {
            self.settings.filament_density_g_cm3 as f32
        } else {
            1.24
        };
        self.filament_slots
            .iter()
            .enumerate()
            .map(|(idx, s)| {
                let (diameter_mm, density_g_cm3, cost_per_kg) =
                    if let Some(ov) = s.overrides.as_ref() {
                        (
                            if ov.diameter_mm > 0.0 {
                                ov.diameter_mm as f32
                            } else {
                                default_diam
                            },
                            if ov.density_g_cm3 > 0.0 {
                                ov.density_g_cm3 as f32
                            } else {
                                default_dens
                            },
                            if ov.cost_per_kg > 0.0 {
                                ov.cost_per_kg as f32
                            } else {
                                default_cost
                            },
                        )
                    } else if let Some(sku) = self.catalog.by_external_id(&s.external_id) {
                        (
                            if sku.diameter > 0.0 {
                                sku.diameter as f32
                            } else {
                                default_diam
                            },
                            if sku.density > 0.0 {
                                sku.density as f32
                            } else {
                                default_dens
                            },
                            default_cost,
                        )
                    } else {
                        (default_diam, default_dens, default_cost)
                    };
                FilamentMeta {
                    id: idx as u8,
                    name: s.name.clone(),
                    color: preview_pane::parse_hex_rgb(&s.colour),
                    diameter_mm,
                    density_g_cm3,
                    cost_per_kg,
                }
            })
            .collect()
    }

    fn build_plate_slice_input(&self, plate: usize) -> PlateSliceInput {
        let settings = &self.settings;
        let dirty_gen = self.plate_dirty_gen(plate);
        if let Some(model) = &self.model {
            let indices: Vec<usize> = model.plate_object_indices(plate);
            if settings.print_sequence_by_object() && indices.len() > 1 {
                let objects = indices
                    .iter()
                    .filter_map(|&i| model.objects.get(i).map(|obj| obj.volumes_or_mesh()))
                    .collect();
                let mesh = model
                    .mesh_for_plate(plate)
                    .unwrap_or_else(|| self.scene.mesh.clone());
                return PlateSliceInput {
                    plate,
                    dirty_gen,
                    mesh,
                    volumes: None,
                    objects: Some(objects),
                };
            }
            let vols = model.world_volumes_for_plate(plate);
            let mesh = model
                .mesh_for_plate(plate)
                .unwrap_or_else(|| self.scene.mesh.clone());
            if !vols.is_empty()
                && (vols.len() > 1
                    || vols
                        .iter()
                        .any(elysian_model::ModelVolume::needs_volume_slice))
            {
                return PlateSliceInput {
                    plate,
                    dirty_gen,
                    mesh,
                    volumes: Some(vols),
                    objects: None,
                };
            }
            return PlateSliceInput {
                plate,
                dirty_gen,
                mesh,
                volumes: None,
                objects: None,
            };
        }
        PlateSliceInput {
            plate,
            dirty_gen,
            mesh: self.scene.mesh.clone(),
            volumes: None,
            objects: None,
        }
    }

    fn sync_print_sequence_from_flag(&mut self) {
        self.settings.print_sequence = if self.by_object {
            String::from("by object")
        } else {
            String::from("by layer")
        };
    }

    fn start_async_slice(&mut self, plates: Vec<PlateSliceInput>, title: String) -> Task<Message> {
        match self.prepare_async_slice(plates, title) {
            Some((job, title)) => Task::run(slice_stream(job, title), |m| m),
            None => Task::none(),
        }
    }

    /// Enter the busy state and snapshot everything the worker needs,
    /// including the session backend.
    fn prepare_async_slice(
        &mut self,
        plates: Vec<PlateSliceInput>,
        title: String,
    ) -> Option<(AsyncSliceJob, String)> {
        let cuda = self.slice_cuda;
        let (started, title) = match cuda {
            None => (self.begin_work("slicing…"), title),
            Some(kernel) => (
                self.begin_work(&format!("slicing ({})…", kernel.label())),
                format!("{title} ({})", kernel.label()),
            ),
        };
        if !started {
            return None;
        }
        if let Some(prev) = self.slice_cancel.take() {
            prev.store(true, Ordering::Relaxed);
        }
        self.sync_print_sequence_from_flag();
        self.slice_gen = self.slice_gen.wrapping_add(1);
        let gen = self.slice_gen;
        let cancel = Arc::new(AtomicBool::new(false));
        self.slice_cancel = Some(Arc::clone(&cancel));
        self.slice_progress = Some(SliceProgressUi {
            title: title.clone(),
            label: match cuda {
                None => "Preparing parallel slice workers…".into(),
                Some(kernel) => format!("Preparing {}…", kernel.label()),
            },
            fraction: 0.05,
        });
        let job = AsyncSliceJob {
            gen,
            settings: self.settings.clone(),
            filaments: self.filament_metas(),
            plates,
            layer_height_profile: self.prepare_ext.active_slicer_layer_height_profile(
                self.model.as_deref(),
                self.plate,
                &self.settings,
            ),
            slice_threads: self.prefs_state.prefs.effective_slice_threads(),
            layer_change_gcode: self.calibration_layer_gcode.clone(),
            cuda,
            cancel,
        };
        Some((job, title))
    }

    fn slice_current(&mut self) -> Task<Message> {
        // Sync `print_sequence` BEFORE `build_plate_slice_input()` so `by_object`
        // takes effect on the very first slice!
        self.sync_print_sequence_from_flag();
        let plate_input = self.build_plate_slice_input(self.plate);
        let title = format!("Slicing {}", self.plate_label());
        self.start_async_slice(vec![plate_input], title)
    }

    fn slice_all_plates(&mut self) -> Task<Message> {
        self.sync_print_sequence_from_flag();
        let count = self.plate_count();
        let plates: Vec<PlateSliceInput> = (0..count)
            .map(|i| self.build_plate_slice_input(i))
            .collect();
        let title = if self.slice_cuda.is_some() {
            format!("Slicing {count} plates")
        } else {
            format!("Slicing {count} plates in parallel")
        };
        self.slice_all = false;
        self.slice_all_next = None;
        self.start_async_slice(plates, title)
    }

    fn open_print_modal(&mut self) {
        let slots: Vec<(String, String, String, i32)> = self
            .filament_slots
            .iter()
            .enumerate()
            .map(|(idx, s)| {
                let ext = self
                    .settings
                    .filament_map
                    .get(idx)
                    .copied()
                    .map(|m| if m == 2 { 1 } else { 0 })
                    .unwrap_or(0);
                (
                    s.name.clone(),
                    s.filament_type.clone(),
                    s.colour.clone(),
                    ext,
                )
            })
            .collect();
        let initial_trays: Vec<i32> = self
            .filament_slots
            .iter()
            .map(|s| match (s.ams_id, s.slot_id) {
                (Some(ams_id), Some(slot_id)) => i32::from(ams_id) * 4 + i32::from(slot_id),
                _ => -1,
            })
            .collect();
        let policy = self.prefs_state.prefs.default_transport.to_policy();
        self.print_modal
            .open_with(policy, &slots, &initial_trays, &self.ams);
    }

    fn handle_print_modal_msg(&mut self, msg: print_modal::PrintModalMsg) -> Task<Message> {
        use print_modal::PrintModalMsg;
        match msg {
            PrintModalMsg::Close => {
                self.print_modal.open = false;
            }
            PrintModalMsg::SetTransport(policy) => {
                self.print_modal.transport = policy;
                self.send_via = match policy {
                    PrintTransportPolicy::CloudOnly => SendVia::CloudUpload,
                    _ => SendVia::LanFtps,
                };
            }
            PrintModalMsg::SetBedLevel(v) => self.project_opts.bed_leveling = v,
            PrintModalMsg::SetFlowCali(v) => self.project_opts.flow_cali = v,
            PrintModalMsg::SetVibrationCali(v) => self.project_opts.vibration_cali = v,
            PrintModalMsg::SetLayerInspect(v) => self.project_opts.layer_inspect = v,
            PrintModalMsg::SetTimelapse(v) => self.project_opts.timelapse = v,
            PrintModalMsg::SetTimelapseUseInternal(v) => {
                self.print_modal.timelapse_use_internal = v;
            }
            PrintModalMsg::SetExtChangeAssist(v) => {
                self.print_modal.ext_change_assist = v;
            }
            PrintModalMsg::SetNozzleOffsetCali(v) => {
                self.print_modal.nozzle_offset_cali = v;
            }
            PrintModalMsg::SetPaCaliMode(v) => {
                self.print_modal.pa_cali_mode = v;
            }
            PrintModalMsg::SetUseAms(v) => self.print_modal.use_ams = v,
            PrintModalMsg::SetFilamentTray { slot, tray_index } => {
                if let Some(row) = self.print_modal.rows.get_mut(slot) {
                    row.ams_tray_index = tray_index;
                }
            }
            PrintModalMsg::SetFilamentNozzle { slot, nozzle } => {
                if let Some(row) = self.print_modal.rows.get_mut(slot) {
                    row.nozzle = nozzle;
                }
            }
            PrintModalMsg::AutoMapNozzles => {
                if self.device_ext.demo_mode {
                    let demo_map: Vec<i32> = self
                        .print_modal
                        .rows
                        .iter()
                        .enumerate()
                        .map(|(i, _)| if i == 0 { 1 } else { 16 + ((i - 1) % 6) as i32 })
                        .collect();
                    self.print_modal.apply_auto_nozzle_mapping(&demo_map);
                    self.print_modal.auto_nozzle_status =
                        format!("Demo auto-mapped nozzles: {:?}", demo_map);
                    return Task::none();
                }
                let Some(session) = self.device_ext.active_session.clone() else {
                    self.print_modal.auto_nozzle_status =
                        "Connect live MQTT session in Device tab to query get_auto_nozzle_mapping."
                            .into();
                    return Task::none();
                };
                self.print_modal.auto_nozzle_busy = true;
                self.print_modal.auto_nozzle_status =
                    "Querying printer via get_auto_nozzle_mapping…".into();
                let dia = if self.settings.nozzle_diameter_mm > 0.0 {
                    self.settings.nozzle_diameter_mm as f32
                } else {
                    0.4
                };
                let groups: Vec<elysian_protocol::mqtt::AutoNozzleGroup> = self
                    .print_modal
                    .rows
                    .iter()
                    .enumerate()
                    .map(|(idx, row)| {
                        let ext = match row.nozzle {
                            print_modal::NozzleChoice::Left => 1,
                            print_modal::NozzleChoice::Right
                            | print_modal::NozzleChoice::Rack(_) => 2,
                            print_modal::NozzleChoice::Auto => {
                                if idx == 0 {
                                    1
                                } else {
                                    2
                                }
                            }
                        };
                        elysian_protocol::mqtt::AutoNozzleGroup {
                            id: idx as i32,
                            ext,
                            dia,
                            vol: "Standard".into(),
                        }
                    })
                    .collect();
                let payload = elysian_protocol::mqtt::get_auto_nozzle_mapping(
                    elysian_protocol::next_sequence_id(),
                    &groups,
                );
                return Task::perform(
                    async move {
                        let reply = session
                            .publish(payload, std::time::Duration::from_secs(6))
                            .await
                            .map_err(|e| e.to_string())?;
                        let Some(body) = reply else {
                            return Err("printer did not reply to get_auto_nozzle_mapping".into());
                        };
                        let parsed = elysian_protocol::mqtt::parse_auto_nozzle_mapping_reply(&body)
                            .ok_or_else(|| {
                                "unexpected reply format for get_auto_nozzle_mapping".to_string()
                            })?;
                        if !parsed.is_ok() {
                            return Err(format!(
                                "get_auto_nozzle_mapping failed (errno={}, reason={})",
                                parsed.errno, parsed.reason
                            ));
                        }
                        Ok(parsed.mapping)
                    },
                    |res| Message::PrintModal(PrintModalMsg::AutoMapNozzlesResult(res)),
                );
            }
            PrintModalMsg::AutoMapNozzlesResult(res) => {
                self.print_modal.auto_nozzle_busy = false;
                match res {
                    Ok(mapping) if !mapping.is_empty() => {
                        self.print_modal.apply_auto_nozzle_mapping(&mapping);
                        self.print_modal.auto_nozzle_status =
                            format!("Auto-mapped physical nozzles: {:?}", mapping);
                    }
                    Ok(_) => {
                        self.print_modal.auto_nozzle_status =
                            "Printer returned empty nozzle mapping.".into();
                    }
                    Err(err) => {
                        self.print_modal.auto_nozzle_status = format!("Auto-map error: {err}");
                    }
                }
            }
            PrintModalMsg::Export3mf => {
                self.print_modal.open = false;
                self.export_scope = ExportPlatesScope::CurrentPlate;
                return Task::perform(
                    pick_export_path(ExportPlatesScope::CurrentPlate),
                    Message::ExportPicked,
                );
            }
            PrintModalMsg::ExportAllPlates3mf => {
                self.print_modal.open = false;
                self.export_scope = ExportPlatesScope::AllSlicedPlates;
                return Task::perform(
                    pick_export_path(ExportPlatesScope::AllSlicedPlates),
                    Message::ExportPicked,
                );
            }
            PrintModalMsg::ConfirmSend => {
                self.print_modal.open = false;
                return self.dispatch_confirmed_print();
            }
        }
        Task::none()
    }

    fn sync_active_plate_objects_to_device(&mut self) {
        let objects: Vec<(u32, String)> = self
            .model
            .as_ref()
            .map(|m| {
                m.plate_object_indices(self.plate)
                    .into_iter()
                    .enumerate()
                    .filter_map(|(i, obj_idx)| {
                        let obj = m.objects.get(obj_idx)?;
                        let name = if obj.name.trim().is_empty() {
                            format!("Object {}", i + 1)
                        } else {
                            obj.name.clone()
                        };
                        Some(((obj_idx as u32) + 1, name))
                    })
                    .collect()
            })
            .unwrap_or_default();
        self.device_ext.set_active_plate_objects(objects);
    }

    fn sync_solid_styles(&mut self) {
        let Some(model) = &self.model else {
            return;
        };
        let mut styles = Vec::new();
        for obj_idx in model.plate_object_indices(self.plate) {
            let Some(obj) = model.objects.get(obj_idx) else {
                continue;
            };
            let selected = obj_idx == self.selected_object;
            let vols = if obj.volumes.is_empty() {
                obj.volumes_or_mesh()
            } else {
                obj.volumes.clone()
            };
            for vol in &vols {
                if vol.hidden {
                    continue;
                }
                let ext_1based = vol
                    .config
                    .get("extruder")
                    .and_then(|s| s.parse::<usize>().ok())
                    .unwrap_or(1);
                let slot_idx = ext_1based
                    .saturating_sub(1)
                    .min(self.filament_slots.len().saturating_sub(1));
                let color = self
                    .filament_slots
                    .get(slot_idx)
                    .map(|s| preview_pane::parse_hex_rgb(&s.colour))
                    .unwrap_or([0.0, 0.68, 0.26]);
                let kind = match vol.volume_type {
                    elysian_model::VolumeType::ModelPart => SolidKind::ModelPart,
                    elysian_model::VolumeType::Modifier => SolidKind::Modifier,
                    elysian_model::VolumeType::Negative => SolidKind::Negative,
                    elysian_model::VolumeType::SupportEnforcer => SolidKind::SupportEnforcer,
                    elysian_model::VolumeType::SupportBlocker => SolidKind::SupportBlocker,
                };
                styles.push(SolidStyle {
                    color,
                    selected,
                    kind,
                });
            }
        }
        self.scene.set_solid_styles(&styles);
    }

    fn select_plate_object_by_solid(&mut self, solid_idx: usize) {
        let Some(model) = &self.model else {
            return;
        };
        let mut cursor = 0usize;
        for obj_idx in model.plate_object_indices(self.plate) {
            let Some(obj) = model.objects.get(obj_idx) else {
                continue;
            };
            let count = if obj.volumes.is_empty() {
                1
            } else {
                obj.volumes.iter().filter(|v| !v.hidden).count().max(1)
            };
            if solid_idx < cursor + count {
                self.selected_object = obj_idx;
                self.selected_volume = solid_idx.saturating_sub(cursor);
                self.sync_solid_styles();
                self.sync_gizmo();
                self.fill_xform_edits();
                return;
            }
            cursor += count;
        }
    }

    fn handle_context_action(&mut self, action: ContextAction) -> Task<Message> {
        use prepare_ext::{PrepareExtMsg, PrepareToolPanel};
        match action {
            ContextAction::Clone => {
                self.update(Message::PrepareExt(PrepareExtMsg::CloneSelectedObject))
            }
            ContextAction::Delete => {
                self.update(Message::PrepareExt(PrepareExtMsg::DeleteSelectedObject))
            }
            ContextAction::Split => {
                self.update(Message::PrepareExt(PrepareExtMsg::SplitSelectedToObjects))
            }
            ContextAction::Center => {
                self.center_selected_on_bed();
                Task::none()
            }
            ContextAction::LayOnFace => self.update(Message::PlaterTool(PlaterTool::LayOnFace)),
            ContextAction::Cut => self.update(Message::PrepareExt(PrepareExtMsg::ToggleToolPanel(
                PrepareToolPanel::Cut,
            ))),
            ContextAction::AddModifier => {
                self.update(Message::PrepareExt(PrepareExtMsg::AddModifierCube))
            }
            ContextAction::AddNegative => {
                self.update(Message::PrepareExt(PrepareExtMsg::AddNegativeCube))
            }
            ContextAction::Arrange => self.update(Message::Arrange),
        }
    }

    fn copy_selected_object(&mut self) {
        if let Some(obj) = self
            .model
            .as_ref()
            .and_then(|m| m.objects.get(self.selected_object))
            .cloned()
        {
            let name = obj.name.clone();
            self.clipboard_object = Some(obj);
            self.push_toast(format!("Copied \"{name}\""));
        } else {
            self.push_toast("No object selected to copy.".into());
        }
    }

    fn paste_clipboard_object(&mut self) {
        let Some(mut obj) = self.clipboard_object.clone() else {
            self.push_toast("Clipboard is empty.".into());
            return;
        };
        self.push_undo_snapshot("Paste object");
        for inst in &mut obj.instances {
            inst.offset.x += 15.0;
            inst.offset.y += 15.0;
        }
        if !obj.name.ends_with(" (copy)") {
            obj.name = format!("{} (copy)", obj.name);
        }
        let plate = self.plate;
        let new_idx = {
            let model = self.model.get_or_insert_with(|| {
                Arc::new(Model {
                    objects: Vec::new(),
                    plates: vec![elysian_model::PartPlate {
                        name: "Plate 1".into(),
                        object_indices: Vec::new(),
                        locked: false,
                    }],
                    settings: None,
                })
            });
            let model = Arc::make_mut(model);
            while model.plates.len() <= plate {
                let n = model.plates.len() + 1;
                model.plates.push(elysian_model::PartPlate {
                    name: format!("Plate {n}"),
                    object_indices: Vec::new(),
                    locked: false,
                });
            }
            let idx = model.objects.len();
            model.objects.push(obj);
            model.plates[plate].object_indices.push(idx);
            idx
        };
        self.selected_object = new_idx;
        self.selected_volume = 0;
        self.mark_plate_dirty(plate);
        self.sync_scene_mesh();
        self.sync_solid_styles();
        self.push_toast("Pasted object onto build plate.".into());
    }

    fn center_selected_on_bed(&mut self) {
        let bed = self.settings.bed_shape();
        let (cx, cy) = bed.center();
        let sel = self.selected_object;
        self.push_undo_snapshot("Center on bed");
        if let Some(model) = self.model_mut() {
            if let Some(obj) = model.objects.get_mut(sel) {
                if let Some(aabb) = obj.mesh.aabb() {
                    let c = (aabb.min + aabb.max) * 0.5;
                    if obj.instances.is_empty() {
                        obj.instances.push(elysian_model::Instance::default());
                    }
                    for inst in &mut obj.instances {
                        inst.offset.x = cx - c.x;
                        inst.offset.y = cy - c.y;
                        inst.offset.z = -aabb.min.z;
                    }
                }
            }
        }
        self.mark_plate_dirty(self.plate);
        self.sync_scene_mesh();
        self.push_toast("Centered object on build plate.".into());
    }

    fn ingest_cloud_presets(&mut self, downloaded: Vec<device_ext::DownloadedCloudPreset>) {
        let base_dir = elysian_protocol::default_config_dir().join("cloud_presets");
        let mut added = 0usize;
        for item in downloaded {
            let kind_str = item.meta.preset_type.to_ascii_lowercase();
            let sub = if kind_str.contains("machine") || kind_str.contains("printer") {
                "machine"
            } else if kind_str.contains("process") || kind_str.contains("print") {
                "process"
            } else {
                "filament"
            };
            let dir = base_dir.join(sub);
            let _ = std::fs::create_dir_all(&dir);
            let safe = sanitize_file_stem(&item.meta.name);
            let path = dir.join(format!("{safe}.json"));
            let mut map = serde_json::Map::new();
            map.insert(
                "name".into(),
                serde_json::Value::String(item.meta.name.clone()),
            );
            map.insert("type".into(), serde_json::Value::String(sub.into()));
            map.insert(
                "instantiation".into(),
                serde_json::Value::String("true".into()),
            );
            for (k, v) in &item.values {
                map.insert(k.clone(), serde_json::Value::String(v.clone()));
            }
            if let Ok(bytes) = serde_json::to_vec_pretty(&serde_json::Value::Object(map)) {
                if std::fs::write(&path, bytes).is_ok() {
                    let entry = BblProfileEntry {
                        name: item.meta.name.clone(),
                        path,
                    };
                    let target = match sub {
                        "machine" => &mut self.machine_profiles,
                        "process" => &mut self.process_profiles,
                        _ => &mut self.user_filaments,
                    };
                    if let Some(existing) = target.iter_mut().find(|p| p.name == entry.name) {
                        existing.path = entry.path;
                    } else {
                        target.push(entry);
                    }
                    added += 1;
                }
            }
        }
        if added > 0 {
            self.push_toast(format!(
                "Loaded {added} cloud preset(s) into Prepare dropdowns."
            ));
        }
    }

    fn bind_cloud_spool_to_active_slot(&mut self, spool: &FilamentSpool) {
        let sku = CatalogFilament {
            external_id: String::new(),
            manufacturer: spool.brand.clone(),
            name: if spool.series.is_empty() {
                spool.label()
            } else {
                format!("{} {}", spool.brand, spool.series)
                    .trim()
                    .to_string()
            },
            material: if spool.material_type.is_empty() {
                "PLA".into()
            } else {
                spool.material_type.clone()
            },
            density: 1.24,
            diameter: if spool.diameter > 0.0 {
                spool.diameter
            } else {
                1.75
            },
            net_weight: spool.initial_weight,
            spool_weight: spool.spool_weight,
            color_name: spool.color_name.clone(),
            color_hex: slot_colour_hex(&spool.color_code),
            extruder_temp: None,
            bed_temp: None,
        };
        self.apply_catalog_sku(self.active_filament, &sku);
        if let Some(slot) = self.filament_slots.get_mut(self.active_filament) {
            if !spool.filament_id.is_empty() {
                slot.filament_id = spool.filament_id.clone();
                self.settings.filament_id = spool.filament_id.clone();
            }
            if spool.ams_id >= 0 {
                slot.ams_id = Some(spool.ams_id as u8);
            }
            if spool.slot_id >= 0 {
                slot.slot_id = Some(spool.slot_id as u8);
            }
        }
        self.sync_solid_styles();
        self.push_toast(format!(
            "Bound cloud spool {} to Prepare Slot {}",
            spool.label(),
            self.active_filament + 1
        ));
    }

    fn infer_printer_model_id(&self) -> String {
        if self.serial.starts_with("31B") {
            return "O1C2".into();
        }
        if self.serial.starts_with("094") {
            return "O1D".into();
        }
        if let Some(name) = self.machine_name.as_deref() {
            let u = name.to_ascii_uppercase();
            if u.contains("H2C") {
                return "O1C2".into();
            }
            if u.contains("H2D") {
                return "O1D".into();
            }
            if u.contains("X1E") {
                return "C13".into();
            }
            if u.contains("X1") {
                return "BL-P001".into();
            }
            if u.contains("P1S") {
                return "C12".into();
            }
            if u.contains("P1P") {
                return "C11".into();
            }
            if u.contains("A1 MINI") {
                return "N1".into();
            }
            if u.contains("A1") {
                return "N2S".into();
            }
        }
        if self.settings.nozzle_count() > 1 {
            "O1C2".into()
        } else {
            "BL-P001".into()
        }
    }

    fn render_plate_thumbnail_png(&self, plate: usize) -> Option<Vec<u8>> {
        self.render_plate_thumbnail_png_sized(plate, 256, 256)
    }

    fn render_plate_thumbnail_png_sized(&self, plate: usize, w: u32, h: u32) -> Option<Vec<u8>> {
        let mut rgba = vec![0u8; (w * h * 4) as usize];
        let grid_step = (w / 8).max(8);
        let border = (w / 64).max(2);
        for y in 0..h {
            for x in 0..w {
                let idx = ((y * w + x) * 4) as usize;
                let on_grid = x.is_multiple_of(grid_step) || y.is_multiple_of(grid_step);
                let on_border = x < border || y < border || x >= w - border || y >= h - border;
                let (r, g, b) = if on_border {
                    (0x00, 0xAE, 0x42)
                } else if on_grid {
                    (38, 42, 48)
                } else {
                    (24, 27, 32)
                };
                rgba[idx..idx + 4].copy_from_slice(&[r, g, b, 255]);
            }
        }
        let bed = self.settings.bed_shape();
        let (bed_min_x, bed_min_y, _, _) = bed.printable_aabb();
        let bw = bed.width().max(1.0);
        let bh = bed.height().max(1.0);
        if let Some(model) = &self.model {
            for vol in model.world_volumes_for_plate(plate) {
                let ext = vol
                    .config
                    .get("extruder")
                    .and_then(|s| s.parse::<usize>().ok())
                    .unwrap_or(1);
                let rgb = self
                    .filament_slots
                    .get(ext.saturating_sub(1))
                    .map(|s| preview_pane::parse_hex_rgb(&s.colour))
                    .unwrap_or([0.0, 0.68, 0.26]);
                let cr = (rgb[0] * 255.0).round().clamp(40.0, 255.0) as u8;
                let cg = (rgb[1] * 255.0).round().clamp(40.0, 255.0) as u8;
                let cb = (rgb[2] * 255.0).round().clamp(40.0, 255.0) as u8;
                if let Some(aabb) = vol.mesh.aabb() {
                    let x0 =
                        (((aabb.min.x - bed_min_x) / bw).clamp(0.0, 1.0) * (w - 1) as f32) as u32;
                    let x1 =
                        (((aabb.max.x - bed_min_x) / bw).clamp(0.0, 1.0) * (w - 1) as f32) as u32;
                    let y0 = ((1.0 - ((aabb.max.y - bed_min_y) / bh).clamp(0.0, 1.0))
                        * (h - 1) as f32) as u32;
                    let y1 = ((1.0 - ((aabb.min.y - bed_min_y) / bh).clamp(0.0, 1.0))
                        * (h - 1) as f32) as u32;
                    for py in y0.min(y1)..=y0.max(y1).min(h - 1) {
                        for px in x0.min(x1)..=x0.max(x1).min(w - 1) {
                            let idx = ((py * w + px) * 4) as usize;
                            rgba[idx..idx + 4].copy_from_slice(&[cr, cg, cb, 255]);
                        }
                    }
                }
            }
        }
        encode_png(&rgba, w, h).ok()
    }

    fn build_plate_pack_input(
        &self,
        plate: usize,
        gcode: &str,
        cached_eta_secs: Option<f64>,
    ) -> PlatePackInput {
        let plate_1based = (plate + 1) as u32;
        let tp: ProcessedToolpath = process_gcode_moves(gcode, &self.settings);
        let plate_name = self
            .model
            .as_ref()
            .and_then(|m| m.plates.get(plate))
            .map(|p| p.name.clone())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| format!("Plate {plate_1based}"));
        let objects: Vec<SliceObjectInfo> = self
            .model
            .as_ref()
            .map(|m| {
                m.plate_object_indices(plate)
                    .into_iter()
                    .enumerate()
                    .filter_map(|(i, obj_idx)| {
                        let obj = m.objects.get(obj_idx)?;
                        let name = if obj.name.trim().is_empty() {
                            format!("Object {}", i + 1)
                        } else {
                            obj.name.clone()
                        };
                        Some(SliceObjectInfo {
                            identify_id: (obj_idx as u32) + 1,
                            name,
                            skipped: false,
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();

        let nozzle_diameters = if self.settings.nozzle_diameters_mm.is_empty() {
            vec![self.settings.nozzle_diameter_mm.max(0.2)]
        } else {
            self.settings.nozzle_diameters_mm.clone()
        };
        let default_nozzle = nozzle_diameters.first().copied().unwrap_or(0.4);
        let support_used = self.settings.enable_support
            || tp.feature_times.iter().any(|ft| {
                matches!(
                    ft.role,
                    MoveRole::Support | MoveRole::SupportInterface | MoveRole::SupportIroning
                ) && ft.time_s > 0.0
            });

        let mut filaments: Vec<SliceFilamentInfo> = tp
            .filament_usage
            .iter()
            .map(|u| {
                let slot = self.filament_slots.get(usize::from(u.filament_id));
                let fil_id = slot
                    .map(|s| s.filament_id.clone())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| {
                        if self.settings.filament_id.is_empty() {
                            "GFA00".into()
                        } else {
                            self.settings.filament_id.clone()
                        }
                    });
                let fil_type = slot
                    .map(|s| s.filament_type.clone())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "PLA".into());
                let color = slot
                    .map(|s| s.colour.clone())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "#FFFFFF".into());
                let is_sup = slot.is_some_and(|s| s.is_support);
                SliceFilamentInfo {
                    id: u32::from(u.filament_id) + 1,
                    filament_id: fil_id,
                    filament_type: fil_type,
                    color,
                    used_m: u.length_mm / 1000.0,
                    used_g: u.weight_g,
                    nozzle_diameter: nozzle_diameters
                        .get(usize::from(u.extruder_id))
                        .copied()
                        .unwrap_or(default_nozzle),
                    used_for_object: !is_sup,
                    used_for_support: is_sup || support_used,
                }
            })
            .collect();
        if filaments.is_empty() {
            let slot = self.filament_slots.first();
            let radius = self.settings.filament_diameter_mm.max(1.0) * 0.5;
            let vol_cm3 =
                (std::f64::consts::PI * radius * radius * tp.summary.filament_mm) / 1000.0;
            let density = if self.settings.filament_density_g_cm3 > 0.0 {
                self.settings.filament_density_g_cm3
            } else {
                1.24
            };
            filaments.push(SliceFilamentInfo {
                id: 1,
                filament_id: slot
                    .map(|s| s.filament_id.clone())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "GFA00".into()),
                filament_type: slot
                    .map(|s| s.filament_type.clone())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "PLA".into()),
                color: slot
                    .map(|s| s.colour.clone())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "#FFFFFF".into()),
                used_m: tp.summary.filament_mm / 1000.0,
                used_g: vol_cm3 * density,
                nozzle_diameter: default_nozzle,
                used_for_object: true,
                used_for_support: support_used,
            });
        }
        let weight_g: f64 = filaments.iter().map(|f| f.used_g).sum();
        let printer_model_id = self.infer_printer_model_id();
        let is_dual = nozzle_diameters.len() > 1
            || self.machine.supports_nozzle_rack()
            || printer_model_id == "O1C2"
            || printer_model_id == "O1D";
        let default_nozzle_type = if self.machine.nozzle_type.trim().is_empty() {
            "hardened_steel".to_string()
        } else {
            self.machine.nozzle_type.trim().to_string()
        };
        let nozzles: Vec<SliceNozzleInfo> = nozzle_diameters
            .iter()
            .enumerate()
            .map(|(idx, &diameter)| SliceNozzleInfo {
                index: idx as u32,
                diameter,
                nozzle_type: default_nozzle_type.clone(),
                extruder_id: idx as u32,
            })
            .collect();
        let nozzle_volume_types: Vec<String> = vec!["Standard".into(); nozzle_diameters.len()];
        let filament_maps: Vec<u32> = if !self.settings.filament_map.is_empty() {
            self.settings
                .filament_map
                .iter()
                .map(|&m| m.max(1) as u32)
                .collect()
        } else {
            filaments
                .iter()
                .enumerate()
                .map(|(i, _)| ((i % nozzle_diameters.len().max(1)) + 1) as u32)
                .collect()
        };

        // Derive per-layer active filament sets (0-based) and 1-based filament change sequence.
        let mut layer_filaments: std::collections::BTreeMap<u32, std::collections::BTreeSet<u32>> =
            std::collections::BTreeMap::new();
        let mut filament_change_sequence: Vec<u32> = Vec::new();
        for mv in &tp.moves {
            if mv.role.is_extrusion() && mv.e_delta_mm > 0.0 {
                let fid_0 = u32::from(mv.filament_id);
                layer_filaments
                    .entry(mv.layer_index)
                    .or_default()
                    .insert(fid_0);
                let fid_1 = fid_0 + 1;
                if filament_change_sequence.last().copied() != Some(fid_1) {
                    filament_change_sequence.push(fid_1);
                }
            }
        }
        let mut layer_filament_lists: Vec<LayerFilamentList> = Vec::new();
        let mut run_start: Option<u32> = None;
        let mut run_end: u32 = 0;
        let mut run_key = String::new();
        for (layer_idx, fids) in layer_filaments {
            let key = fids
                .iter()
                .map(u32::to_string)
                .collect::<Vec<_>>()
                .join(" ");
            match run_start {
                Some(start) if key == run_key && layer_idx == run_end + 1 => {
                    run_end = layer_idx;
                    let _ = start;
                }
                Some(start) => {
                    layer_filament_lists.push(LayerFilamentList {
                        filament_list: std::mem::replace(&mut run_key, key),
                        layer_ranges: format!("{start} {run_end}"),
                    });
                    run_start = Some(layer_idx);
                    run_end = layer_idx;
                }
                None => {
                    run_start = Some(layer_idx);
                    run_end = layer_idx;
                    run_key = key;
                }
            }
        }
        if let Some(start) = run_start {
            layer_filament_lists.push(LayerFilamentList {
                filament_list: run_key,
                layer_ranges: format!("{start} {run_end}"),
            });
        }
        if layer_filament_lists.is_empty() {
            let fallback_fids = filaments
                .iter()
                .map(|f| f.id.saturating_sub(1).to_string())
                .collect::<Vec<_>>()
                .join(" ");
            let max_layer = tp.layer_zs.len().saturating_sub(1);
            layer_filament_lists.push(LayerFilamentList {
                filament_list: if fallback_fids.is_empty() {
                    "0".into()
                } else {
                    fallback_fids
                },
                layer_ranges: format!("0 {max_layer}"),
            });
        }
        if filament_change_sequence.is_empty() {
            filament_change_sequence = filaments.iter().map(|f| f.id.max(1)).collect();
        }

        // True per-plate ETA: never bleed active plate's `self.estimated_seconds` into other plates.
        let plate_eta_secs = cached_eta_secs
            .or_else(|| {
                (plate == self.plate)
                    .then_some(self.estimated_seconds)
                    .flatten()
            })
            .unwrap_or(0.0);

        let mut pack = PlatePackInput::minimal(plate_1based, gcode);
        pack.name = plate_name;
        pack.thumbnail_png = self.render_plate_thumbnail_png_sized(plate, 256, 256);
        pack.small_thumbnail_png = self.render_plate_thumbnail_png_sized(plate, 128, 128);
        pack.prediction_secs = tp.summary.time_s.max(plate_eta_secs).round().max(0.0) as u64;
        pack.weight_g = weight_g;
        pack.printer_model_id = printer_model_id;
        pack.nozzle_diameters = nozzle_diameters;
        pack.extruder_type = if is_dual {
            "dual".into()
        } else {
            "single".into()
        };
        pack.nozzle_volume_types = nozzle_volume_types;
        pack.filament_maps = filament_maps;
        pack.nozzles = nozzles;
        pack.layer_filament_lists = layer_filament_lists;
        pack.filament_change_sequence = filament_change_sequence;
        pack.support_used = support_used;
        pack.label_object_enabled = !objects.is_empty();
        pack.filaments = filaments;
        pack.objects = objects;
        pack
    }

    pub fn build_sliced_3mf_for_scope(&self, scope: ExportPlatesScope) -> Option<Sliced3mfInput> {
        let mut plates = Vec::new();
        match scope {
            ExportPlatesScope::CurrentPlate => {
                if let Some(c) = self
                    .plate_slice_cache
                    .get(&self.plate)
                    .filter(|_| self.plate_is_fresh(self.plate))
                {
                    plates.push(self.build_plate_pack_input(
                        self.plate,
                        &c.gcode,
                        c.estimated_seconds,
                    ));
                } else {
                    let gcode = self.last_gcode.as_deref()?;
                    plates.push(self.build_plate_pack_input(
                        self.plate,
                        gcode,
                        self.estimated_seconds,
                    ));
                }
            }
            ExportPlatesScope::AllSlicedPlates => {
                let mut cached_keys: Vec<usize> = self
                    .plate_slice_cache
                    .keys()
                    .copied()
                    .filter(|&p| self.plate_is_fresh(p))
                    .collect();
                cached_keys.sort_unstable();
                if !cached_keys.is_empty() {
                    for p in cached_keys {
                        if let Some(c) = self.plate_slice_cache.get(&p) {
                            plates.push(self.build_plate_pack_input(
                                p,
                                &c.gcode,
                                c.estimated_seconds,
                            ));
                        }
                    }
                } else {
                    let gcode = self.last_gcode.as_deref()?;
                    plates.push(self.build_plate_pack_input(
                        self.plate,
                        gcode,
                        self.estimated_seconds,
                    ));
                }
            }
        }
        let title = if !self.project_meta.title.trim().is_empty()
            && self.project_meta.title != "Untitled Project"
        {
            self.project_meta.title.clone()
        } else {
            self.project_file
                .as_ref()
                .and_then(|p| p.file_stem())
                .and_then(|s| s.to_str())
                .map(String::from)
                .unwrap_or_else(|| "Elysian Print".into())
        };
        Some(Sliced3mfInput {
            title,
            plates,
            project_settings_json: project_settings_json(&self.settings).ok(),
            ..Sliced3mfInput::default()
        })
    }

    /// Pack `.gcode.3mf` bytes for the requested scope (`CurrentPlate` or `AllSlicedPlates`).
    pub fn build_exported_3mf_bytes(&self, scope: ExportPlatesScope) -> Result<Vec<u8>, String> {
        let input = self
            .build_sliced_3mf_for_scope(scope)
            .ok_or_else(|| "slice before export".to_string())?;
        pack_sliced_3mf(&input).map_err(|e| e.to_string())
    }

    /// Read-only access to the user's preferences (for tests & external inspection).
    pub fn prefs(&self) -> &prefs::UiPrefs {
        &self.prefs_state.prefs
    }

    /// Read-only access to the calibration tab's status message (for tests & external inspection).
    pub fn calibration_status(&self) -> &str {
        &self.calibration.status_note
    }

    /// Read-only access to the Device workspace extended state.
    pub fn device_ext(&self) -> &device_ext::DeviceExtState {
        &self.device_ext
    }

    /// Read-only access to the Send Print modal state.
    pub fn print_modal(&self) -> &print_modal::PrintModalState {
        &self.print_modal
    }

    /// Read-only access to the local Spoolman-style filament inventory.
    pub fn inventory(&self) -> &Inventory {
        &self.inventory
    }

    /// Read-only access to the current status bar message.
    pub fn status(&self) -> &str {
        &self.status
    }

    /// Read-only access to the selected printer serial.
    pub fn serial(&self) -> &str {
        &self.serial
    }

    /// Read-only access to the selected printer LAN host.
    pub fn host(&self) -> &str {
        &self.host
    }

    /// Read-only access to the current live printer telemetry snapshot.
    pub fn machine(&self) -> &MachineState {
        &self.machine
    }

    /// Whether the live camera feed is currently active.
    pub fn camera_live(&self) -> bool {
        self.camera_live
    }

    /// Current camera diagnostic note.
    pub fn camera_note(&self) -> &str {
        &self.camera_note
    }

    /// Whether a Vortex hotend rack safety confirmation modal is currently open.
    pub fn rack_pending_active(&self) -> bool {
        self.rack_pending.is_some()
    }

    /// Current `.gcode.3mf` export scope.
    pub fn export_scope(&self) -> ExportPlatesScope {
        self.export_scope
    }

    /// Seed cloud device list for deterministic headless printer-switching tests.
    pub fn seed_cloud_devices_for_test(&mut self, devices: Vec<CloudDevice>) {
        self.cloud_devices = devices;
    }

    /// Configure non-demo live camera & `print.cfg` flags for deterministic headless tests.
    pub fn set_live_files_context_for_test(
        &mut self,
        host: &str,
        access_code: &str,
        serial: &str,
        camera_live: bool,
        cfg: u64,
    ) {
        self.host = host.into();
        self.access_code = access_code.into();
        self.serial = serial.into();
        self.camera_live = camera_live;
        self.machine.cfg = cfg;
        self.device_ext.files.demo_mode = false;
    }

    /// Build the exact `CloudPrintParams` + packed `.gcode.3mf` bytes that `ConfirmSend`
    /// would transmit, without touching network or printer hardware (useful for dry-run tests).
    pub fn build_dry_run_print_params(&self) -> Option<(CloudPrintParams, Vec<u8>)> {
        let sliced_input = self.build_sliced_3mf_for_scope(ExportPlatesScope::CurrentPlate)?;
        let main_3mf = pack_sliced_3mf(&sliced_input).ok()?;
        let params = self.build_cloud_print_params();
        Some((params, main_3mf))
    }

    fn build_cloud_print_params(&self) -> CloudPrintParams {
        let use_ams = self.print_modal.use_ams;
        let ams_mapping = self.print_modal.ams_mapping();
        let ams_mapping2: Vec<AmsSlotPair> = ams_mapping
            .iter()
            .map(|&idx| AmsSlotPair::from_linear_index(idx))
            .collect();
        let nozzle_mapping = self
            .print_modal
            .nozzle_mapping_for_machine(self.machine.supports_nozzle_rack());
        let project_name = if !self.project_meta.title.trim().is_empty()
            && self.project_meta.title != "Untitled Project"
        {
            self.project_meta.title.clone()
        } else {
            self.project_file
                .as_ref()
                .and_then(|p| p.file_stem())
                .and_then(|s| s.to_str())
                .map(String::from)
                .unwrap_or_else(|| self.plate_label())
        };
        let plate_index = (self.plate + 1) as u32;
        let remote_filename = format!(
            "{}_plate_{plate_index}.gcode.3mf",
            sanitize_file_stem(&project_name)
        );
        let bed_type = if self.settings.curr_bed_type.trim().is_empty() {
            "auto".to_string()
        } else {
            self.settings.curr_bed_type.clone()
        };
        CloudPrintParams {
            dev_id: self.serial.clone(),
            dev_ip: self.host.clone(),
            access_code: self.access_code.clone(),
            project_name: project_name.clone(),
            task_name: format!("{project_name} ({})", self.plate_label()),
            remote_filename,
            plate_index,
            use_ams,
            ams_mapping,
            ams_mapping2,
            nozzle_mapping,
            bed_type,
            bed_leveling: self.project_opts.bed_leveling,
            auto_bed_leveling: i32::from(self.project_opts.bed_leveling),
            flow_cali: self.project_opts.flow_cali,
            auto_flow_cali: i32::from(self.project_opts.flow_cali),
            vibration_cali: self.project_opts.vibration_cali,
            layer_inspect: self.project_opts.layer_inspect,
            timelapse: self.project_opts.timelapse,
            timelapse_use_internal: self.print_modal.timelapse_use_internal,
            ext_change_assist: self.print_modal.ext_change_assist,
            auto_offset_cali: self.print_modal.nozzle_offset_cali.to_wire(),
            extrude_cali_manual_mode: self.print_modal.pa_cali_mode.to_wire(),
            slicer_uid: elysian_protocol::slicer_device_id(),
            try_emmc_print: true,
            force_ftps: false,
            fun_hex: if self.machine.fun == 0 {
                None
            } else {
                Some(format!("{:x}", self.machine.fun))
            },
            ..CloudPrintParams::default()
        }
    }

    fn dispatch_confirmed_print(&mut self) -> Task<Message> {
        // Printing sends ONLY the active target plate being printed (never unrelated cached plates).
        let Some(sliced_input) = self.build_sliced_3mf_for_scope(ExportPlatesScope::CurrentPlate)
        else {
            self.status = "slice before send".into();
            return Task::none();
        };
        let policy = self.print_modal.transport;
        let host = self.host.clone();
        let code = self.access_code.clone();
        let serial = self.serial.clone();
        let has_bearer = self.has_bearer;
        let params = self.build_cloud_print_params();
        let lan_ready = !host.is_empty() && !code.is_empty();
        let lan_developer_mode = self.prefs_state.prefs.lan_developer_mode;
        let lan_tls_pinning = self.prefs_state.prefs.lan_tls_pinning;

        match policy {
            PrintTransportPolicy::LanOnly if !lan_ready => {
                self.status = "printer IP and LAN access code required".into();
                return Task::none();
            }
            PrintTransportPolicy::CloudOnly if !has_bearer => {
                self.status = "cloud upload needs a Bearer token (Import Studio or login)".into();
                return Task::none();
            }
            PrintTransportPolicy::TryLanFirst if !lan_ready && !has_bearer => {
                self.status = "configure LAN printer or cloud login before sending".into();
                return Task::none();
            }
            _ => {}
        }

        self.status = match policy {
            PrintTransportPolicy::LanOnly => format!("LAN :6000 / FTPS + MQTT to {host}…"),
            PrintTransportPolicy::CloudOnly => "cloud upload (/user/project + /my/task)…".into(),
            PrintTransportPolicy::TryLanFirst => {
                if lan_ready {
                    format!("LAN :6000 + MQTT to {host} (cloud fallback)…")
                } else {
                    "cloud upload (/user/project + /my/task)…".into()
                }
            }
        };

        Task::perform(
            async move {
                let main_3mf = pack_sliced_3mf(&sliced_input).map_err(|e| e.to_string())?;
                let config_3mf = pack_config_3mf(&sliced_input).ok();
                let dir = elysian_protocol::default_config_dir();
                let lan_backend = if lan_ready {
                    let creds = if lan_developer_mode {
                        Default::default()
                    } else {
                        elysian_protocol::load_from_dir(&dir).unwrap_or_default()
                    };
                    let _ = lan_tls_pinning;
                    Some(
                        LanBackend::new(host, code)
                            .with_serial(serial.clone())
                            .with_credentials(creds)
                            .with_ams_mapping(params.ams_mapping.clone()),
                    )
                } else {
                    None
                };
                let cloud_api = if has_bearer {
                    CloudApi::from_config_dir_auto_refresh(&dir).ok()
                } else {
                    None
                };
                start_print_with_policy(
                    policy,
                    lan_backend.as_ref(),
                    cloud_api.as_ref(),
                    &params,
                    &main_3mf,
                    config_3mf.as_deref(),
                )
                .await
                .map(|_| ())
                .map_err(|err| err.to_string())
            },
            Message::Sent,
        )
    }

    fn handle_prefs_msg(&mut self, msg: prefs::PrefsMsg) -> Task<Message> {
        use prefs::PrefsMsg;
        match msg {
            PrefsMsg::Open => {
                self.close_all_menus();
                self.prefs_state
                    .refresh_tls_status(&self.serial, !self.access_code.is_empty());
                self.prefs_state.begin_open();
            }
            PrefsMsg::Close => {
                let reverted = self.prefs_state.cancel_and_revert();
                self.apply_ui_prefs(&reverted);
            }
            PrefsMsg::Appearance(a) => {
                self.prefs_state.prefs.appearance = a;
                theme::set_active(a);
                self.close_all_menus();
            }
            PrefsMsg::ShowAxes(v) => {
                self.prefs_state.prefs.show_axes = v;
                self.show_axes = v;
                self.sync_gizmo();
            }
            PrefsMsg::ShowGrid(v) => {
                self.prefs_state.prefs.show_grid = v;
                self.scene.show_grid = v;
                self.close_all_menus();
            }
            PrefsMsg::DefaultTransport(t) => {
                self.prefs_state.prefs.default_transport = t;
                self.send_via = match t {
                    prefs::TransportPref::CloudOnly => SendVia::CloudUpload,
                    _ => SendVia::LanFtps,
                };
            }
            PrefsMsg::LanDeveloperMode(v) => self.prefs_state.prefs.lan_developer_mode = v,
            PrefsMsg::LanTlsPinning(v) => self.prefs_state.prefs.lan_tls_pinning = v,
            PrefsMsg::AutoSlice(v) => self.prefs_state.prefs.auto_slice = v,
            PrefsMsg::SliceThreads(n) => self.prefs_state.prefs.slice_threads = n,
            PrefsMsg::CameraAutoStart(v) => self.prefs_state.prefs.camera_auto_start = v,
            PrefsMsg::Units(u) => self.prefs_state.prefs.units = u,
            PrefsMsg::ResetDefaults => {
                let defaults = prefs::UiPrefs::default();
                self.prefs_state.prefs = defaults.clone();
                self.apply_ui_prefs(&defaults);
            }
            PrefsMsg::SaveAndClose => {
                self.prefs_state.commit_and_close();
                let current = self.prefs_state.prefs.clone();
                self.apply_ui_prefs(&current);
                self.save_ui_prefs();
                self.push_toast("Preferences saved to ui_prefs.json.".into());
            }
        }
        Task::none()
    }

    fn apply_ui_prefs(&mut self, prefs: &prefs::UiPrefs) {
        theme::set_active(prefs.appearance);
        self.show_axes = prefs.show_axes;
        self.scene.show_grid = prefs.show_grid;
        self.send_via = match prefs.default_transport {
            prefs::TransportPref::CloudOnly => SendVia::CloudUpload,
            _ => SendVia::LanFtps,
        };
        self.sync_gizmo();
    }

    fn handle_project_msg(&mut self, msg: ProjectMsg) -> Task<Message> {
        match msg {
            ProjectMsg::Title(s) => self.project_meta.title = s,
            ProjectMsg::Author(s) => self.project_meta.author = s,
            ProjectMsg::Description(s) => self.project_meta.description = s,
            ProjectMsg::License(s) => self.project_meta.license = s,
            ProjectMsg::Notes(s) => self.project_meta.notes = s,
            ProjectMsg::OpenPlatePrepare(i) => {
                self.set_plate(i);
                self.workspace = Workspace::Prepare;
                self.sync_keep_solid();
            }
            ProjectMsg::OpenPlatePreview(i) => {
                self.set_plate(i);
                self.workspace = Workspace::Preview;
                self.sync_keep_solid();
                if self.last_gcode.is_none()
                    && self.model.is_some()
                    && !self.busy
                    && self.prefs_state.prefs.auto_slice
                {
                    return self.slice_current();
                }
            }
        }
        Task::none()
    }

    pub(crate) fn is_printer_actively_printing(&self) -> bool {
        matches!(
            self.machine.gcode_state.to_ascii_uppercase().as_str(),
            "RUNNING" | "PREPARE" | "PAUSE" | "SLICING"
        )
    }

    fn build_calibration_from_state(&self) -> elysian_model::CalibrationBuild {
        let cal = &self.calibration;
        let parse_f32 = |s: &str, def: f32| s.trim().parse::<f32>().unwrap_or(def);
        let parse_i32 = |s: &str, def: i32| s.trim().parse::<i32>().unwrap_or(def);
        match cal.active_kind {
            CalibrationKind::FlowDynamics => build_pa_calibration(
                parse_f32(&cal.pa_start, 0.0),
                parse_f32(&cal.pa_end, 0.08),
                parse_f32(&cal.pa_step, 0.005).max(0.001),
            ),
            CalibrationKind::FlowRatePass1 => {
                build_flow_rate_coupons(1, parse_f32(&cal.flow_ratio, 0.98))
            }
            CalibrationKind::FlowRatePass2 => {
                build_flow_rate_coupons(2, parse_f32(&cal.flow_ratio, 0.98))
            }
            CalibrationKind::MaxVolumetric => build_max_volumetric_tower(
                parse_f32(&cal.vol_start, 5.0),
                parse_f32(&cal.vol_end, 25.0),
                parse_f32(&cal.vol_step, 1.0).max(0.5),
            ),
            CalibrationKind::TempTower => build_temp_tower(
                parse_i32(&cal.temp_start, 230),
                parse_i32(&cal.temp_end, 190),
                parse_i32(&cal.temp_step, 5).abs().max(1),
            ),
            CalibrationKind::Retraction => build_retraction_towers(
                parse_f32(&cal.retract_start, 0.2),
                parse_f32(&cal.retract_end, 2.0),
                parse_f32(&cal.retract_step, 0.2).max(0.05),
            ),
        }
    }

    fn handle_calibration_msg(&mut self, msg: CalibrationMsg) -> Task<Message> {
        match msg {
            CalibrationMsg::SelectKind(k) => {
                self.calibration.active_kind = k;
                self.calibration.status_note = format!("Selected {}", k.short_label());
            }
            CalibrationMsg::PaStart(s) => self.calibration.pa_start = s,
            CalibrationMsg::PaEnd(s) => self.calibration.pa_end = s,
            CalibrationMsg::PaStep(s) => self.calibration.pa_step = s,
            CalibrationMsg::FlowRatio(s) => self.calibration.flow_ratio = s,
            CalibrationMsg::VolStart(s) => self.calibration.vol_start = s,
            CalibrationMsg::VolEnd(s) => self.calibration.vol_end = s,
            CalibrationMsg::VolStep(s) => self.calibration.vol_step = s,
            CalibrationMsg::TempStart(s) => self.calibration.temp_start = s,
            CalibrationMsg::TempEnd(s) => self.calibration.temp_end = s,
            CalibrationMsg::TempStep(s) => self.calibration.temp_step = s,
            CalibrationMsg::RetractStart(s) => self.calibration.retract_start = s,
            CalibrationMsg::RetractEnd(s) => self.calibration.retract_end = s,
            CalibrationMsg::RetractStep(s) => self.calibration.retract_step = s,
            CalibrationMsg::GeneratePlate => {
                let mut build = self.build_calibration_from_state();
                let bed = self.settings.bed_shape();
                build.model.place_on_bed_if_needed(&bed);
                let obj_count = build.model.objects.len();
                let band_count = build.z_bands.len();
                self.calibration_layer_gcode = if build.layer_change_gcode.trim().is_empty() {
                    None
                } else {
                    Some(build.layer_change_gcode)
                };
                self.project_meta.title = build.title.clone();
                self.model = Some(Arc::new(build.model));
                self.plate = 0;
                self.selected_object = 0;
                self.selected_volume = 0;
                self.plate_slice_cache.clear();
                self.last_gcode = None;
                self.mark_slice_dirty();
                self.sync_scene_mesh_now();
                self.scene.frame_contents();
                self.workspace = Workspace::Prepare;
                self.sync_keep_solid();
                let note = format!(
                    "Generated {} ({obj_count} object(s), {band_count} Z-band(s)) — {}",
                    build.title, build.summary
                );
                self.calibration.status_note = note.clone();
                self.push_toast(note);
            }
            CalibrationMsg::RequestPrinterCalibration { bitmask, label } => {
                if self.is_printer_actively_printing() {
                    let note = format!(
                        "Blocked: printer is currently {} — wait until idle before running {label}.",
                        self.machine.gcode_state
                    );
                    self.calibration.status_note = note.clone();
                    self.push_toast(note);
                    return Task::none();
                }
                let lan_ready = !self.host.is_empty() && !self.access_code.is_empty();
                if !lan_ready && (!self.has_bearer || self.serial.is_empty()) {
                    self.calibration.status_note =
                        "Connect a LAN or Cloud printer on the Device tab first.".into();
                    self.push_toast(self.calibration.status_note.clone());
                    return Task::none();
                }
                self.calibration_confirm = Some((bitmask, label));
            }
            CalibrationMsg::CancelPrinterCalibration => {
                self.calibration_confirm = None;
            }
            CalibrationMsg::ConfirmPrinterCalibration => {
                if let Some((bitmask, _label)) = self.calibration_confirm.take() {
                    return self.send_printer_calibration(bitmask);
                }
            }
            CalibrationMsg::RunPrinterCalibration(bitmask) => {
                if self.is_printer_actively_printing() {
                    let note = format!(
                        "Blocked: printer is currently {} — wait until idle.",
                        self.machine.gcode_state
                    );
                    self.calibration.status_note = note.clone();
                    self.push_toast(note);
                    return Task::none();
                }
                return self.send_printer_calibration(bitmask);
            }
        }
        Task::none()
    }

    fn send_printer_calibration(&mut self, bitmask: u32) -> Task<Message> {
        let lan_ready = !self.host.is_empty() && !self.access_code.is_empty();
        if !lan_ready && (!self.has_bearer || self.serial.is_empty()) {
            self.calibration.status_note =
                "Connect a LAN or Cloud printer on the Device tab first.".into();
            self.push_toast(self.calibration.status_note.clone());
            return Task::none();
        }
        let host = self.host.clone();
        let code = self.access_code.clone();
        let serial = self.serial.clone();
        let mut cloud_session = self.cloud_session.clone();
        cloud_session.serial = serial.clone();
        self.calibration.status_note =
            format!("Connecting & sending printer calibration (mask 0x{bitmask:02X})…");
        let payload = elysian_protocol::mqtt::calibration(
            elysian_protocol::mqtt::next_sequence_id(),
            bitmask,
        );
        Task::perform(
            async move {
                let dir = elysian_protocol::default_config_dir();
                let mut cfg = SessionConfig::new(serial);
                if !host.is_empty() && !code.is_empty() {
                    cfg.lan_host = Some(host);
                    cfg.lan_access_code = Some(code);
                }
                if cloud_session.has_bearer() {
                    cfg.cloud = Some(cloud_session);
                } else {
                    cfg.cloud = load_cloud_session(&dir).ok();
                }
                cfg.credentials = elysian_protocol::load_from_dir(&dir).unwrap_or_default();
                cfg.config_dir = dir;
                let session = MqttSession::spawn(cfg);
                let conn_res = session
                    .wait_connected(std::time::Duration::from_secs(6))
                    .await;
                let res = match conn_res {
                    Ok(()) => session
                        .publish(payload, std::time::Duration::from_secs(5))
                        .await
                        .map(|_| format!("Calibration 0x{bitmask:02X} sent"))
                        .map_err(|e| e.to_string()),
                    Err(e) => Err(format!("MQTT connect timed out: {e}")),
                };
                session.shutdown().await;
                res
            },
            Message::PrintControl,
        )
    }

    fn handle_key_shortcut(&mut self, action: KeyAction) -> Task<Message> {
        match action {
            KeyAction::Escape => {
                if self.show_shortcuts_modal {
                    self.show_shortcuts_modal = false;
                } else if self.show_about_modal {
                    self.show_about_modal = false;
                } else if self.calibration_confirm.is_some() {
                    self.calibration_confirm = None;
                } else if self.prefs_state.open {
                    let reverted = self.prefs_state.cancel_and_revert();
                    self.apply_ui_prefs(&reverted);
                } else if self.print_modal.open {
                    self.print_modal.open = false;
                } else if self.file_menu_open
                    || self.edit_menu_open
                    || self.view_menu_open
                    || self.help_menu_open
                    || self.slice_menu_open
                    || self.print_menu_open
                    || self.context_menu.is_some()
                {
                    self.close_all_menus();
                } else if self.slice_progress.is_some() {
                    return self.update(Message::CancelSlice);
                } else {
                    self.paint_kind = None;
                    self.close_all_prepare_tools();
                    self.scene.paint_stroke_mode = false;
                    self.scene.tool = PlaterTool::Orbit;
                    self.sync_gizmo();
                    self.refresh_paint_overlay();
                }
            }
            KeyAction::ToolMove => {
                if self.workspace == Workspace::Prepare {
                    return self.update(Message::PlaterTool(PlaterTool::Move));
                }
            }
            KeyAction::ToolRotate => {
                if self.workspace == Workspace::Prepare {
                    return self.update(Message::PlaterTool(PlaterTool::Rotate));
                }
            }
            KeyAction::ToolScale => {
                if self.workspace == Workspace::Prepare {
                    return self.update(Message::PlaterTool(PlaterTool::Scale));
                }
            }
            KeyAction::LayOnFace => {
                if self.workspace == Workspace::Prepare {
                    return self.update(Message::PlaterTool(PlaterTool::LayOnFace));
                }
            }
            KeyAction::ToolCut => {
                if self.workspace == Workspace::Prepare {
                    return self.update(Message::PrepareExt(
                        prepare_ext::PrepareExtMsg::ToggleToolPanel(
                            prepare_ext::PrepareToolPanel::Cut,
                        ),
                    ));
                }
            }
            KeyAction::ToolPaint => {
                if self.workspace == Workspace::Prepare {
                    return self.update(Message::PrepareExt(
                        prepare_ext::PrepareExtMsg::ToggleToolPanel(
                            prepare_ext::PrepareToolPanel::ColorPaint,
                        ),
                    ));
                }
            }
            KeyAction::ToolSupportPaint => {
                if self.workspace == Workspace::Prepare {
                    return self.update(Message::PaintSupport);
                }
            }
            KeyAction::ToolSeamPaint => {
                if self.workspace == Workspace::Prepare {
                    return self.update(Message::PaintSeam);
                }
            }
            KeyAction::ToolMeasure => {
                if self.workspace == Workspace::Prepare {
                    return self.update(Message::PrepareExt(
                        prepare_ext::PrepareExtMsg::ToggleToolPanel(
                            prepare_ext::PrepareToolPanel::Measure,
                        ),
                    ));
                }
            }
            KeyAction::Arrange => {
                if self.workspace == Workspace::Prepare {
                    return self.update(Message::Arrange);
                }
            }
            KeyAction::Copy => {
                if self.workspace == Workspace::Prepare {
                    return self.update(Message::CopySelected);
                }
            }
            KeyAction::Paste => {
                if self.workspace == Workspace::Prepare {
                    return self.update(Message::PasteSelected);
                }
            }
            KeyAction::SelectAll => {
                if self.workspace == Workspace::Prepare {
                    return self.update(Message::SelectAllObjects);
                }
            }
            KeyAction::DeleteSelected => {
                if self.workspace == Workspace::Prepare {
                    return self.update(Message::PrepareExt(
                        prepare_ext::PrepareExtMsg::DeleteSelectedObject,
                    ));
                }
            }
            KeyAction::Undo => {
                if self.workspace == Workspace::Prepare {
                    return self.update(Message::PrepareExt(prepare_ext::PrepareExtMsg::Undo));
                }
            }
            KeyAction::Redo => {
                if self.workspace == Workspace::Prepare {
                    return self.update(Message::PrepareExt(prepare_ext::PrepareExtMsg::Redo));
                }
            }
            KeyAction::CameraPreset(view) => {
                if matches!(self.workspace, Workspace::Prepare | Workspace::Preview) {
                    return self.update(Message::CameraView(view));
                }
            }
            KeyAction::CameraBottom => {
                if matches!(self.workspace, Workspace::Prepare | Workspace::Preview) {
                    return self.update(Message::CameraBottom);
                }
            }
            KeyAction::StepLayer(delta) => {
                if self.workspace == Workspace::Preview {
                    self.preview_pane
                        .update(preview_pane::PreviewMsg::StepLayer(delta), &mut self.scene);
                }
            }
            KeyAction::StepMove(delta) => {
                if self.workspace == Workspace::Preview {
                    self.preview_pane
                        .update(preview_pane::PreviewMsg::StepMove(delta), &mut self.scene);
                }
            }
            KeyAction::TogglePlayback => {
                if self.workspace == Workspace::Preview {
                    self.preview_pane
                        .update(preview_pane::PreviewMsg::TogglePlayback, &mut self.scene);
                }
            }
        }
        Task::none()
    }

    #[allow(dead_code)]
    fn build_slice_job(&self) -> SliceJob {
        let settings = self.settings.clone();
        if let Some(model) = &self.model {
            let indices: Vec<usize> = model.plate_object_indices(self.plate);
            if settings.print_sequence_by_object() && indices.len() > 1 {
                let objects = indices
                    .iter()
                    .filter_map(|&i| model.objects.get(i).map(|obj| obj.volumes_or_mesh()))
                    .collect();
                return SliceJob {
                    settings,
                    mesh: self.scene.mesh.clone(),
                    volumes: None,
                    objects: Some(objects),
                };
            }
            let vols = model.world_volumes_for_plate(self.plate);
            if vols.len() > 1
                || vols
                    .iter()
                    .any(elysian_model::ModelVolume::needs_volume_slice)
            {
                return SliceJob {
                    settings,
                    mesh: self.scene.mesh.clone(),
                    volumes: Some(vols),
                    objects: None,
                };
            }
        }
        SliceJob {
            settings,
            mesh: self.scene.mesh.clone(),
            volumes: None,
            objects: None,
        }
    }

    fn apply_slice_outcome(&mut self, outcome: SliceOutcome) -> Task<Message> {
        match outcome {
            SliceOutcome::Single {
                result,
                backend,
                settings,
            } => self.finish_slice(&settings, result, backend.as_str()),
            SliceOutcome::Objects { results, settings } => self.finish_objects(&settings, results),
        }
    }

    fn finish_slice(
        &mut self,
        settings: &SliceSettings,
        result: elysian_slicer::SliceResult,
        backend: &str,
    ) -> Task<Message> {
        match write_gcode(settings, &result) {
            Ok(gcode) => {
                self.estimated_seconds = parse_gcode(&gcode).estimated_seconds;
                self.last_gcode = Some(gcode);
            }
            Err(err) => {
                self.status = format!("gcode failed: {err}");
                return Task::none();
            }
        }
        let support = result
            .layers
            .iter()
            .filter(|l| !l.support.is_empty() || !l.support_interface.is_empty())
            .count();
        self.status = format!(
            "sliced {} layers @ {}mm ({backend}; skirt {} · support {})",
            result.layers.len(),
            settings.layer_height_mm,
            result.layers.first().map(|l| l.skirt.len()).unwrap_or(0),
            support
        );
        self.scene
            .set_toolpaths(ToolpathBuffer::from_slice(&result));
        self.workspace = Workspace::Preview;
        self.sync_keep_solid();
        Task::none()
    }

    fn finish_objects(
        &mut self,
        settings: &SliceSettings,
        results: Vec<elysian_slicer::SliceResult>,
    ) -> Task<Message> {
        match write_gcode_for_objects(settings, &results) {
            Ok(gcode) => {
                self.estimated_seconds = parse_gcode(&gcode).estimated_seconds;
                self.last_gcode = Some(gcode);
            }
            Err(err) => {
                self.status = format!("gcode failed: {err}");
                return Task::none();
            }
        }
        let mut merged = elysian_slicer::SliceResult { layers: Vec::new() };
        for result in &results {
            merged.layers.extend(result.layers.iter().cloned());
        }
        self.status = format!(
            "sliced {} objects · {} layers (by object)",
            results.len(),
            merged.layers.len()
        );
        self.scene
            .set_toolpaths(ToolpathBuffer::from_slice(&merged));
        self.workspace = Workspace::Preview;
        self.sync_keep_solid();
        Task::none()
    }

    fn paint_pick(&mut self, ndc_x: f32, ndc_y: f32, aspect: f32) {
        let Some(kind) = self.paint_kind else {
            return;
        };
        let (origin, dir) = self.scene.camera.ray_from_ndc(ndc_x, ndc_y, aspect);
        let Some(hit) = self.scene.pick_triangle(origin, dir) else {
            self.status = "no triangle under cursor".into();
            return;
        };
        if self.model.is_none() {
            self.model = Some(Arc::new(Model::from_mesh(
                "viewport",
                self.scene.mesh.clone(),
            )));
        }
        let idx = self.scene.mesh.indices[hit];
        let [a, b, c] = self.scene.mesh.triangle(idx);
        let centroid = (a + b + c) / 3.0;
        let tris = if self.brush_mm > 0.51 {
            let mut near = self.scene.triangles_near(centroid, self.brush_mm);
            if !near.contains(&hit) {
                near.push(hit);
            }
            near
        } else {
            vec![hit]
        };
        let paint = if self.paint_blocker {
            TrianglePaint::Blocker
        } else {
            TrianglePaint::Enforcer
        };
        let mut painted = 0usize;
        for tri in tris {
            if self.paint_one(kind, tri, paint) {
                painted += 1;
            }
        }
        self.refresh_paint_overlay();
        self.status = if painted > 0 {
            format!("painted {kind:?} x{painted} — Slice to apply")
        } else {
            format!("triangle {hit} not on a model volume")
        };
    }

    fn paint_one(&mut self, kind: PaintKind, tri: usize, paint: TrianglePaint) -> bool {
        let plate = self.plate;
        let Some(model) = self.model_mut() else {
            return false;
        };
        let plate_indices = model.plate_object_indices(plate);
        let mut remaining = tri;
        for obj_idx in plate_indices {
            let Some(obj) = model.objects.get_mut(obj_idx) else {
                continue;
            };
            if obj.volumes.is_empty() {
                obj.volumes = obj.volumes_or_mesh();
            }
            for vol in &mut obj.volumes {
                if vol.hidden {
                    continue;
                }
                let n = vol.mesh.indices.len();
                if remaining >= n {
                    remaining -= n;
                    continue;
                }
                match kind {
                    PaintKind::Support => {
                        if vol.triangle_support.len() < n {
                            vol.triangle_support = vec![TrianglePaint::None; n];
                        }
                        vol.triangle_support[remaining] = paint;
                    }
                    PaintKind::Seam => {
                        if vol.triangle_seam.len() < n {
                            vol.triangle_seam = vec![TrianglePaint::None; n];
                        }
                        vol.triangle_seam[remaining] = paint;
                    }
                    PaintKind::Fuzzy => {
                        if vol.triangle_fuzzy_skin.len() < n {
                            vol.triangle_fuzzy_skin = vec![TrianglePaint::None; n];
                        }
                        vol.triangle_fuzzy_skin[remaining] = paint;
                    }
                }
                return true;
            }
        }
        false
    }

    #[allow(dead_code)]
    fn plate_buttons(&self) -> Element<'_, Message> {
        let n = self
            .model
            .as_ref()
            .map(|m| m.plates.len().max(1))
            .unwrap_or(1);
        let muted = theme::text_muted_color();
        let mut r = row![];
        for i in 0..n {
            let active = i == self.plate;
            let name = self
                .model
                .as_ref()
                .and_then(|m| m.plates.get(i))
                .map(|p| p.name.clone())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| format!("{}", i + 1));
            let fg = if active { iced::Color::WHITE } else { muted };
            r = r.push(
                button(text(name).size(12).color(fg))
                    .padding([3, 8])
                    .style(move |_, status| theme::process_tab(active, status))
                    .on_press(Message::Plate(i)),
            );
        }
        r.spacing(4).into()
    }

    #[allow(dead_code)]
    fn object_panel(&self) -> Element<'_, Message> {
        let Some(model) = &self.model else {
            return text("cube").size(12).into();
        };
        if model.objects.is_empty() {
            return text("—").size(12).into();
        }
        let mut col = column![];
        for (i, obj) in model.objects.iter().enumerate() {
            let name = if obj.name.is_empty() {
                format!("object {}", i + 1)
            } else {
                obj.name.clone()
            };
            col = col.push(tree_chip(
                name,
                i == self.selected_object,
                Message::SelectObject(i),
            ));
            if i != self.selected_object {
                continue;
            }
            for (vi, vol) in obj.volumes.iter().enumerate() {
                let extruder = vol
                    .config
                    .get("extruder")
                    .cloned()
                    .unwrap_or_else(|| "—".into());
                let vol_name = if vol.name.is_empty() {
                    format!("v{}", vi + 1)
                } else {
                    vol.name.clone()
                };
                let hidden = if vol.hidden { " (hidden)" } else { "" };
                col = col.push(tree_chip(
                    format!(
                        "  · {} {vol_name} ext {extruder}{hidden}",
                        vol.volume_type.as_str()
                    ),
                    vi == self.selected_volume,
                    Message::SelectVolume(vi),
                ));
            }
            if let Some(vol) = obj.volumes.get(self.selected_volume) {
                col = col.push(
                    checkbox(vol.hidden)
                        .label("Hide volume")
                        .on_toggle(Message::HideVolume)
                        .style(theme::tick),
                );
            }
        }
        col.spacing(4).into()
    }

    fn apply_named_profile(&mut self, kind: BblProfileKind, name: &str) {
        let path = match kind {
            BblProfileKind::Process => self
                .process_profiles
                .iter()
                .find(|p| p.name == name)
                .map(|p| p.path.clone()),
            BblProfileKind::Filament => self.filament_path(FilamentSource::System, name),
            BblProfileKind::Machine => self
                .machine_profiles
                .iter()
                .find(|p| p.name == name)
                .map(|p| p.path.clone()),
        };
        let Some(path) = path else {
            self.status = format!("no {name} profile");
            return;
        };
        match overlay_bbl_profile(&mut self.settings, &path) {
            Ok(()) => {
                match kind {
                    BblProfileKind::Process => self.process_name = Some(name.to_string()),
                    BblProfileKind::Filament => {
                        self.filament_name = Some(name.to_string());
                        if let Some(slot) = self.filament_slots.get_mut(self.active_filament) {
                            slot.name = name.to_string();
                            slot.source = FilamentSource::System;
                            if !self.settings.filament_colour.is_empty() {
                                slot.colour = self.settings.filament_colour.clone();
                            }
                        }
                    }
                    BblProfileKind::Machine => {
                        self.machine_name = Some(name.to_string());
                        self.apply_bed_from_settings();
                    }
                }
                self.status = format!("overlay {}", path.display());
            }
            Err(err) => self.status = format!("profile: {err}"),
        }
    }

    fn begin_work(&mut self, status: &str) -> bool {
        if self.busy {
            self.status = "busy…".into();
            false
        } else {
            self.busy = true;
            self.status = status.into();
            true
        }
    }

    fn begin_open(&mut self, path: PathBuf, apply_settings: bool, status: &str) -> Task<Message> {
        self.close_all_menus();
        self.workspace = Workspace::Prepare;
        self.sync_keep_solid();
        if apply_settings {
            self.project_file = Some(path.clone());
        }
        if !self.begin_work(status) {
            return Task::none();
        }
        self.load_gen = self.load_gen.wrapping_add(1);
        let gen = self.load_gen;
        self.load_progress = Some(LoadProgress {
            label: LoadStage::OpenArchive.label(),
            fraction: LoadStage::OpenArchive.fraction(),
        });
        self.scene.set_solids(Vec::new());
        let job = LoadJob {
            gen,
            path,
            apply_settings,
            append: false,
            bed: self.scene.bed.clone(),
        };
        Task::stream(load_model_stream(job))
    }

    fn begin_import_append(&mut self, path: PathBuf) -> Task<Message> {
        self.close_all_menus();
        self.workspace = Workspace::Prepare;
        self.sync_keep_solid();
        if !self.begin_work("importing model…") {
            return Task::none();
        }
        self.load_gen = self.load_gen.wrapping_add(1);
        let gen = self.load_gen;
        self.load_progress = Some(LoadProgress {
            label: LoadStage::OpenArchive.label(),
            fraction: LoadStage::OpenArchive.fraction(),
        });
        let job = LoadJob {
            gen,
            path,
            apply_settings: false,
            append: true,
            bed: self.scene.bed.clone(),
        };
        Task::stream(load_model_stream(job))
    }

    fn sync_keep_solid(&mut self) {
        self.scene.keep_solid = self.workspace != Workspace::Preview
            || self.paint_kind.is_some()
            || !self.scene.paint_overlay.is_empty();
    }

    fn remember_recent(&mut self, path: PathBuf) {
        self.recent_models.retain(|p| p != &path);
        self.recent_models.insert(0, path);
        self.recent_models.truncate(8);
        self.save_recents();
        self.refresh_recent_thumbs();
    }

    fn recents_path() -> PathBuf {
        elysian_protocol::default_config_dir().join("recent_projects.json")
    }

    fn load_recents(&mut self) {
        if let Ok(bytes) = std::fs::read(Self::recents_path()) {
            if let Ok(paths) = serde_json::from_slice::<Vec<PathBuf>>(&bytes) {
                for p in paths {
                    if p.exists() && !self.recent_models.contains(&p) {
                        self.recent_models.push(p);
                    }
                }
            }
        }
        self.recent_models.truncate(12);
        self.refresh_recent_thumbs();
    }

    fn refresh_recent_thumbs(&mut self) {
        let mut keep = HashMap::new();
        for path in &self.recent_models {
            let mtime = file_mtime(path);
            let key = (path.clone(), mtime);
            if let Some(handle) = self.recent_thumbs.remove(&key) {
                keep.insert(key, handle);
                continue;
            }
            if !is_project_3mf(path) {
                continue;
            }
            if let Ok(Some(png)) = read_3mf_thumbnail(path) {
                if let Some(handle) = png_to_handle(&png) {
                    keep.insert(key, handle);
                }
            }
        }
        self.recent_thumbs = keep;
    }

    fn recent_thumb(&self, path: &std::path::Path) -> Option<iced::widget::image::Handle> {
        let mtime = file_mtime(path);
        self.recent_thumbs
            .get(&(path.to_path_buf(), mtime))
            .cloned()
    }

    fn ui_prefs_path() -> PathBuf {
        prefs::UiPrefs::default_path()
    }

    fn load_ui_prefs(&mut self) {
        let loaded = prefs::UiPrefs::load_from(&Self::ui_prefs_path());
        self.apply_ui_prefs(&loaded);
        self.prefs_state.prefs = loaded;
    }

    fn save_ui_prefs(&self) {
        if self.gui_test_mode {
            return;
        }
        let mut copy = self.prefs_state.prefs.clone();
        copy.show_axes = self.show_axes;
        let _ = copy.save_to(&Self::ui_prefs_path());
    }

    fn save_recents(&self) {
        if self.gui_test_mode {
            return;
        }
        let path = Self::recents_path();
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if let Ok(json) = serde_json::to_vec_pretty(&self.recent_models) {
            let _ = std::fs::write(path, json);
        }
    }

    fn new_project(&mut self) -> Task<Message> {
        self.model = Some(Arc::new(elysian_model::Model {
            objects: Vec::new(),
            plates: vec![elysian_model::PartPlate {
                name: "Plate 1".into(),
                object_indices: Vec::new(),
                locked: false,
            }],
            settings: None,
        }));
        self.project_file = None;
        self.project_meta = ProjectMeta::default();
        self.calibration_layer_gcode = None;
        self.last_gcode = None;
        self.plate_slice_cache.clear();
        self.plate_dirty_gens.clear();
        self.prepare_ext.on_model_replaced();
        self.mark_slice_dirty();
        self.estimated_seconds = None;
        self.plate = 0;
        self.selected_object = 0;
        self.selected_volume = 0;
        self.scene.set_mesh(elysian_geom::TriangleMesh {
            vertices: Vec::new(),
            indices: Vec::new(),
        });
        self.sync_solid_styles();
        self.workspace = Workspace::Prepare;
        self.sync_keep_solid();
        self.load_progress = None;
        self.status = "new project".into();
        Task::none()
    }

    fn save_project(&self, save_as: bool) -> Task<Message> {
        if self.model.is_none() {
            return Task::none();
        }
        if !save_as {
            if let Some(path) = self.project_file.clone() {
                return self.write_project_to(path);
            }
        }
        let suggested = self
            .project_file
            .as_ref()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            .unwrap_or("project.3mf")
            .to_string();
        Task::perform(pick_save_project_path(suggested), Message::ProjectPicked)
    }

    /// Synchronously build & write a lossless 3MF project (attaching live `self.settings`,
    /// `ProjectMeta`, `filament_slots`, non-destructive transforms, and rendered thumbnail).
    pub fn write_project_blocking(&self, path: &std::path::Path) -> Result<(), String> {
        let Some(model_arc) = self.model.as_ref() else {
            return Err("no model to save".into());
        };
        let mut model = (**model_arc).clone();
        model.settings = Some(self.settings.clone());
        let meta = ProjectMeta3mf {
            title: self.project_meta.title.clone(),
            author: self.project_meta.author.clone(),
            description: self.project_meta.description.clone(),
            license: self.project_meta.license.clone(),
            notes: self.project_meta.notes.clone(),
        };
        let slots: Vec<ProjectFilamentSlot> = self
            .filament_slots
            .iter()
            .enumerate()
            .map(|(idx, s)| ProjectFilamentSlot {
                id: (idx + 1) as u8,
                name: s.name.clone(),
                material: s.filament_type.clone(),
                color: s.colour.clone(),
                ams_unit: s.ams_id,
                ams_slot: s.slot_id,
                nozzle_temp_c: s.overrides.as_ref().map(|ov| f64::from(ov.temperature_c)),
                bed_temp_c: s.overrides.as_ref().map(|ov| f64::from(ov.bed_temp_c)),
                flow_ratio: s.overrides.as_ref().map(|ov| ov.flow_ratio),
            })
            .collect();
        let thumb = self.render_plate_thumbnail_png(self.plate);
        write_project_3mf(path, &model, &meta, &slots, thumb.as_deref()).map_err(|e| e.to_string())
    }

    fn write_project_to(&self, path: PathBuf) -> Task<Message> {
        let Some(model_arc) = self.model.as_ref() else {
            return Task::none();
        };
        let mut model = (**model_arc).clone();
        model.settings = Some(self.settings.clone());
        let meta = ProjectMeta3mf {
            title: self.project_meta.title.clone(),
            author: self.project_meta.author.clone(),
            description: self.project_meta.description.clone(),
            license: self.project_meta.license.clone(),
            notes: self.project_meta.notes.clone(),
        };
        let slots: Vec<ProjectFilamentSlot> = self
            .filament_slots
            .iter()
            .enumerate()
            .map(|(idx, s)| ProjectFilamentSlot {
                id: (idx + 1) as u8,
                name: s.name.clone(),
                material: s.filament_type.clone(),
                color: s.colour.clone(),
                ams_unit: s.ams_id,
                ams_slot: s.slot_id,
                nozzle_temp_c: s.overrides.as_ref().map(|ov| f64::from(ov.temperature_c)),
                bed_temp_c: s.overrides.as_ref().map(|ov| f64::from(ov.bed_temp_c)),
                flow_ratio: s.overrides.as_ref().map(|ov| ov.flow_ratio),
            })
            .collect();
        let thumb = self.render_plate_thumbnail_png(self.plate);
        offload(
            move || {
                write_project_3mf(&path, &model, &meta, &slots, thumb.as_deref())
                    .map_err(|e| e.to_string())?;
                Ok(path)
            },
            Message::ProjectSaved,
        )
    }

    fn apply_loaded_model(&mut self, loaded: LoadedModel) -> Task<Message> {
        if loaded.append {
            // `File -> Import`: append imported objects onto the current build plate
            // without replacing existing project objects, metadata, or settings!
            let bed = self.settings.bed_shape();
            let plate = self.plate;
            let mut imported_objects = loaded.model.objects;
            let added = imported_objects.len();
            if added == 0 {
                self.status = format!("import {} contained no objects", loaded.label);
                return Task::none();
            }
            self.push_undo_snapshot(format!("Import {}", loaded.label));
            let base_idx = {
                let model = self.model.get_or_insert_with(|| {
                    Arc::new(Model {
                        objects: Vec::new(),
                        plates: vec![elysian_model::PartPlate {
                            name: "Plate 1".into(),
                            object_indices: Vec::new(),
                            locked: false,
                        }],
                        settings: None,
                    })
                });
                let model = Arc::make_mut(model);
                if model.plates.is_empty() {
                    model.plates.push(elysian_model::PartPlate {
                        name: "Plate 1".into(),
                        object_indices: Vec::new(),
                        locked: false,
                    });
                }
                while model.plates.len() <= plate {
                    let n = model.plates.len() + 1;
                    model.plates.push(elysian_model::PartPlate {
                        name: format!("Plate {n}"),
                        object_indices: Vec::new(),
                        locked: false,
                    });
                }
                let start = model.objects.len();
                let (cx, cy) = bed.center();
                let offset_step = 18.0f32 * (start as f32 % 4.0);
                for (i, mut obj) in imported_objects.drain(..).enumerate() {
                    if obj.instances.is_empty() {
                        obj.instances.push(elysian_model::Instance::default());
                    }
                    if let Some(aabb) = obj.mesh.aabb() {
                        let c = (aabb.min + aabb.max) * 0.5;
                        for inst in &mut obj.instances {
                            inst.offset.x = cx - c.x + offset_step + (i as f32) * 12.0;
                            inst.offset.y = cy - c.y + offset_step;
                            inst.offset.z = -aabb.min.z;
                        }
                    }
                    let obj_idx = model.objects.len();
                    model.objects.push(obj);
                    model.plates[plate].object_indices.push(obj_idx);
                }
                start
            };
            self.selected_object = base_idx;
            self.selected_volume = 0;
            self.mark_plate_dirty(plate);
            self.sync_scene_mesh();
            self.sync_solid_styles();
            self.refresh_paint_overlay();
            self.sync_gizmo();
            self.fill_xform_edits();
            self.workspace = Workspace::Prepare;
            self.sync_keep_solid();
            self.push_toast(format!(
                "Imported {} ({added} object(s)) onto {}",
                loaded.label,
                self.plate_label()
            ));
            return Task::none();
        }

        self.remember_recent(loaded.path.clone());
        self.workspace = Workspace::Prepare;
        self.sync_keep_solid();
        self.calibration_layer_gcode = None;
        if loaded.apply_settings {
            if let Some(s) = loaded.model.settings.clone() {
                self.settings = s;
            }
            if let Some(meta) = loaded.meta {
                self.project_meta = ProjectMeta {
                    title: if meta.title.is_empty() {
                        loaded.label.clone()
                    } else {
                        meta.title
                    },
                    author: meta.author,
                    description: meta.description,
                    license: if meta.license.is_empty() {
                        "CC BY 4.0".into()
                    } else {
                        meta.license
                    },
                    notes: meta.notes,
                };
            }
            if !loaded.filament_slots.is_empty() {
                self.filament_slots = loaded
                    .filament_slots
                    .into_iter()
                    .map(|fs| {
                        let mut slot = Self::empty_slot();
                        slot.name = if fs.name.is_empty() {
                            "Generic PLA".into()
                        } else {
                            fs.name
                        };
                        slot.filament_type = if fs.material.is_empty() {
                            "PLA".into()
                        } else {
                            fs.material
                        };
                        slot.colour = if fs.color.is_empty() {
                            "#FFFFFFFF".into()
                        } else {
                            slot_colour_hex(&fs.color)
                        };
                        slot.ams_id = fs.ams_unit;
                        slot.slot_id = fs.ams_slot;
                        if fs.nozzle_temp_c.is_some()
                            || fs.bed_temp_c.is_some()
                            || fs.flow_ratio.is_some()
                        {
                            let mut ov = FilamentSlotOverrides::capture_from(&self.settings);
                            if let Some(t) = fs.nozzle_temp_c {
                                ov.temperature_c = t.round().clamp(160.0, 350.0) as u16;
                            }
                            if let Some(b) = fs.bed_temp_c {
                                ov.bed_temp_c = b.round().clamp(0.0, 150.0) as u16;
                            }
                            if let Some(fr) = fs.flow_ratio {
                                ov.flow_ratio = fr;
                            }
                            slot.overrides = Some(ov);
                        }
                        slot
                    })
                    .collect();
                self.active_filament = 0;
                self.sync_filament_map();
            }
        }
        self.plate = 0;
        if loaded.apply_settings {
            self.apply_bed_from_settings();
        }
        self.plate_slice_cache.clear();
        self.plate_dirty_gens.clear();
        self.last_gcode = None;
        self.mark_slice_dirty();
        let tris = loaded.shaded.triangle_count();
        self.object_aabbs = loaded.object_aabbs;
        self.model = Some(Arc::new(loaded.model));
        self.selected_object = 0;
        self.selected_volume = 0;
        let keep = self.scene.keep_solid;
        self.scene.apply_shaded(loaded.shaded);
        self.scene.keep_solid = keep;
        self.needs_display_pack = false;
        self.scene.frame_contents();
        self.sync_solid_styles();
        self.refresh_paint_overlay();
        self.sync_gizmo();
        self.fill_xform_edits();
        let secs = loaded.load_ms as f64 / 1000.0;
        self.status = if loaded.apply_settings {
            format!(
                "loaded {} in {secs:.2}s ({} triangles, {} plates)",
                loaded.label,
                tris,
                self.model
                    .as_ref()
                    .map(|m| m.plates.len().max(1))
                    .unwrap_or(1)
            )
        } else {
            format!(
                "calibration block ({} objects) — Slice with current settings",
                self.model.as_ref().map(|m| m.objects.len()).unwrap_or(0)
            )
        };
        self.sync_keep_solid();
        Task::none()
    }

    fn rewrite_filament_dir() -> PathBuf {
        elysian_protocol::default_config_dir().join("filament")
    }

    fn reload_user_filaments(&mut self) {
        self.user_filaments = list_filament_json_dir(Self::rewrite_filament_dir());
        self.studio_filaments = list_studio_user_filaments();
    }

    fn empty_slot() -> FilamentSlot {
        FilamentSlot {
            name: String::from("Generic PLA"),
            colour: String::from("#FFFFFFFF"),
            source: FilamentSource::System,
            filament_id: String::new(),
            filament_type: String::from("PLA"),
            is_support: false,
            ams_id: None,
            slot_id: None,
            external_id: String::new(),
            spool_id: String::new(),
            overrides: None,
        }
    }

    fn init_filament_slots(&mut self) {
        self.filament_slots = vec![Self::empty_slot()];
        self.active_filament = 0;
        if let Some(spool) = self.inventory.spools.first() {
            self.apply_inventory_spool(0, &spool.id.clone());
        } else if let Some(sku) = self
            .catalog
            .by_external_id("bambulab_pla_jadewhite_1000_175_n")
            .cloned()
            .or_else(|| self.catalog.search("PLA", 1).into_iter().next().cloned())
        {
            self.apply_catalog_sku(0, &sku);
        } else {
            let (name, source) = default_filament_pick(&self.filament_profiles);
            let label = filament::filament_pick_label(source, &name);
            self.apply_filament_slot_preset(0, &label);
        }
        self.sync_filament_map();
    }

    fn filament_path(&self, source: FilamentSource, name: &str) -> Option<PathBuf> {
        let list = match source {
            FilamentSource::System => &self.filament_profiles,
            FilamentSource::User => &self.user_filaments,
            FilamentSource::Studio => &self.studio_filaments,
            FilamentSource::Catalog | FilamentSource::Inventory => return None,
        };
        list.iter()
            .find(|p| p.name == name)
            .map(|p| p.path.clone())
            .or_else(|| {
                self.filament_profiles
                    .iter()
                    .chain(self.user_filaments.iter())
                    .chain(self.studio_filaments.iter())
                    .find(|p| p.name == name)
                    .map(|p| p.path.clone())
            })
    }

    fn generic_bbl_path(&self, material: &str) -> Option<PathBuf> {
        resolve_ams_filament("", material, &self.filament_profiles).map(|p| p.path)
    }

    fn sku_from_inventory_filament(&self, filament_id: &str) -> Option<CatalogFilament> {
        let f = self.inventory.filament(filament_id)?;
        let vendor = self
            .inventory
            .vendor(&f.vendor_id)
            .map(|v| v.name.clone())
            .unwrap_or_default();
        Some(CatalogFilament {
            external_id: f.external_id.clone(),
            manufacturer: vendor,
            name: f.name.clone(),
            material: f.material.clone(),
            density: f.density,
            diameter: f.diameter,
            net_weight: f.weight,
            spool_weight: f.spool_weight,
            color_name: f.color_name.clone(),
            color_hex: f.color_hex.clone(),
            extruder_temp: f.extruder_temp,
            bed_temp: f.bed_temp,
        })
    }

    fn apply_catalog_sku(&mut self, slot: usize, sku: &CatalogFilament) {
        let generic = self.generic_bbl_path(&sku.material);
        if let Err(err) = apply_sku_with_generic_base(&mut self.settings, sku, generic.as_deref()) {
            self.status = format!("catalog overlay: {err}");
            return;
        }
        if let Some(s) = self.filament_slots.get_mut(slot) {
            s.name = sku.name.clone();
            s.source = FilamentSource::Catalog;
            s.colour = slot_colour_hex(&sku.color_hex);
            s.filament_type = sku.material.clone();
            s.external_id = sku.external_id.clone();
            s.spool_id.clear();
            s.is_support = self.settings.filament_is_support;
            if s.filament_id.is_empty() {
                s.filament_id = self.settings.filament_id.clone();
            }
        }
        self.settings.filament_colour = slot_colour_hex(&sku.color_hex);
        self.filament_name = Some(sku.name.clone());
        self.active_filament = slot.min(self.filament_slots.len().saturating_sub(1));
        self.status = format!("catalog {}", sku.external_id);
    }

    fn apply_inventory_spool(&mut self, slot: usize, spool_id: &str) {
        let Some(spool) = self.inventory.spool(spool_id).cloned() else {
            self.status = format!("no spool {spool_id}");
            return;
        };
        let Some(sku) = self.sku_from_inventory_filament(&spool.filament_id) else {
            self.status = format!("spool {spool_id} has no filament");
            return;
        };
        self.apply_catalog_sku(slot, &sku);
        if let Some(s) = self.filament_slots.get_mut(slot) {
            s.source = FilamentSource::Inventory;
            s.spool_id = spool.id.clone();
            if let Some(f) = self.inventory.filament(&spool.filament_id) {
                if !f.bambu_filament_id.is_empty() {
                    s.filament_id = f.bambu_filament_id.clone();
                    self.settings.filament_id = f.bambu_filament_id.clone();
                }
            }
        }
        if spool.ams_id >= 0 {
            if let Some(s) = self.filament_slots.get_mut(slot) {
                s.ams_id = Some(spool.ams_id as u8);
            }
        }
        if spool.slot_id >= 0 {
            if let Some(s) = self.filament_slots.get_mut(slot) {
                s.slot_id = Some(spool.slot_id as u8);
            }
        }
        self.status = format!("inventory spool {}", spool.id);
    }

    fn sync_filament_map(&mut self) {
        let n = self.filament_slots.len().max(1);
        while self.settings.filament_map.len() < n {
            self.settings.filament_map.push(1);
        }
        self.settings.filament_map.truncate(n);
        self.settings.filament_count = n;
    }

    fn add_filament_slot(&mut self) {
        let slot = self
            .filament_slots
            .last()
            .cloned()
            .unwrap_or_else(Self::empty_slot);
        self.filament_slots.push(slot);
        self.sync_filament_map();
        self.apply_group_mode();
        self.status = format!("{} filament slot(s)", self.filament_slots.len());
    }

    fn remove_filament_slot(&mut self) {
        if self.filament_slots.len() <= 1 {
            self.status = "keep at least one filament slot".into();
            return;
        }
        self.filament_slots.pop();
        if self.active_filament >= self.filament_slots.len() {
            self.select_filament_slot(self.filament_slots.len() - 1);
        }
        self.sync_filament_map();
        self.apply_group_mode();
        self.status = format!("{} filament slot(s)", self.filament_slots.len());
    }

    fn capture_active_filament_overrides(&mut self) {
        let ov = FilamentSlotOverrides::capture_from(&self.settings);
        if let Some(slot) = self.filament_slots.get_mut(self.active_filament) {
            slot.overrides = Some(ov);
        }
    }

    fn select_filament_slot(&mut self, i: usize) {
        if i != self.active_filament && self.active_filament < self.filament_slots.len() {
            // Preserve edits made to the outgoing filament slot before switching!
            self.capture_active_filament_overrides();
        }
        let Some(slot) = self.filament_slots.get(i).cloned() else {
            return;
        };
        self.active_filament = i;
        match slot.source {
            FilamentSource::Catalog => {
                if let Some(sku) = self.catalog.by_external_id(&slot.external_id).cloned() {
                    self.apply_catalog_sku(i, &sku);
                }
            }
            FilamentSource::Inventory => {
                self.apply_inventory_spool(i, &slot.spool_id);
            }
            _ => {
                if let Some(path) = self.filament_path(slot.source, &slot.name) {
                    if overlay_bbl_profile(&mut self.settings, &path).is_ok() {
                        self.filament_name = Some(slot.name.clone());
                        if slot.colour.is_empty() {
                            if let Some(s) = self.filament_slots.get_mut(i) {
                                if !self.settings.filament_colour.is_empty() {
                                    s.colour = self.settings.filament_colour.clone();
                                }
                            }
                        } else {
                            self.settings.filament_colour = slot.colour.clone();
                        }
                    }
                }
            }
        }
        // Re-apply saved per-slot overrides on top of the base preset so switching slots
        // never loses per-slot edits.
        if let Some(ov) = slot.overrides.as_ref() {
            ov.apply_to(&mut self.settings);
        }
        self.sync_filament_map();
    }

    fn apply_filament_slot_preset(&mut self, slot: usize, label: &str) {
        let Some((source, name)) = filament::parse_filament_pick(label) else {
            self.status = format!("unknown preset {label}");
            return;
        };
        match source {
            FilamentSource::Catalog => {
                if let Some(sku) = self.catalog.by_external_id(&name).cloned() {
                    self.apply_catalog_sku(slot, &sku);
                } else {
                    self.status = format!("no catalog {name}");
                }
                return;
            }
            FilamentSource::Inventory => {
                self.apply_inventory_spool(slot, &name);
                return;
            }
            _ => {}
        }
        let Some(path) = self.filament_path(source, &name) else {
            self.status = format!("no {name} profile");
            return;
        };
        self.active_filament = slot.min(self.filament_slots.len().saturating_sub(1));
        match overlay_bbl_profile(&mut self.settings, &path) {
            Ok(()) => {
                let colour = if self.settings.filament_colour.is_empty() {
                    self.filament_slots
                        .get(slot)
                        .map(|s| slot_colour_hex(&s.colour))
                        .unwrap_or_else(|| String::from("#FFFFFFFF"))
                } else {
                    slot_colour_hex(&self.settings.filament_colour)
                };
                if let Some(s) = self.filament_slots.get_mut(slot) {
                    s.name = name.clone();
                    s.source = source;
                    s.colour = colour.clone();
                    s.filament_id = self.settings.filament_id.clone();
                    s.filament_type = self.settings.filament_type.clone();
                    s.is_support = self.settings.filament_is_support;
                    s.external_id.clear();
                    s.spool_id.clear();
                    if s.filament_id.is_empty() {
                        s.filament_id = profile_filament_id(&path);
                    }
                }
                self.settings.filament_colour = colour;
                self.filament_name = Some(name);
                self.status = format!("overlay {}", path.display());
            }
            Err(err) => self.status = format!("profile: {err}"),
        }
    }

    fn set_filament_slot_colour(&mut self, slot: usize, colour: String) {
        let colour = slot_colour_hex(&colour);
        if let Some(s) = self.filament_slots.get_mut(slot) {
            s.colour = colour.clone();
        }
        if slot == self.active_filament {
            self.settings.filament_colour = colour;
        }
    }

    fn save_active_as_user_preset(&mut self) {
        let name = self.user_preset_name.trim().to_string();
        if name.is_empty() {
            self.status = "name the user preset first".into();
            return;
        }
        let Some(slot) = self.filament_slots.get(self.active_filament).cloned() else {
            return;
        };
        let Some(src) = self.filament_path(slot.source, &slot.name) else {
            self.status = "select a system or user base first".into();
            return;
        };
        match clone_filament_as_user(&src, Self::rewrite_filament_dir(), &name) {
            Ok(path) => {
                if !slot.colour.is_empty() {
                    let _ = patch_filament_colour(&path, &slot.colour);
                }
                let _ = patch_user_filament_settings(&path, &self.settings);
                self.reload_user_filaments();
                self.user_preset_name.clear();
                let label = filament::filament_pick_label(FilamentSource::User, &name);
                self.apply_filament_slot_preset(self.active_filament, &label);
                self.status = format!("saved {}", path.display());
            }
            Err(err) => self.status = format!("save user filament: {err}"),
        }
    }

    fn delete_active_user_preset(&mut self) {
        let Some(slot) = self.filament_slots.get(self.active_filament).cloned() else {
            return;
        };
        if slot.source != FilamentSource::User {
            self.status = "only rewrite user presets can be deleted".into();
            return;
        }
        match delete_user_filament(Self::rewrite_filament_dir(), &slot.name) {
            Ok(()) => {
                self.reload_user_filaments();
                let (name, source) = default_filament_pick(&self.filament_profiles);
                let label = filament::filament_pick_label(source, &name);
                self.apply_filament_slot_preset(self.active_filament, &label);
                self.status = format!("deleted user preset {}", slot.name);
            }
            Err(err) => self.status = format!("delete user filament: {err}"),
        }
    }

    fn mark_active_support_flags(&mut self) {
        if let Some(s) = self.filament_slots.get_mut(self.active_filament) {
            s.is_support = self.settings.filament_is_support;
        }
    }

    fn group_slots(&self) -> Vec<GroupSlot> {
        self.filament_slots
            .iter()
            .map(|s| GroupSlot {
                filament_id: s.filament_id.clone(),
                colour: s.colour.clone(),
                filament_type: s.filament_type.clone(),
                is_support: s.is_support,
            })
            .collect()
    }

    fn group_trays(&self) -> Vec<GroupTray> {
        self.ams
            .trays
            .iter()
            .cloned()
            .chain(self.ams.vt_tray.clone())
            .map(|t| GroupTray {
                ams_id: t.ams_id,
                tray_info_idx: t.tray_info_idx,
                filament_type: t.filament_type,
                color: t.color,
            })
            .collect()
    }

    fn apply_group_mode(&mut self) {
        let n = self.filament_slots.len().max(1);
        self.settings.filament_count = n;
        if self.settings.filament_map_mode == FilamentMapMode::Manual {
            self.sync_filament_map();
            return;
        }
        self.settings.filament_map = compute_filament_map(
            self.settings.filament_map_mode,
            n,
            self.settings.nozzle_count(),
            &self.settings.flush_volumes_mm3,
            &self.group_slots(),
            &self.group_trays(),
        );
    }

    fn sync_ams(&mut self) {
        let mut trays = self.ams.trays.clone();
        if let Some(vt) = &self.ams.vt_tray {
            trays.push(vt.clone());
        }
        trays.retain(|t| {
            !t.filament_type.is_empty() || !t.tray_info_idx.is_empty() || !t.color.is_empty()
        });
        if trays.is_empty() {
            self.status = "no AMS trays — Refresh status first".into();
            return;
        }
        let mut slots = Vec::new();
        for tray in trays {
            let resolved = resolve_ams_filament(
                &tray.tray_info_idx,
                &tray.filament_type,
                &self.filament_profiles,
            );
            let (name, source, path) = match resolved {
                Some(p) => (p.name, FilamentSource::System, Some(p.path)),
                None => (
                    if tray.filament_type.is_empty() {
                        String::from("Generic PLA")
                    } else {
                        format!("Generic {}", tray.filament_type)
                    },
                    FilamentSource::System,
                    None,
                ),
            };
            slots.push(FilamentSlot {
                name,
                colour: slot_colour_hex(&tray.color),
                source,
                filament_id: tray.tray_info_idx,
                filament_type: tray.filament_type,
                is_support: false,
                ams_id: Some(tray.ams_id),
                slot_id: Some(tray.id),
                external_id: String::new(),
                spool_id: String::new(),
                overrides: None,
            });
            if let Some(path) = path {
                if slots.len() == 1 {
                    let _ = overlay_bbl_profile(&mut self.settings, &path);
                }
            }
        }
        self.filament_slots = slots;
        self.active_filament = 0;
        if let Some(first) = self.filament_slots.first().cloned() {
            let label = filament::filament_pick_label(first.source, &first.name);
            self.apply_filament_slot_preset(0, &label);
        }
        self.sync_filament_map();
        self.apply_group_mode();
        self.status = format!("synced {} AMS slot(s)", self.filament_slots.len());
    }

    fn persist_spools(&mut self) {
        if self.gui_test_mode {
            return;
        }
        if let Err(err) = save_inventory(elysian_protocol::default_config_dir(), &self.inventory) {
            self.status = format!("inventory.json: {err}");
        }
    }

    fn refresh_draft_from_selected(&mut self) {
        if let Some(i) = self.selected_spool {
            if let Some(spool) = self.inventory.spools.get(i) {
                self.draft_spool = self.inventory.flatten(spool);
                self.draft_location = spool.location.clone();
                self.draft_archived = spool.archived;
            }
        }
    }

    fn add_catalog_spool(&mut self, external_id: &str) {
        let Some(sku) = self.catalog.by_external_id(external_id).cloned() else {
            self.status = format!("catalog miss {external_id}");
            return;
        };
        let fid = self.inventory.add_catalog_sku(
            &sku.external_id,
            &sku.manufacturer,
            &sku.name,
            &sku.material,
            sku.density,
            sku.diameter,
            sku.net_weight,
            sku.spool_weight,
            &sku.color_name,
            &sku.color_hex,
            sku.extruder_temp,
            sku.bed_temp,
        );
        let sid = self.inventory.add_spool_for_filament(&fid);
        self.persist_spools();
        self.selected_spool = self.inventory.spools.iter().position(|s| s.id == sid);
        self.refresh_draft_from_selected();
        self.status = format!("added {} spool", sku.name);
    }

    fn save_draft_spool(&mut self) {
        let id = self.inventory.upsert_flat(&self.draft_spool);
        if let Some(spool) = self.inventory.spool_mut(&id) {
            spool.location = self.draft_location.clone();
            spool.archived = self.draft_archived;
        }
        self.persist_spools();
        self.selected_spool = self.inventory.spools.iter().position(|s| s.id == id);
        self.refresh_draft_from_selected();
        self.status = format!("saved {}", self.draft_spool.label());
    }

    fn delete_selected_spool(&mut self) {
        let Some(i) = self.selected_spool else {
            self.status = "select a spool first".into();
            return;
        };
        if let Some(id) = self.inventory.spools.get(i).map(|s| s.id.clone()) {
            self.inventory.delete_spool(&id);
        }
        self.selected_spool = None;
        self.draft_spool = FilamentSpool::default();
        self.draft_location.clear();
        self.draft_archived = false;
        self.persist_spools();
        self.status = "deleted spool".into();
    }

    fn apply_spool_use(&mut self) {
        let grams: f64 = self.draft_use.trim().parse().unwrap_or(0.0);
        let Some(i) = self.selected_spool else {
            self.status = "select a spool first".into();
            return;
        };
        if let Some(id) = self.inventory.spools.get(i).map(|s| s.id.clone()) {
            self.inventory.use_grams(&id, grams);
            self.persist_spools();
            self.refresh_draft_from_selected();
            self.draft_use.clear();
            self.status = format!("used {grams:.1} g");
        }
    }

    fn apply_spool_measure(&mut self) {
        let gross: f64 = self.draft_measure.trim().parse().unwrap_or(0.0);
        let Some(i) = self.selected_spool else {
            self.status = "select a spool first".into();
            return;
        };
        if let Some(id) = self.inventory.spools.get(i).map(|s| s.id.clone()) {
            self.inventory.measure_gross(&id, gross);
            self.persist_spools();
            self.refresh_draft_from_selected();
            self.draft_measure.clear();
            self.status = format!("measured {gross:.0} g gross");
        }
    }

    fn merge_pulled_spools(&mut self, pulled: Vec<FilamentSpool>) {
        let changed = inventory::merge_cloud_spools_into_inventory(&mut self.inventory, &pulled);
        if changed > 0 {
            self.persist_spools();
            self.refresh_draft_from_selected();
        }
    }

    fn bind_spool_to_active_slot(&mut self) {
        if let Some(i) = self.selected_spool {
            if let Some(id) = self.inventory.spools.get(i).map(|s| s.id.clone()) {
                self.apply_inventory_spool(self.active_filament, &id);
                return;
            }
        }
        let spool = self.draft_spool.clone();
        if spool.filament_id.is_empty() && spool.series.is_empty() {
            self.status = "edit a spool first".into();
            return;
        }
        let sku = CatalogFilament {
            external_id: String::new(),
            manufacturer: spool.brand.clone(),
            name: spool.series.clone(),
            material: spool.material_type.clone(),
            density: 1.24,
            diameter: spool.diameter,
            net_weight: spool.initial_weight,
            spool_weight: spool.spool_weight,
            color_name: spool.color_name.clone(),
            color_hex: slot_colour_hex(&spool.color_code),
            extruder_temp: None,
            bed_temp: None,
        };
        self.apply_catalog_sku(self.active_filament, &sku);
        if let Some(slot) = self.filament_slots.get_mut(self.active_filament) {
            if !spool.filament_id.is_empty() {
                slot.filament_id = spool.filament_id.clone();
                self.settings.filament_id = spool.filament_id.clone();
            }
        }
        self.status = format!(
            "bound {} to slot {}",
            spool.label(),
            self.active_filament + 1
        );
    }

    fn selected_vol_mut(&mut self) -> Option<&mut elysian_model::ModelVolume> {
        let obj_i = self.selected_object;
        let vol_i = self.selected_volume;
        let obj = self.model_mut()?.objects.get_mut(obj_i)?;
        if obj.volumes.is_empty() {
            obj.volumes = obj.volumes_or_mesh();
        }
        obj.volumes.get_mut(vol_i)
    }

    fn sync_scene_mesh(&mut self) {
        self.needs_display_pack = true;
        self.refresh_paint_overlay();
        self.sync_gizmo();
        self.fill_xform_edits();
    }

    /// Synchronously shade & upload the current plate's geometry to the GPU scene.
    /// Used after calibration model generation so the new geometry is immediately visible
    /// without waiting for an async display-pack round-trip.
    fn sync_scene_mesh_now(&mut self) {
        self.needs_display_pack = false;
        if let Some(model) = &self.model {
            let bed = self.scene.bed.clone();
            let keep = self.scene.keep_solid;
            let meshes: Vec<elysian_geom::TriangleMesh> = model
                .world_volumes_for_plate(self.plate)
                .into_iter()
                .map(|vol| vol.mesh)
                .collect();
            let shaded = ViewportScene::shade_meshes(meshes, bed, keep, |_, _| {});
            self.scene.apply_shaded(shaded);
            self.scene.keep_solid = keep;
            if let Some(merged) = model.mesh_for_plate(self.plate) {
                self.scene.mesh = merged;
            }
        }
        self.sync_solid_styles();
        self.refresh_paint_overlay();
        self.sync_gizmo();
        self.fill_xform_edits();
    }

    fn flush_display_pack(&mut self) -> Task<Message> {
        if !self.needs_display_pack || self.pack_inflight || self.load_progress.is_some() {
            return Task::none();
        }
        let Some(model) = self.model.clone() else {
            return Task::none();
        };
        self.needs_display_pack = false;
        self.pack_inflight = true;
        self.pack_gen = self.pack_gen.wrapping_add(1);
        let gen = self.pack_gen;
        let plate = self.plate;
        let bed = self.scene.bed.clone();
        let keep = self.scene.keep_solid;
        offload(
            move || {
                let meshes: Vec<elysian_geom::TriangleMesh> = model
                    .world_volumes_for_plate(plate)
                    .into_iter()
                    .map(|vol| vol.mesh)
                    .collect();
                ViewportScene::shade_meshes(meshes, bed, keep, |_, _| {})
            },
            move |shaded| Message::DisplayPacked {
                gen,
                shaded: Box::new(shaded),
            },
        )
    }

    fn model_mut(&mut self) -> Option<&mut Model> {
        self.model.as_mut().map(Arc::make_mut)
    }

    fn selected_aabb(&self) -> Option<(glam::Vec3, glam::Vec3)> {
        let model = self.model.as_deref()?;
        let inst = model
            .objects
            .get(self.selected_object)?
            .instances
            .first()
            .copied()
            .unwrap_or_default();
        let local = self.object_aabbs.get(self.selected_object).copied()?;
        let aabb = inst.transform_aabb(local);
        Some(((aabb.min + aabb.max) * 0.5, (aabb.max - aabb.min) * 0.5))
    }

    fn sync_gizmo(&mut self) {
        if !self.show_axes {
            self.scene.gizmo = None;
            return;
        }
        let dragging = self.drag_axis.is_some();
        let show = self.scene.tool.needs_gizmo() || dragging || self.gizmo_hover;
        self.scene.gizmo = if show {
            self.selected_aabb().map(|(origin, half)| AxisGizmo {
                origin,
                half,
                axis_len: screen_axis_len(self.scene.camera.distance, self.scene.viewport_height),
            })
        } else {
            None
        };
    }

    fn cursor_near_selection(&self, ndc_x: f32, ndc_y: f32, aspect: f32) -> bool {
        let Some((origin, half)) = self.selected_aabb() else {
            return false;
        };
        let pad = half.max_element().max(8.0) * 0.25 + 8.0;
        let aabb = elysian_geom::Aabb3 {
            min: origin - half - glam::Vec3::splat(pad),
            max: origin + half + glam::Vec3::splat(pad),
        };
        let (ray_o, dir) = self.scene.camera.ray_from_ndc(ndc_x, ndc_y, aspect);
        let inv = glam::Vec3::new(
            if dir.x.abs() > 1e-8 {
                1.0 / dir.x
            } else {
                f32::INFINITY
            },
            if dir.y.abs() > 1e-8 {
                1.0 / dir.y
            } else {
                f32::INFINITY
            },
            if dir.z.abs() > 1e-8 {
                1.0 / dir.z
            } else {
                f32::INFINITY
            },
        );
        aabb.intersects_ray(ray_o, inv)
    }

    fn refresh_paint_overlay(&mut self) {
        self.sync_keep_solid();
        let mut overlay = Vec::new();
        let Some(kind) = self.paint_kind else {
            self.scene.paint_overlay = overlay;
            self.sync_keep_solid();
            return;
        };
        let Some(model) = &self.model else {
            self.scene.paint_overlay = overlay;
            return;
        };
        let mut offset = 0usize;
        for obj_idx in model.plate_object_indices(self.plate) {
            let Some(obj) = model.objects.get(obj_idx) else {
                continue;
            };
            for vol in &obj.volumes {
                if vol.hidden {
                    continue;
                }
                let n = vol.mesh.indices.len();
                let field = match kind {
                    PaintKind::Support => vol.triangle_support.as_slice(),
                    PaintKind::Seam => vol.triangle_seam.as_slice(),
                    PaintKind::Fuzzy => vol.triangle_fuzzy_skin.as_slice(),
                };
                for (i, paint) in field.iter().enumerate() {
                    let color = match paint {
                        TrianglePaint::Enforcer => Some(paint_overlay_color(true)),
                        TrianglePaint::Blocker => Some(paint_overlay_color(false)),
                        TrianglePaint::None => None,
                    };
                    if let Some(c) = color {
                        overlay.push((offset + i, c));
                    }
                }
                offset += n;
            }
        }
        self.scene.paint_overlay = overlay;
        self.sync_keep_solid();
    }

    fn restore_bound_printer(&mut self) -> bool {
        if self.cloud_devices.is_empty() {
            return false;
        }
        let serial = camera_serial_from_bind(&self.serial, &self.cloud_devices);
        if serial.is_empty() {
            return false;
        }
        self.apply_device(&serial);
        true
    }

    fn start_live_sync(&mut self) -> Task<Message> {
        if !self.can_monitor() {
            return Task::none();
        }
        self.live_monitor = true;
        // Respect `prefs.camera_auto_start` — NEVER auto-start live 1080p streaming unless enabled!
        let rtsp_disabled = self.machine.ipcam.rtsp_url.eq_ignore_ascii_case("disable");
        if self.prefs_state.prefs.camera_auto_start {
            if monitor::lan_ready(&self.host, &self.access_code) || self.cloud_camera_ready() {
                self.camera_live = true;
                if self.chamber_handle.is_none() && self.camera_note.is_empty() {
                    self.camera_note = monitor::initial_camera_note(
                        &self.serial,
                        &self.host,
                        &self.access_code,
                        self.device_ext.camera_pref,
                        rtsp_disabled,
                    )
                    .into();
                }
            } else if self.has_bearer
                && self.chamber_handle.is_none()
                && self.camera_note.is_empty()
            {
                self.camera_note = monitor::CAMERA_CLOUD_NEED_LAN.into();
            }
        } else {
            self.camera_live = false;
            if self.chamber_handle.is_none() && self.camera_note.is_empty() {
                self.camera_note = "Camera paused — click Play to start stream".into();
            }
        }
        // `live_monitor = true` already spawns the persistent `MqttSession` subscription;
        // no redundant concurrent one-shot `refresh_monitor()` needed!
        Task::none()
    }

    fn ensure_lan_access_code(&mut self) {
        if self.access_code.is_empty() && !self.serial.is_empty() {
            let serial = self.serial.clone();
            self.apply_device(&serial);
        }
    }

    fn apply_lan_from_discovered(&mut self, list: &[elysian_protocol::DiscoveredPrinter]) {
        let found = if self.serial.is_empty() {
            list.first()
        } else {
            list.iter().find(|p| p.dev_id == self.serial)
        };
        let Some(printer) = found else {
            return;
        };
        self.host = printer.dev_ip.clone();
        if self.serial.is_empty() {
            self.apply_device(&printer.dev_id);
        } else {
            let serial = self.serial.clone();
            self.apply_device(&serial);
        }
    }

    fn cloud_camera_ready(&self) -> bool {
        self.has_bearer && !self.serial.is_empty()
    }

    fn camera_job_ready(&self) -> bool {
        monitor::lan_ready(&self.host, &self.access_code) || self.cloud_camera_ready()
    }

    fn camera_job(&self) -> monitor::CameraJob {
        // ZERO sync disk reads in `App::subscription()` — use cached `self.cloud_session`!
        let session = &self.cloud_session;
        let rtsp_disabled = self.machine.ipcam.rtsp_url.eq_ignore_ascii_case("disable");
        monitor::CameraJob {
            host: self.host.clone(),
            code: self.access_code.clone(),
            serial: self.serial.clone(),
            region: if self.cloud_region.is_empty() {
                session.region.clone()
            } else {
                self.cloud_region.clone()
            },
            token: session.access_token.clone(),
            refresh: session.refresh_token.clone(),
            user_id: {
                let id = if self.cloud_user.is_empty() {
                    session.user_id.as_str()
                } else {
                    self.cloud_user.as_str()
                };
                let id = elysian_protocol::iot_user_id(id);
                if id.is_empty() {
                    elysian_protocol::iot_user_id(
                        &elysian_protocol::jwt_user_id(&session.access_token).unwrap_or_default(),
                    )
                } else {
                    id
                }
            },
            firmware: self.machine.ota_version.clone(),
            pref: self.device_ext.camera_pref,
            rtsp_disabled,
            generation: self.camera_generation,
        }
    }

    fn reset_camera_metrics(&mut self) {
        self.camera_fps = 0.0;
        self.camera_frame_count = 0;
        self.camera_fps_window_start = None;
        self.camera_fps_window_frames = 0;
        self.camera_active_transport = None;
        self.camera_fec_recovered = 0;
        self.camera_fec_lost = 0;
        self.camera_frames_dropped = 0;
    }

    /// Inject a live-captured RGBA camera frame and transport telemetry directly into the Device UI
    /// (used by headless live-capture screenshot verification).
    pub fn inject_live_camera_frame(
        &mut self,
        frame: elysian_device::Frame,
        stats: elysian_protocol::CameraFrameStats,
        fps: f32,
        frame_count: u64,
    ) {
        self.chamber_width = frame.width;
        self.chamber_height = frame.height;
        self.chamber_handle = Some(monitor::camera_preview_handle(
            frame.width,
            frame.height,
            frame.rgba,
        ));
        self.camera_live = true;
        self.camera_note.clear();
        self.camera_fps = fps;
        self.camera_frame_count = frame_count;
        self.camera_active_transport = stats.transport;
        if let Some(t) = stats.transport {
            self.device_ext.camera_transport_label = t.label().into();
        }
        self.camera_fec_recovered = stats.fec_recovered;
        self.camera_fec_lost = stats.fec_lost;
        self.camera_frames_dropped = stats.frames_dropped;
    }

    fn start_jpeg_camera(&mut self) {
        self.camera_live = true;
        self.camera_fps_window_start = None;
        self.camera_fps_window_frames = 0;
        if self.chamber_handle.is_none() {
            let rtsp_disabled = self.machine.ipcam.rtsp_url.eq_ignore_ascii_case("disable");
            self.camera_note = monitor::initial_camera_note(
                &self.serial,
                &self.host,
                &self.access_code,
                self.device_ext.camera_pref,
                rtsp_disabled,
            )
            .into();
        }
        self.status = "camera play".into();
    }

    fn play_camera(&mut self) -> Task<Message> {
        self.ensure_lan_access_code();
        if monitor::lan_ready(&self.host, &self.access_code) || self.cloud_camera_ready() {
            self.start_jpeg_camera();
            return Task::none();
        }
        if self.has_bearer || !self.serial.is_empty() || !self.access_code.is_empty() {
            self.camera_note = monitor::CAMERA_CLOUD_DISCOVER.into();
            self.status = self.camera_note.clone();
            return Task::perform(discover_lan_job(), Message::CameraLan);
        }
        self.camera_note = monitor::CAMERA_CLOUD_NEED_LAN.into();
        self.status = self.camera_note.clone();
        Task::none()
    }

    fn on_camera_lan(
        &mut self,
        result: Result<Vec<elysian_protocol::DiscoveredPrinter>, String>,
    ) -> Task<Message> {
        match result {
            Ok(list) => {
                self.apply_lan_from_discovered(&list);
                if self.camera_job_ready() {
                    self.start_jpeg_camera();
                } else {
                    self.camera_live = false;
                    self.camera_note = monitor::CAMERA_CLOUD_NEED_LAN.into();
                    self.status = self.camera_note.clone();
                }
            }
            Err(err) => {
                self.camera_live = false;
                self.camera_note = format!("camera: {err}");
                self.status = self.camera_note.clone();
            }
        }
        Task::none()
    }

    fn continue_slice_all(&mut self) -> Task<Message> {
        let Some(i) = self.slice_all_next else {
            return Task::none();
        };
        let next = i + 1;
        if next < self.plate_count() {
            self.slice_all_next = Some(next);
            self.set_plate(next);
            return self.slice_current();
        }
        self.slice_all_next = None;
        self.slice_all = false;
        Task::none()
    }

    pub(crate) fn ams_filament_temps(&self, ams_id: u8, slot_id: u8) -> (u16, u16) {
        let tray = self
            .ams
            .trays
            .iter()
            .find(|t| t.ams_id == ams_id && t.id == slot_id)
            .or_else(|| self.ams.vt_tray.as_ref().filter(|t| t.ams_id == ams_id));
        let new = tray
            .and_then(|t| t.temp)
            .map(|t| t.round().clamp(0.0, 300.0) as u16)
            .filter(|&t| t > 0)
            .unwrap_or(self.settings.temperature_c);
        let old = if self.machine.nozzle_temp_c > 0.0 {
            self.machine.nozzle_temp_c.round().clamp(0.0, 300.0) as u16
        } else {
            self.settings.temperature_c
        };
        (old, new)
    }

    fn refresh_monitor(&mut self) -> Task<Message> {
        if self.monitor_fetching {
            return Task::none();
        }
        self.monitor_fetching = true;
        let host = self.host.clone();
        let code = self.access_code.clone();
        let serial = self.serial.clone();
        let send_via = self.send_via;
        Task::perform(
            async move {
                monitor::fetch_monitor(send_via, host, code, serial)
                    .await
                    .map(Box::new)
            },
            Message::Status,
        )
    }

    fn hms_cmd(&self, resume: bool) -> Option<PrintCmd> {
        let hms = self.machine.hms.first()?;
        let err = hms.long_error_code();
        let job = self.machine.job_id.clone();
        Some(if resume {
            PrintCmd::HmsResume { err, job }
        } else {
            PrintCmd::HmsIgnore { err, job }
        })
    }

    fn run_print_cmd(&self, cmd: PrintCmd) -> Task<Message> {
        let host = self.host.clone();
        let code = self.access_code.clone();
        let serial = self.serial.clone();
        let send_via = self.send_via;
        Task::perform(
            async move { monitor::run_cmd(send_via, host, code, serial, cmd).await },
            Message::PrintControl,
        )
    }
}

#[derive(Debug, Clone, Copy)]
enum PaintKind {
    Support,
    Seam,
    Fuzzy,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RackPending {
    Move(u8),
    ReadAll,
}

/// 1×1 RGB PNG used as a 3MF plate thumbnail in tests.
const TINY_PNG: &[u8] = &[
    0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00, 0x00, 0x90, 0x77, 0x53,
    0xDE, 0x00, 0x00, 0x00, 0x0C, 0x49, 0x44, 0x41, 0x54, 0x08, 0xD7, 0x63, 0xF8, 0xCF, 0xC0, 0x00,
    0x00, 0x03, 0x01, 0x01, 0x00, 0x18, 0xDD, 0x8D, 0xB0, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E,
    0x44, 0xAE, 0x42, 0x60, 0x82,
];

#[derive(Debug, Clone)]
enum PrintCmd {
    Pause,
    Resume,
    Stop,
    Speed(u8),
    Light(bool),
    Bed(u16),
    Nozzle(u16),
    Fan {
        index: u8,
        speed: u8,
    },
    AmsLoad {
        ams_id: u8,
        slot_id: u8,
        old_temp: u16,
        new_temp: u16,
    },
    AmsUnload {
        ams_id: u8,
    },
    AmsDry {
        ams_id: u8,
        filament: String,
        temp: u16,
        hours: u16,
        rotate: bool,
    },
    AmsDryStop {
        ams_id: u8,
    },
    RackMove(u8),
    RackRead(u32),
    RackConfirm(u32),
    HmsResume {
        err: String,
        job: String,
    },
    HmsIgnore {
        err: String,
        job: String,
    },
}

fn parse_temp_c(raw: &str) -> u16 {
    raw.trim()
        .parse::<f32>()
        .map(|n| n.round().clamp(0.0, 300.0) as u16)
        .unwrap_or(0)
}

pub(crate) fn slot_colour_hex(raw: &str) -> String {
    let n = elysian_config::normalize_filament_colour(raw);
    if n.is_empty() {
        String::from("#FFFFFFFF")
    } else {
        n
    }
}

fn default_filament_pick(system: &[BblProfileEntry]) -> (String, FilamentSource) {
    if let Some(paths) = elysian_config::bbl_oracle_paths() {
        let stem = paths
            .filament
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("Generic PLA");
        if system.iter().any(|p| p.name == stem) {
            return (stem.to_string(), FilamentSource::System);
        }
    }
    let name = system
        .iter()
        .find(|p| p.name == "Generic PLA")
        .or_else(|| system.first())
        .map(|p| p.name.clone())
        .unwrap_or_else(|| String::from("Generic PLA"));
    (name, FilamentSource::System)
}

async fn discover_lan_job() -> Result<Vec<elysian_protocol::DiscoveredPrinter>, String> {
    std::thread::spawn(|| {
        elysian_protocol::discover(std::time::Duration::from_secs(3)).map_err(|err| err.to_string())
    })
    .join()
    .unwrap_or_else(|_| Err("discover thread panicked".into()))
}

fn infer_material_from_name(name: &str) -> String {
    let u = name.to_ascii_uppercase();
    for mat in [
        "PAHT-CF", "PETG-CF", "PLA-CF", "ABS-GF", "ASA", "PETG", "PLA", "ABS", "TPU", "PA6",
        "PA12", "PC", "PVA", "HIPS", "BVOH", "SUPPORT",
    ] {
        if u.contains(mat) {
            return mat.to_string();
        }
    }
    "PLA".to_string()
}

fn pull_cloud_filaments() -> Result<Vec<FilamentSpool>, String> {
    let dir = elysian_protocol::default_config_dir();
    CloudApi::run_with_refresh(&dir, |api| api.list_filaments()).map_err(|err| err.to_string())
}

fn push_cloud_filaments(spools: &[FilamentSpool]) -> Result<String, String> {
    let dir = elysian_protocol::default_config_dir();
    CloudApi::run_with_refresh(&dir, |api| {
        let mut pushed = 0usize;
        for spool in spools {
            if spool.spool_id.is_empty() {
                api.create_filament(spool)?;
            } else {
                api.update_filament(spool)?;
            }
            pushed += 1;
        }
        Ok(format!("pushed {pushed} spool(s)"))
    })
    .map_err(|err| err.to_string())
}

async fn pick_mesh_path() -> Option<PathBuf> {
    rfd::AsyncFileDialog::new()
        .add_filter("Projects", &["3mf", "3MF"])
        .add_filter(
            "Meshes",
            &["3mf", "3MF", "stl", "STL", "obj", "OBJ", "svg", "SVG"],
        )
        .add_filter("3MF", &["3mf", "3MF"])
        .add_filter("STL", &["stl", "STL"])
        .add_filter("OBJ", &["obj", "OBJ"])
        .add_filter("SVG", &["svg", "SVG"])
        .pick_file()
        .await
        .map(|file| file.path().to_path_buf())
}

async fn pick_import_path() -> Option<PathBuf> {
    rfd::AsyncFileDialog::new()
        .add_filter(
            "Models",
            &["3mf", "3MF", "stl", "STL", "obj", "OBJ", "svg", "SVG"],
        )
        .add_filter("3MF", &["3mf", "3MF"])
        .add_filter("STL", &["stl", "STL"])
        .add_filter("OBJ", &["obj", "OBJ"])
        .add_filter("SVG", &["svg", "SVG"])
        .pick_file()
        .await
        .map(|file| file.path().to_path_buf())
}

async fn pick_save_project_path(name: String) -> Option<PathBuf> {
    rfd::AsyncFileDialog::new()
        .add_filter("3MF project", &["3mf", "3MF"])
        .set_file_name(&name)
        .save_file()
        .await
        .map(|file| file.path().to_path_buf())
}

async fn pick_export_path(scope: ExportPlatesScope) -> Option<PathBuf> {
    let default_name = match scope {
        ExportPlatesScope::CurrentPlate => "plate.gcode.3mf",
        ExportPlatesScope::AllSlicedPlates => "project_all_plates.gcode.3mf",
    };
    rfd::AsyncFileDialog::new()
        .add_filter("G-code 3MF", &["gcode.3mf"])
        .set_file_name(default_name)
        .save_file()
        .await
        .map(|file| file.path().to_path_buf())
}

async fn pick_export_stl_path() -> Option<PathBuf> {
    rfd::AsyncFileDialog::new()
        .add_filter("STL mesh", &["stl", "STL"])
        .set_file_name("plate.stl")
        .save_file()
        .await
        .map(|file| file.path().to_path_buf())
}

async fn pick_export_gcode_path() -> Option<PathBuf> {
    rfd::AsyncFileDialog::new()
        .add_filter("G-code", &["gcode"])
        .set_file_name("plate.gcode")
        .save_file()
        .await
        .map(|file| file.path().to_path_buf())
}

#[allow(dead_code)]
fn tree_chip<'a>(label: String, active: bool, message: Message) -> Element<'a, Message> {
    let color = if active {
        iced::Color::WHITE
    } else {
        theme::TEXT_MUTED
    };
    container(
        button(text(label).size(12).color(color))
            .padding([3, 8])
            .width(Fill)
            .style(move |_, status| theme::process_tab(active, status))
            .on_press(message),
    )
    .width(Fill)
    .style(move |_| {
        if active {
            container::Style {
                background: Some(iced::Background::Color(theme::PREPARE)),
                border: iced::Border {
                    radius: theme::RADIUS.into(),
                    width: 0.0,
                    color: iced::Color::TRANSPARENT,
                },
                ..container::Style::default()
            }
        } else {
            container::Style::default()
        }
    })
    .into()
}

fn offload<T, M>(
    f: impl FnOnce() -> T + Send + 'static,
    map: impl FnOnce(T) -> M + Send + 'static,
) -> Task<M>
where
    T: Send + 'static,
    M: Send + 'static,
{
    Task::perform(
        async move { tokio::task::spawn_blocking(f).await.expect("worker") },
        map,
    )
}

fn load_model_stream(job: LoadJob) -> impl iced::futures::Stream<Item = Message> {
    iced::stream::channel(32, async move |output| {
        let (done_tx, done_rx) = std::sync::mpsc::sync_channel(1);
        let _ = std::thread::Builder::new()
            .name("bambu-load".into())
            .spawn(move || {
                load_model_worker(job, output);
                let _ = done_tx.send(());
            });
        let _ = tokio::task::spawn_blocking(move || {
            let _ = done_rx.recv();
        })
        .await;
    })
}

fn emit_latest(tx: &mut iced::futures::channel::mpsc::Sender<Message>, msg: Message) {
    match tx.try_send(msg) {
        Ok(()) => {}
        Err(err) if err.is_full() => {}
        Err(_) => {}
    }
}

fn emit_block(tx: &mut iced::futures::channel::mpsc::Sender<Message>, mut msg: Message) {
    loop {
        match tx.try_send(msg) {
            Ok(()) => return,
            Err(err) if err.is_full() => {
                msg = err.into_inner();
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            Err(_) => return,
        }
    }
}

fn emit_stage(tx: &mut iced::futures::channel::mpsc::Sender<Message>, gen: u64, stage: LoadStage) {
    emit_latest(
        tx,
        Message::LoadProgress {
            gen,
            label: stage.label(),
            fraction: stage.fraction(),
        },
    );
}

fn load_model_worker(job: LoadJob, mut tx: iced::futures::channel::mpsc::Sender<Message>) {
    let gen = job.gen;
    let result = (|| {
        let t0 = std::time::Instant::now();
        let label = job
            .path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("mesh")
            .to_string();
        let is_3mf = is_project_3mf(&job.path);
        let (mut model, meta, filament_slots) = if is_3mf && !job.append {
            match load_project_3mf_with_progress(&job.path, |stage| {
                emit_stage(&mut tx, gen, stage);
            }) {
                Ok((proj, _timings)) => (proj.model, Some(proj.meta), proj.filament_slots),
                Err(_) => {
                    let m = load_model_with_progress(&job.path, |stage| {
                        emit_stage(&mut tx, gen, stage);
                    })
                    .map_err(|e| e.to_string())?;
                    (m, None, Vec::new())
                }
            }
        } else {
            let m = load_model_with_progress(&job.path, |stage| {
                emit_stage(&mut tx, gen, stage);
            })
            .or_else(|err| {
                if is_unsupported_import(&job.path) {
                    Err(err.to_string())
                } else {
                    let mesh = load_mesh(&job.path).map_err(|e| e.to_string())?;
                    Ok(Model::from_mesh(&label, mesh))
                }
            })?;
            (m, None, Vec::new())
        };
        let mut bed = job.bed;
        if job.apply_settings {
            if let Some(settings) = &model.settings {
                bed = settings.bed_shape();
            }
        }
        // Only auto-place onto bed when opening non-project raw meshes (STL/OBJ/SVG)
        // or when a project has no saved placement — NEVER shift saved 3MF project positions!
        if !job.append && !(is_3mf && job.apply_settings && model.settings.is_some()) {
            emit_latest(
                &mut tx,
                Message::LoadProgress {
                    gen,
                    label: "Placing on build plate…".into(),
                    fraction: 0.59,
                },
            );
            model.place_on_bed_if_needed(&bed);
        }
        let object_aabbs: Vec<elysian_geom::Aabb3> =
            model.objects.iter().filter_map(|o| o.mesh.aabb()).collect();
        let shaded = if job.append {
            ViewportScene::shade_meshes(Vec::new(), bed, true, |_, _| {})
        } else {
            let meshes: Vec<elysian_geom::TriangleMesh> = model
                .world_volumes_for_plate(0)
                .into_iter()
                .map(|vol| vol.mesh)
                .collect();
            ViewportScene::shade_meshes(meshes, bed, true, |label, fraction| {
                emit_latest(
                    &mut tx,
                    Message::LoadProgress {
                        gen,
                        label: label.into(),
                        fraction,
                    },
                );
            })
        };
        Ok(Box::new(LoadedModel {
            label,
            path: job.path,
            model,
            apply_settings: job.apply_settings,
            append: job.append,
            meta,
            filament_slots,
            load_ms: t0.elapsed().as_millis(),
            shaded,
            object_aabbs,
        }))
    })();
    emit_block(&mut tx, Message::ModelLoaded(result));
}

fn file_mtime(path: &std::path::Path) -> u64 {
    std::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn png_to_handle(bytes: &[u8]) -> Option<iced::widget::image::Handle> {
    let (w, h, rgba) = crate::decode_png(bytes).ok()?;
    Some(iced::widget::image::Handle::from_rgba(w, h, rgba))
}

fn is_project_3mf(path: &std::path::Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| e.eq_ignore_ascii_case("3mf"))
        .unwrap_or(false)
        && !path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.to_ascii_lowercase().ends_with(".gcode.3mf"))
}

fn is_unsupported_import(path: &std::path::Path) -> bool {
    matches!(
        path.extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase()
            .as_str(),
        "step" | "stp"
    )
}

fn on_window_event(
    event: iced::Event,
    status: iced::event::Status,
    _id: iced::window::Id,
) -> Option<Message> {
    use iced::keyboard::key::Named;
    use iced::keyboard::Key;

    match event {
        iced::Event::Window(window::Event::FileDropped(path)) => Some(Message::FileDropped(path)),
        iced::Event::Keyboard(iced::keyboard::Event::KeyPressed { key, modifiers, .. }) => {
            if status == iced::event::Status::Captured {
                return None;
            }
            if modifiers.command() || modifiers.control() {
                return match key.as_ref() {
                    Key::Character("n" | "N") => Some(Message::NewProject),
                    Key::Character("o" | "O") => Some(Message::OpenModel),
                    Key::Character("s" | "S") if modifiers.shift() => Some(Message::SaveProjectAs),
                    Key::Character("s" | "S") => Some(Message::SaveProject),
                    Key::Character("i" | "I") => Some(Message::ImportModel),
                    Key::Character("r" | "R") => Some(Message::Slice),
                    Key::Character(",") => Some(Message::Prefs(prefs::PrefsMsg::Open)),
                    Key::Character("z" | "Z") if modifiers.shift() => {
                        Some(Message::KeyShortcut(KeyAction::Redo))
                    }
                    Key::Character("z" | "Z") => Some(Message::KeyShortcut(KeyAction::Undo)),
                    Key::Character("y" | "Y") => Some(Message::KeyShortcut(KeyAction::Redo)),
                    Key::Character("c" | "C") => Some(Message::KeyShortcut(KeyAction::Copy)),
                    Key::Character("v" | "V") => Some(Message::KeyShortcut(KeyAction::Paste)),
                    Key::Character("a" | "A") => Some(Message::KeyShortcut(KeyAction::SelectAll)),
                    Key::Character("0") => Some(Message::KeyShortcut(KeyAction::CameraPreset(
                        CameraView::Iso,
                    ))),
                    Key::Character("1") => Some(Message::KeyShortcut(KeyAction::CameraPreset(
                        CameraView::Top,
                    ))),
                    Key::Character("2") => Some(Message::KeyShortcut(KeyAction::CameraBottom)),
                    Key::Character("3") => Some(Message::KeyShortcut(KeyAction::CameraPreset(
                        CameraView::Front,
                    ))),
                    Key::Character("4") => Some(Message::KeyShortcut(KeyAction::CameraPreset(
                        CameraView::Back,
                    ))),
                    Key::Character("5") => Some(Message::KeyShortcut(KeyAction::CameraPreset(
                        CameraView::Left,
                    ))),
                    Key::Character("6") => Some(Message::KeyShortcut(KeyAction::CameraPreset(
                        CameraView::Right,
                    ))),
                    Key::Character("7") => Some(Message::KeyShortcut(KeyAction::CameraPreset(
                        CameraView::Fit,
                    ))),
                    _ => None,
                };
            }
            if modifiers.alt() {
                return None;
            }
            match key.as_ref() {
                Key::Named(Named::Escape) => Some(Message::KeyShortcut(KeyAction::Escape)),
                // Delete removes the selected object; Backspace is NOT bound (prevents accidental deletion).
                Key::Named(Named::Delete) => Some(Message::KeyShortcut(KeyAction::DeleteSelected)),
                Key::Named(Named::ArrowUp) => Some(Message::KeyShortcut(KeyAction::StepLayer(1))),
                Key::Named(Named::ArrowDown) => {
                    Some(Message::KeyShortcut(KeyAction::StepLayer(-1)))
                }
                Key::Named(Named::ArrowRight) => Some(Message::KeyShortcut(KeyAction::StepMove(1))),
                Key::Named(Named::ArrowLeft) => Some(Message::KeyShortcut(KeyAction::StepMove(-1))),
                Key::Named(Named::Space) => Some(Message::KeyShortcut(KeyAction::TogglePlayback)),
                Key::Character("m" | "M") => Some(Message::KeyShortcut(KeyAction::ToolMove)),
                Key::Character("r" | "R") => Some(Message::KeyShortcut(KeyAction::ToolRotate)),
                Key::Character("s" | "S") => Some(Message::KeyShortcut(KeyAction::ToolScale)),
                Key::Character("f" | "F") => Some(Message::KeyShortcut(KeyAction::LayOnFace)),
                Key::Character("c" | "C") => Some(Message::KeyShortcut(KeyAction::ToolCut)),
                Key::Character("n" | "N") => Some(Message::KeyShortcut(KeyAction::ToolPaint)),
                Key::Character("l" | "L") => {
                    Some(Message::KeyShortcut(KeyAction::ToolSupportPaint))
                }
                Key::Character("p" | "P") => Some(Message::KeyShortcut(KeyAction::ToolSeamPaint)),
                Key::Character("a" | "A") => Some(Message::KeyShortcut(KeyAction::Arrange)),
                Key::Character("u" | "U") => Some(Message::KeyShortcut(KeyAction::ToolMeasure)),
                Key::Character("z" | "Z") => Some(Message::KeyShortcut(KeyAction::CameraPreset(
                    CameraView::Fit,
                ))),
                _ => None,
            }
        }
        _ => None,
    }
}

fn sanitize_file_stem(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' || ch == '.' {
            out.push(ch);
        } else if (ch.is_whitespace() || ch == '/' || ch == '\\') && !out.ends_with('_') {
            out.push('_');
        }
    }
    let trimmed = out.trim_matches(['_', '.']);
    if trimmed.is_empty() {
        "print".into()
    } else {
        trimmed.chars().take(64).collect()
    }
}

fn slice_stream(job: AsyncSliceJob, title: String) -> impl iced::futures::Stream<Item = Message> {
    iced::stream::channel(32, async move |output| {
        let (done_tx, done_rx) = std::sync::mpsc::sync_channel(1);
        let _ = std::thread::Builder::new()
            .name("elysian-slice".into())
            .spawn(move || {
                slice_worker(job, title, output);
                let _ = done_tx.send(());
            });
        let _ = tokio::task::spawn_blocking(move || {
            let _ = done_rx.recv();
        })
        .await;
    })
}

fn slice_worker(
    job: AsyncSliceJob,
    title: String,
    tx: iced::futures::channel::mpsc::Sender<Message>,
) {
    let gen = job.gen;
    let cancel = job.cancel;
    let mut settings = job.settings;
    if let Some(cal_gcode) = job.layer_change_gcode.as_deref() {
        if !cal_gcode.trim().is_empty() {
            if !settings.layer_change_gcode.is_empty() {
                settings.layer_change_gcode.push('\n');
            }
            settings.layer_change_gcode.push_str(cal_gcode);
        }
    }
    let filaments = job.filaments;
    let layer_height_profile = job.layer_height_profile;
    let slice_threads = job.slice_threads;
    let total_plates = job.plates.len().max(1);
    let tx = std::sync::Mutex::new(tx);

    let emit_prog = |label: String, fraction: f32| {
        if let Ok(mut guard) = tx.lock() {
            emit_latest(
                &mut guard,
                Message::SliceProgress {
                    gen,
                    title: title.clone(),
                    label,
                    fraction: fraction.clamp(0.0, 1.0),
                },
            );
        }
    };

    let tag = backend_tag(job.cuda);
    let result: Result<Vec<PlateSliceOutput>, String> = run_with_threads(slice_threads, || {
        if cancel.load(Ordering::Relaxed) {
            return Err("slice cancelled".into());
        }
        // One CUDA context for the whole job, reused sequentially across every
        // object and plate. An explicit request never falls back to the CPU.
        let mut cuda_job = job
            .cuda
            .map(|kind| {
                emit_prog(format!("Starting {}…", kind.label()), 0.02);
                CudaContourJob::new(kind).map_err(|e| cuda_unavailable(kind, &e))
            })
            .transpose()?;

        // Fast parallel path when slicing multiple standard plates via `slice_plates_parallel`
        let can_batch_parallel = cuda_job.is_none()
            && job.plates.len() > 1
            && layer_height_profile.is_none()
            && job.plates.iter().all(|p| p.objects.is_none());

        if can_batch_parallel {
            emit_prog(format!("Slicing {total_plates} plates in parallel…"), 0.10);
            let plate_volumes: Vec<Vec<elysian_model::ModelVolume>> = job
                .plates
                .iter()
                .map(|p| {
                    p.volumes.clone().unwrap_or_else(|| {
                        vec![elysian_model::ModelVolume::model_part(
                            format!("plate_{}", p.plate + 1),
                            p.mesh.clone(),
                            1,
                        )]
                    })
                })
                .collect();
            let sliced_plates = slice_plates_parallel(&plate_volumes, &settings, &cancel, |p| {
                let frac = 0.10 + 0.45 * p.fraction;
                emit_prog(
                    format!("{} ({}/{})", p.stage.label(), p.current, p.total.max(1)),
                    frac,
                );
            })
            .map_err(|e| e.to_string())?;

            let mut outputs = Vec::with_capacity(sliced_plates.len());
            for (idx, (p_in, res)) in job.plates.iter().zip(sliced_plates).enumerate() {
                if cancel.load(Ordering::Relaxed) {
                    return Err("slice cancelled".into());
                }
                let base = 0.55 + 0.40 * (idx as f32 / total_plates as f32);
                emit_prog(
                    format!(
                        "Plate {}: generating G-code & volumetric toolpaths…",
                        p_in.plate + 1
                    ),
                    base,
                );
                let (gcode, processed) =
                    write_gcode_and_process(&settings, &res, &GcodeOptions::default())
                        .map_err(|e| e.to_string())?;
                let est = (processed.summary.time_s > 0.0)
                    .then_some(processed.summary.time_s)
                    .or_else(|| parse_gcode(&gcode).estimated_seconds);
                let toolpaths =
                    preview_pane::toolpath_from_processed(&processed, filaments.clone());
                let status = format!(
                    "sliced plate {} · {} layers @ {}mm (parallel)",
                    p_in.plate + 1,
                    res.layers.len(),
                    settings.layer_height_mm
                );
                outputs.push(PlateSliceOutput {
                    plate: p_in.plate,
                    dirty_gen: p_in.dirty_gen,
                    gcode,
                    estimated_seconds: est,
                    toolpaths,
                    status,
                });
            }
            emit_prog("Slice complete".into(), 1.0);
            return Ok(outputs);
        }

        let mut outputs = Vec::with_capacity(job.plates.len());
        for (idx, p_in) in job.plates.into_iter().enumerate() {
            if cancel.load(Ordering::Relaxed) {
                return Err("slice cancelled".into());
            }
            let base = idx as f32 / total_plates as f32;
            let span = 1.0 / total_plates as f32;

            if let Some(objects) = p_in.objects {
                let plate_no = p_in.plate + 1;
                let on_progress = |p: elysian_slicer::SliceProgress| {
                    let frac = base + span * (0.10 + 0.50 * p.fraction);
                    emit_prog(
                        format!(
                            "Plate {plate_no}: {} ({}/{})",
                            p.stage.label(),
                            p.current,
                            p.total.max(1)
                        ),
                        frac,
                    );
                };
                let results = if let Some(cuda) = cuda_job.as_mut() {
                    emit_prog(
                        format!("Plate {plate_no}: slicing {} objects…", objects.len()),
                        base + span * 0.10,
                    );
                    slice_objects_on_cuda(cuda, &objects, &settings, &cancel, on_progress)
                } else {
                    emit_prog(
                        format!(
                            "Plate {plate_no}: slicing {} objects in parallel…",
                            objects.len()
                        ),
                        base + span * 0.10,
                    );
                    slice_objects_parallel(&objects, &settings, &cancel, on_progress)
                }
                .map_err(|e| e.to_string())?;
                check_print_path_conflicts(&results).map_err(|e| e.to_string())?;
                if cancel.load(Ordering::Relaxed) {
                    return Err("slice cancelled".into());
                }
                emit_prog(
                    format!("Plate {plate_no}: writing G-code & kinematics…"),
                    base + span * 0.65,
                );
                let gcode =
                    write_gcode_for_objects(&settings, &results).map_err(|e| e.to_string())?;
                let processed = process_gcode_moves(&gcode, &settings);
                let est = (processed.summary.time_s > 0.0)
                    .then_some(processed.summary.time_s)
                    .or_else(|| parse_gcode(&gcode).estimated_seconds);
                emit_prog(
                    format!("Plate {plate_no}: building 3D volumetric toolpaths…"),
                    base + span * 0.85,
                );
                let toolpaths =
                    preview_pane::toolpath_from_processed(&processed, filaments.clone());
                let total_layers: usize = results.iter().map(|r| r.layers.len()).sum();
                let status = match job.cuda {
                    None => format!(
                        "sliced {} objects · {} layers (by object, parallel)",
                        results.len(),
                        total_layers
                    ),
                    Some(kind) => format!(
                        "sliced {} objects · {} layers (by object, {kind})",
                        results.len(),
                        total_layers
                    ),
                };
                outputs.push(PlateSliceOutput {
                    plate: p_in.plate,
                    dirty_gen: p_in.dirty_gen,
                    gcode,
                    estimated_seconds: est,
                    toolpaths,
                    status,
                });
            } else {
                let plate_no = p_in.plate + 1;
                emit_prog(
                    format!("Plate {plate_no}: slicing contours & infill…"),
                    base + span * 0.08,
                );
                let on_progress = |p: elysian_slicer::SliceProgress| {
                    let frac = base + span * (0.08 + 0.54 * p.fraction);
                    emit_prog(
                        format!(
                            "Plate {plate_no}: {} ({}/{})",
                            p.stage.label(),
                            p.current,
                            p.total.max(1)
                        ),
                        frac,
                    );
                };
                let profile = layer_height_profile.as_ref();
                let res = match (cuda_job.as_mut(), p_in.volumes) {
                    (Some(cuda), Some(vols)) => slice_volumes_on_cuda(
                        cuda,
                        &vols,
                        &settings,
                        profile,
                        Some(&cancel),
                        on_progress,
                    ),
                    (Some(cuda), None) => slice_mesh_on_cuda(
                        cuda,
                        &p_in.mesh,
                        &settings,
                        profile,
                        Some(&cancel),
                        on_progress,
                    ),
                    (None, Some(vols)) => slice_volumes_with_progress(
                        &vols,
                        &settings,
                        profile,
                        &cancel,
                        &on_progress,
                    ),
                    (None, None) => {
                        slice_with_progress(&p_in.mesh, &settings, profile, &cancel, &on_progress)
                    }
                }
                .map_err(|e| e.to_string())?;
                if cancel.load(Ordering::Relaxed) {
                    return Err("slice cancelled".into());
                }
                emit_prog(
                    format!("Plate {plate_no}: writing G-code & kinematics…"),
                    base + span * 0.68,
                );
                let (gcode, processed) =
                    write_gcode_and_process(&settings, &res, &GcodeOptions::default())
                        .map_err(|e| e.to_string())?;
                let est = (processed.summary.time_s > 0.0)
                    .then_some(processed.summary.time_s)
                    .or_else(|| parse_gcode(&gcode).estimated_seconds);
                emit_prog(
                    format!("Plate {plate_no}: building 3D volumetric toolpaths…"),
                    base + span * 0.88,
                );
                let toolpaths =
                    preview_pane::toolpath_from_processed(&processed, filaments.clone());
                let support = res
                    .layers
                    .iter()
                    .filter(|l| !l.support.is_empty() || !l.support_interface.is_empty())
                    .count();
                let adaptive_tag = if layer_height_profile.is_some() {
                    " · adaptive LH"
                } else {
                    ""
                };
                let status = format!(
                    "sliced {} layers @ {}mm (skirt {} · support {}{adaptive_tag}){tag}",
                    res.layers.len(),
                    settings.layer_height_mm,
                    res.layers.first().map(|l| l.skirt.len()).unwrap_or(0),
                    support
                );
                outputs.push(PlateSliceOutput {
                    plate: p_in.plate,
                    dirty_gen: p_in.dirty_gen,
                    gcode,
                    estimated_seconds: est,
                    toolpaths,
                    status,
                });
            }
        }
        emit_prog("Slice complete".into(), 1.0);
        Ok(outputs)
    });
    let result = match (result, job.cuda) {
        (Err(err), Some(kind)) if !err.contains("cancelled") && !err.contains(kind.label()) => {
            Err(format!("{}: {err}", kind.label()))
        }
        (result, _) => result,
    };

    if let Ok(mut guard) = tx.lock() {
        emit_block(&mut guard, Message::SliceBatchDone { gen, result });
    };
}

/// Sequential by-object slicing on one [`CudaContourJob`]: same contract as
/// `slice_objects_parallel` (no layer-height profile, per-object progress).
fn slice_objects_on_cuda(
    cuda: &mut CudaContourJob,
    objects: &[Vec<elysian_model::ModelVolume>],
    settings: &SliceSettings,
    cancel: &AtomicBool,
    on_progress: impl Fn(elysian_slicer::SliceProgress),
) -> Result<Vec<elysian_slicer::SliceResult>, elysian_slicer::SlicerError> {
    let total = objects.len();
    let mut results = Vec::with_capacity(total);
    for (i, vols) in objects.iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            return Err(elysian_slicer::SlicerError::Cancelled);
        }
        results.push(slice_volumes_on_cuda(
            cuda,
            vols,
            settings,
            None,
            Some(cancel),
            |_| {},
        )?);
        on_progress(elysian_slicer::SliceProgress {
            stage: if i + 1 == total {
                elysian_slicer::SliceStage::Complete
            } else {
                elysian_slicer::SliceStage::Infill
            },
            current: i + 1,
            total,
            fraction: (i + 1) as f32 / total as f32,
        });
    }
    Ok(results)
}

fn cuda_unavailable(kind: CudaKernel, err: &CudaError) -> String {
    format!("{} unavailable: {err}", kind.label())
}

/// Human label for the session backend selection.
fn backend_label(cuda: Option<CudaKernel>) -> &'static str {
    cuda.map_or("Default", CudaKernel::label)
}

/// Suffix for completed-slice status; empty on the default path so its
/// status text is unchanged.
fn backend_tag(cuda: Option<CudaKernel>) -> String {
    cuda.map(|k| format!(" ({k})")).unwrap_or_default()
}

#[allow(dead_code)]
pub(crate) fn role_legend() -> String {
    format!(
        "{} · {} · {} · {} · {}",
        ExtrusionRole::OuterWall.label(),
        ExtrusionRole::InnerWall.label(),
        ExtrusionRole::Infill.label(),
        ExtrusionRole::Support.label(),
        ExtrusionRole::PrimeTower.label()
    )
}

pub(crate) fn format_eta(seconds: f64) -> String {
    let s = seconds.max(0.0) as u64;
    let h = s / 3600;
    let m = (s % 3600) / 60;
    let sec = s % 60;
    if h > 0 {
        format!("{h}h {m}m")
    } else {
        format!("{m}m {sec}s")
    }
}

fn calibration_block_path() -> Option<PathBuf> {
    let rel = PathBuf::from("tests/calibration_block/3D+Printer+Test.3mf");
    let mut candidates = vec![PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(&rel)];
    if let Ok(cwd) = std::env::current_dir() {
        candidates.push(cwd.join(&rel));
    }
    candidates.into_iter().find(|p| p.is_file())
}

fn seed_tray(ams_id: u8, id: u8, filament_type: &str, color: &str, remain: Option<u8>) -> AmsTray {
    AmsTray {
        id,
        ams_id,
        filament_type: filament_type.into(),
        color: color.into(),
        remain,
        ..AmsTray::default()
    }
}

fn lan_from(host: String, code: String, serial: String) -> LanBackend {
    let creds = elysian_protocol::load_from_dir(elysian_protocol::default_config_dir())
        .unwrap_or_else(|_| Default::default());
    LanBackend::new(host, code)
        .with_serial(serial)
        .with_credentials(creds)
}

fn default_slice_settings() -> SliceSettings {
    match elysian_config::bbl_oracle_paths() {
        Some(paths) => {
            let mut settings =
                load_bbl_process(&paths.process).unwrap_or_else(|_| SliceSettings::bbl_0_20());
            let _ = overlay_bbl_profile(&mut settings, &paths.machine);
            let _ = overlay_bbl_profile(&mut settings, &paths.filament);
            settings
        }
        None => SliceSettings::bbl_0_20(),
    }
}

#[cfg(test)]
mod device_sync {
    use super::*;
    use elysian_protocol::DiscoveredPrinter;

    #[test]
    fn discover_fills_lan_code_and_starts_live_monitor() {
        let mut app = App::new_for_gui_test();
        app.imported_printers.push(StudioPrinter {
            serial: "01P00A000000001".into(),
            access_code: "12345678".into(),
        });
        let _ = app.update(Message::Discovered(Ok(vec![DiscoveredPrinter {
            dev_id: "01P00A000000001".into(),
            dev_ip: "192.168.1.20".into(),
            dev_name: "P1S".into(),
            ..Default::default()
        }])));
        assert_eq!(app.host, "192.168.1.20");
        assert_eq!(app.serial, "01P00A000000001");
        assert_eq!(app.access_code, "12345678");
        assert!(app.live_monitor);
        // Respects `camera_auto_start = false` by default!
        assert!(!app.camera_live);
    }

    #[test]
    fn device_tab_starts_live_when_lan_ready() {
        let mut app = App::new_for_gui_test();
        app.host = "192.168.1.20".into();
        app.access_code = "12345678".into();
        app.prefs_state.prefs.camera_auto_start = true;
        let _ = app.update(Message::Workspace(Workspace::Device));
        assert!(app.live_monitor);
        assert!(app.camera_live);
        assert_eq!(app.workspace, Workspace::Device);
    }

    #[test]
    fn devices_loaded_on_prepare_does_not_auto_start_camera() {
        let mut app = App::new_for_gui_test();
        app.workspace = Workspace::Prepare;
        app.prefs_state.prefs.camera_auto_start = true;
        app.has_bearer = true;
        let _ = app.update(Message::DevicesLoaded(Ok(vec![CloudDevice {
            dev_id: "31B00A000000001".into(),
            name: "3DP-31B-705".into(),
            online: true,
            dev_name: "3DP-31B-705".into(),
            access_code: "12345678".into(),
            dev_ver: "01.03.00.00".into(),
        }])));
        assert_eq!(app.serial, "31B00A000000001");
        assert!(
            !app.camera_live,
            "must never auto-start camera on Prepare tab"
        );
        assert!(!app.live_monitor, "must not start MQTT until Device tab");
    }

    #[test]
    fn switching_printers_clears_stale_telemetry_and_host() {
        let mut app = App::new_for_gui_test();
        app.serial = "31B00A000000001".into();
        app.host = "192.168.1.165".into();
        app.access_code = "oldcode1".into();
        app.machine.gcode_state = "RUNNING".into();
        app.hms_lines.push("stale alert".into());
        app.cloud_devices.push(CloudDevice {
            dev_id: "01P00A000000002".into(),
            name: "P1S".into(),
            online: true,
            dev_name: "P1S".into(),
            access_code: "newcode2".into(),
            dev_ver: String::new(),
        });
        let label = app.cloud_devices[0].label();
        let _ = app.update(Message::PickDevice(label));
        assert_eq!(app.serial, "01P00A000000002");
        assert_eq!(app.access_code, "newcode2");
        assert!(app.host.is_empty(), "old printer IP must be cleared");
        assert!(app.hms_lines.is_empty(), "old HMS alerts must be cleared");
        assert!(app.machine.gcode_state.is_empty());
    }

    #[test]
    fn seeded_device_ams_shows_two_unit_readings() {
        let mut app = App::new_for_gui_test();
        app.seed_device_monitor();
        assert_eq!(app.ams.units.len(), 2);
        let a = monitor::ams_unit_summary(&app.ams.units[0]);
        let b = monitor::ams_unit_summary(&app.ams.units[1]);
        assert!(a.contains("RH2"));
        assert!(b.contains("RH4"));
        assert_ne!(a, b);
        let snap = app.snapshot();
        assert!(snap.labels.iter().any(|s| s == "File"));
    }

    #[test]
    fn status_keeps_ams_and_rack_when_push_omits_them() {
        let mut app = App::new_for_gui_test();
        app.ams.trays.push(AmsTray {
            id: 0,
            filament_type: "PLA".into(),
            ..Default::default()
        });
        app.machine.nozzle_rack.supported = true;
        app.machine.ota_version = "01.02.00.00".into();
        app.monitor_fetching = true;
        let snap = MonitorSnapshot {
            line: "IDLE".into(),
            machine: MachineState::default(),
            ams: AmsState::default(),
            hms_lines: Vec::new(),
        };
        let _ = app.update(Message::Status(Ok(Box::new(snap))));
        assert_eq!(app.ams.trays.len(), 1);
        assert_eq!(app.ams.trays[0].filament_type, "PLA");
        assert!(app.machine.nozzle_rack.supported);
        assert_eq!(app.machine.ota_version, "01.02.00.00");
        assert!(!app.monitor_fetching);
    }

    #[test]
    fn status_keeps_rack_slots_when_holder_empty() {
        let mut app = App::new_for_gui_test();
        app.machine.nozzle_rack.supported = true;
        app.machine.nozzle_rack.status = 0;
        app.machine.nozzle_rack.position = 1;
        app.machine
            .nozzle_rack
            .toolhead
            .push(elysian_device::NozzleSlot {
                id: 0,
                diameter: 0.4,
                ..Default::default()
            });
        app.machine
            .nozzle_rack
            .rack
            .push(elysian_device::NozzleSlot {
                id: 0,
                diameter: 0.2,
                ..Default::default()
            });
        assert_eq!(app.machine.nozzle_rack.toolhead.len(), 1);
        app.monitor_fetching = true;
        let mut machine = MachineState::default();
        machine.nozzle_rack.supported = true;
        machine.nozzle_rack.status = -1;
        machine.nozzle_rack.position = -1;
        let snap = MonitorSnapshot {
            line: "IDLE".into(),
            machine,
            ams: AmsState::default(),
            hms_lines: Vec::new(),
        };
        let _ = app.update(Message::Status(Ok(Box::new(snap))));
        assert_eq!(app.machine.nozzle_rack.toolhead.len(), 1);
        assert_eq!(app.machine.nozzle_rack.rack.len(), 1);
        assert_eq!(app.machine.nozzle_rack.status, 0);
        assert_eq!(app.machine.nozzle_rack.position, 1);
        assert!(app.machine.nozzle_rack.supported);
        assert!(!app.monitor_fetching);
    }

    #[test]
    fn hotend_rack_hidden_until_holder_reported() {
        let mut app = App::new_for_gui_test();
        app.seed_device_monitor();
        assert!(!app.machine.nozzle_rack.supported);
        assert!(app.rack_pane().is_none());
        app.machine.nozzle_rack.supported = true;
        assert!(app.rack_pane().is_some());
        let _ = app.update(Message::RackReadAll);
        assert_eq!(app.rack_pending, Some(RackPending::ReadAll));
        let _ = app.update(Message::RackMove(1));
        assert_eq!(app.rack_pending, Some(RackPending::Move(1)));
    }

    #[test]
    fn ams_dryness_defaults_to_no_spool_rotate() {
        let app = App::new_for_gui_test();
        assert!(!app.dry_rotate);
    }

    #[test]
    fn new_project_clears_plate() {
        let mut app = App::new_for_gui_test();
        assert!(!app.model.as_ref().unwrap().objects.is_empty());
        let _ = app.update(Message::NewProject);
        assert!(app.model.as_ref().unwrap().objects.is_empty());
        assert!(app.project_file.is_none());
        assert_eq!(app.workspace, Workspace::Prepare);
        assert_eq!(app.status, "new project");
    }

    #[test]
    fn open_recent_switches_to_prepare_with_progress() {
        let mut app = App::new_for_gui_test();
        app.workspace = Workspace::Home;
        let path = std::env::temp_dir().join(format!(
            "elysian-ui-open-progress-{}.3mf",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        App::write_recent_preview_3mf(&path).unwrap();
        let _ = app.update(Message::OpenRecent(path.clone()));
        assert_eq!(app.workspace, Workspace::Prepare);
        assert!(app.busy);
        let progress = app.load_progress.as_ref().expect("progress overlay");
        assert!(progress.fraction > 0.0);
        assert!(progress.fraction < 1.0);
        assert!(progress.label.to_ascii_lowercase().contains("open"));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn load_progress_message_updates_overlay() {
        let mut app = App::new_for_gui_test();
        app.workspace = Workspace::Home;
        app.busy = true;
        app.load_gen = 3;
        let _ = app.update(Message::LoadProgress {
            gen: 3,
            label: "Parsing object meshes (0/1)…".into(),
            fraction: 0.2,
        });
        assert_eq!(app.workspace, Workspace::Home);
        let progress = app.load_progress.as_ref().expect("progress");
        assert_eq!(progress.label, "Parsing object meshes (0/1)…");
        assert!((progress.fraction - 0.2).abs() < f32::EPSILON);
        assert_eq!(app.status, "Parsing object meshes (0/1)…");
        let _ = app.update(Message::LoadProgress {
            gen: 99,
            label: "stale".into(),
            fraction: 0.9,
        });
        assert_eq!(
            app.load_progress.as_ref().unwrap().label,
            "Parsing object meshes (0/1)…"
        );
    }

    #[test]
    fn chamber_jpeg_stores_image_handle() {
        let mut app = App::new_for_gui_test();
        let rgba = vec![
            255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 255, 255,
        ];
        let _ = app.update(Message::ChamberShot(Ok(ChamberResult::Jpeg {
            bytes: 128,
            width: 2,
            height: 2,
            rgba,
            stats: elysian_protocol::CameraFrameStats::default(),
        })));
        assert!(app.chamber_handle.is_some());
        assert_eq!((app.chamber_width, app.chamber_height), (2, 2));
        assert!(app.camera_note.is_empty());
    }

    #[test]
    fn chamber_shot_two_frames_replace_handle_size() {
        let mut app = App::new_for_gui_test();
        let _ = app.update(Message::ChamberShot(Ok(ChamberResult::Jpeg {
            bytes: 10,
            width: 8,
            height: 8,
            rgba: vec![255; 8 * 8 * 4],
            stats: elysian_protocol::CameraFrameStats::default(),
        })));
        assert_eq!((app.chamber_width, app.chamber_height), (8, 8));
        let _ = app.update(Message::ChamberShot(Ok(ChamberResult::Jpeg {
            bytes: 20,
            width: 16,
            height: 8,
            rgba: vec![0; 16 * 8 * 4],
            stats: elysian_protocol::CameraFrameStats::default(),
        })));
        assert!(app.chamber_handle.is_some());
        assert_eq!((app.chamber_width, app.chamber_height), (16, 8));
    }

    #[test]
    fn camera_play_stop_toggle_live_flag() {
        let mut app = App::new_for_gui_test();
        app.host = "192.168.1.20".into();
        app.access_code = "12345678".into();
        let _ = app.update(Message::CameraPlay);
        assert!(app.camera_live);
        let _ = app.update(Message::CameraStop);
        assert!(!app.camera_live);
    }

    #[test]
    fn camera_play_cloud_without_lan_explains_jpeg() {
        let mut app = App::new_for_gui_test();
        app.has_bearer = true;
        let _ = app.update(Message::CameraPlay);
        assert!(!app.camera_live);
        assert!(app.camera_note.contains("JPEG"));
        let _ = app.update(Message::CameraLan(Ok(vec![])));
        assert!(!app.camera_live);
        assert_eq!(app.camera_note, monitor::CAMERA_CLOUD_NEED_LAN);
    }

    #[test]
    fn pick_device_uses_bind_access_code() {
        let mut app = App::new_for_gui_test();
        app.cloud_devices.push(CloudDevice {
            dev_id: "01H2C0000000001".into(),
            name: "H2C".into(),
            online: true,
            dev_name: "H2C".into(),
            access_code: "abcd1234".into(),
            dev_ver: String::new(),
        });
        let label = app.cloud_devices[0].label();
        let _ = app.update(Message::PickDevice(label));
        assert_eq!(app.serial, "01H2C0000000001");
        assert_eq!(app.access_code, "abcd1234");
    }

    #[test]
    fn camera_play_cloud_uses_ssdp_ip_and_imported_code() {
        let mut app = App::new_for_gui_test();
        app.has_bearer = true;
        app.serial = "01P00A000000001".into();
        app.imported_printers.push(StudioPrinter {
            serial: "01P00A000000001".into(),
            access_code: "12345678".into(),
        });
        let _ = app.update(Message::CameraLan(Ok(vec![DiscoveredPrinter {
            dev_id: "01P00A000000001".into(),
            dev_ip: "192.168.1.20".into(),
            dev_name: "P1S".into(),
            ..Default::default()
        }])));
        assert_eq!(app.host, "192.168.1.20");
        assert_eq!(app.access_code, "12345678");
        assert!(app.camera_live);
    }

    #[test]
    fn camera_play_ignores_ssdp_for_other_serial() {
        let mut app = App::new_for_gui_test();
        app.has_bearer = true;
        app.serial = "01P00A000000001".into();
        app.imported_printers.push(StudioPrinter {
            serial: "01P00A000000001".into(),
            access_code: "12345678".into(),
        });
        let _ = app.update(Message::CameraLan(Ok(vec![DiscoveredPrinter {
            dev_id: "01X00A999999999".into(),
            dev_ip: "10.0.0.9".into(),
            ..Default::default()
        }])));
        assert!(app.host.is_empty());
        assert!(app.camera_live);
        assert_eq!(app.camera_note, monitor::CAMERA_CLOUD_TUTK);
    }

    #[test]
    fn camera_play_cloud_serial_starts_tutk_without_lan() {
        let mut app = App::new_for_gui_test();
        app.has_bearer = true;
        app.serial = "01P00A000000001".into();
        let _ = app.update(Message::CameraPlay);
        assert!(app.camera_live);
        assert_eq!(app.camera_note, monitor::CAMERA_CLOUD_TUTK);
    }

    #[test]
    fn rtsps_note_does_not_stop_jpeg_retry() {
        let mut app = App::new_for_gui_test();
        app.camera_live = true;
        let _ = app.update(Message::ChamberShot(Ok(ChamberResult::Rtsps {
            detail: "RTSPS :322 (no H.264 this pass) rtsps://x · v=0".into(),
        })));
        assert!(app.camera_live);
        assert!(app.camera_note.contains("RTSPS :322"));
    }

    #[test]
    fn export_writes_gcode_3mf_without_lan_send() {
        let mut app = App::new_for_gui_test();
        app.last_gcode = Some("; LAYER\nG1 X1\n".into());
        app.print_export = true;
        app.host.clear();
        app.access_code.clear();
        let _ = app.update(Message::Send);
        assert!(!app.status.contains("printer IP"));
        assert!(!app.status.contains("FTPS"));

        let path = std::env::temp_dir().join(format!(
            "elysian-ui-export-test-{}.gcode.3mf",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let bytes = app
            .build_exported_3mf_bytes(ExportPlatesScope::CurrentPlate)
            .unwrap();
        std::fs::write(&path, &bytes).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        assert!(bytes.starts_with(b"PK"));
        let _ = app.update(Message::ExportPicked(Some(path.clone())));
        assert!(app.status.contains("exporting"));
        let _ = app.update(Message::ExportFinished(Ok(path.clone())));
        assert!(app.status.to_ascii_lowercase().contains("exported"));
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn send_without_gcode_stays_slice_before_send() {
        let mut app = App::new_for_gui_test();
        app.print_export = false;
        app.last_gcode = None;
        let _ = app.update(Message::Send);
        assert_eq!(app.status, "slice before send");
    }

    #[test]
    fn slice_all_uses_parallel_batch_and_populates_plate_cache() {
        let mut app = App::new_for_gui_test();
        if let Some(model) = app.model.as_mut().map(Arc::make_mut) {
            model.plates.push(elysian_model::PartPlate {
                name: "Plate 2".into(),
                object_indices: vec![0],
                locked: false,
            });
        }
        assert_eq!(app.plate_count(), 2);
        let _ = app.update(Message::SliceAll(true));
        let _ = app.update(Message::Slice);
        assert!(app.busy);
        assert!(app.slice_progress.is_some());
        assert!(app.slice_cancel.is_some());
        let gen = app.slice_gen;
        let dirty = app.slice_dirty_gen;
        let _ = app.update(Message::SliceBatchDone {
            gen,
            result: Ok(vec![
                PlateSliceOutput {
                    plate: 0,
                    dirty_gen: dirty,
                    gcode: "; plate 1".into(),
                    estimated_seconds: Some(120.0),
                    toolpaths: ToolpathBuffer::default(),
                    status: "plate 1 ok".into(),
                },
                PlateSliceOutput {
                    plate: 1,
                    dirty_gen: dirty,
                    gcode: "; plate 2".into(),
                    estimated_seconds: Some(240.0),
                    toolpaths: ToolpathBuffer::default(),
                    status: "plate 2 ok".into(),
                },
            ]),
        });
        assert!(!app.busy);
        assert_eq!(app.plate_slice_cache.len(), 2);
        assert_eq!(app.last_gcode.as_deref(), Some("; plate 1"));
        let _ = app.update(Message::Plate(1));
        assert_eq!(app.last_gcode.as_deref(), Some("; plate 2"));
        assert_eq!(app.estimated_seconds, Some(240.0));
        let _ = app.update(Message::Plate(0));
        assert_eq!(app.last_gcode.as_deref(), Some("; plate 1"));
    }

    /// Run the real slice worker on the job `Message::Slice` would start for
    /// the current plate, and feed its final message back through `update`.
    fn slice_current_plate_on_worker(app: &mut App) -> Vec<Message> {
        app.sync_print_sequence_from_flag();
        let input = app.build_plate_slice_input(app.plate);
        let (job, title) = app
            .prepare_async_slice(vec![input], "Slicing test plate".into())
            .expect("slice job starts");
        let (tx, rx) = iced::futures::channel::mpsc::channel(32);
        let worker = std::thread::spawn(move || slice_worker(job, title, tx));
        let messages: Vec<Message> =
            iced::futures::executor::block_on(iced::futures::StreamExt::collect(rx));
        worker.join().expect("slice worker");
        for m in &messages {
            let _ = app.update(m.clone());
        }
        messages
    }

    #[cfg(not(feature = "cuda"))]
    #[test]
    fn cuda_selection_without_cuda_build_fails_with_rebuild_hint_and_no_result() {
        for (kernel, label) in [
            (CudaKernel::Simt, "CUDA SIMT"),
            (CudaKernel::Tile, "CUDA Tile"),
        ] {
            let mut app = App::new_for_gui_test();
            let _ = app.update(Message::ToggleSliceMenu);
            let _ = app.update(Message::SliceCuda(Some(kernel)));
            assert!(!app.slice_menu_open);

            let messages = slice_current_plate_on_worker(&mut app);
            let done = messages.iter().rev().find_map(|m| match m {
                Message::SliceBatchDone { result, .. } => Some(result),
                _ => None,
            });
            assert!(
                matches!(done, Some(Err(_))),
                "{label} must fail, not fall back"
            );
            assert!(!app.busy);
            assert!(
                app.status.contains(label) && app.status.contains("--features cuda"),
                "status must name the kernel and the rebuild hint: {}",
                app.status
            );
            assert!(app.last_gcode.is_none(), "no slice result may be shown");
            assert!(app.plate_slice_cache.is_empty());
            assert!(!app.plate_is_fresh(0));
        }
    }

    #[test]
    fn cuda_selection_labels_slice_progress() {
        let mut app = App::new_for_gui_test();
        let _ = app.update(Message::SliceCuda(Some(CudaKernel::Tile)));
        let _ = app.update(Message::Slice);
        assert!(app.busy);
        assert_eq!(app.status, "slicing (CUDA Tile)…");
        let title = &app.slice_progress.as_ref().expect("progress").title;
        assert!(title.ends_with("(CUDA Tile)"), "{title}");
    }

    #[test]
    fn switching_slice_backend_marks_plate_results_stale() {
        let mut app = App::new_for_gui_test();
        let _ = slice_current_plate_on_worker(&mut app);
        assert!(app.plate_is_fresh(0));
        assert!(app.last_gcode.is_some());

        let _ = app.update(Message::SliceCuda(Some(CudaKernel::Simt)));
        assert!(
            !app.plate_is_fresh(0),
            "default-backend result must go stale"
        );
        assert!(app.last_gcode.is_none());
        assert!(!app.apply_cached_plate_slice(0));
        let _ = app.update(Message::Plate(0));
        assert!(app.last_gcode.is_none(), "stale result must not reappear");

        let _ = app.update(Message::SliceCuda(None));
        assert!(!app.plate_is_fresh(0));
    }

    #[test]
    fn switching_slice_backend_cancels_in_flight_slice() {
        let mut app = App::new_for_gui_test();
        let _ = app.update(Message::Slice);
        let flag = app.slice_cancel.clone().expect("cancel flag");
        let gen = app.slice_gen;
        let dirty = app.plate_dirty_gen(0);
        let _ = app.update(Message::SliceCuda(Some(CudaKernel::Tile)));
        assert!(flag.load(Ordering::Relaxed));
        assert!(!app.busy);
        let _ = app.update(Message::SliceBatchDone {
            gen,
            result: Ok(vec![PlateSliceOutput {
                plate: 0,
                dirty_gen: dirty,
                gcode: "; default backend".into(),
                estimated_seconds: None,
                toolpaths: ToolpathBuffer::default(),
                status: "sliced".into(),
            }]),
        });
        assert!(
            app.last_gcode.is_none(),
            "old-backend result must be dropped"
        );
        assert!(app.plate_slice_cache.is_empty());
    }

    #[test]
    fn default_backend_slice_is_unchanged() {
        let mut app = App::new_for_gui_test();
        let _ = app.update(Message::SliceCuda(None));
        assert_eq!(
            app.status, "20mm cube on bed",
            "re-selecting Default is a no-op"
        );
        let _ = app.update(Message::Slice);
        assert_eq!(app.status, "slicing…");
        assert_eq!(
            app.slice_progress.as_ref().map(|p| p.title.as_str()),
            Some("Slicing Plate 1")
        );
        let _ = app.update(Message::CancelSlice);

        let _ = slice_current_plate_on_worker(&mut app);
        assert!(app.plate_is_fresh(0));
        assert!(app.status.starts_with("sliced "), "{}", app.status);
        assert!(!app.status.contains("cuda"), "{}", app.status);
    }

    /// Hardware: the real menu message and slice worker run each CUDA kernel
    /// and produce the same G-code as the Default (CPU/Vulkan) path.
    #[cfg(feature = "cuda")]
    #[test]
    fn cuda_menu_selection_slices_on_gpu_and_matches_default() {
        let mut app = App::new_for_gui_test();
        let _ = slice_current_plate_on_worker(&mut app);
        let default_gcode = app.last_gcode.clone().expect("default slice gcode");
        for kernel in [CudaKernel::Simt, CudaKernel::Tile] {
            let _ = app.update(Message::ToggleSliceMenu);
            let _ = app.update(Message::SliceCuda(Some(kernel)));
            assert!(
                app.last_gcode.is_none(),
                "switching backend clears stale gcode"
            );
            let _ = slice_current_plate_on_worker(&mut app);
            assert!(
                app.status.ends_with(&format!("({kernel})")),
                "{kernel}: {}",
                app.status
            );
            assert!(app.plate_is_fresh(0));
            assert_eq!(
                app.last_gcode.as_deref(),
                Some(default_gcode.as_str()),
                "{kernel} gcode differs from Default"
            );
        }
    }

    /// Hardware: Slice All on two plates runs each CUDA kernel sequentially on
    /// one job and yields the same per-plate G-code as Default's parallel batch.
    #[cfg(feature = "cuda")]
    #[test]
    fn cuda_slice_all_matches_default_per_plate() {
        fn slice_all_on_worker(app: &mut App) -> Vec<(usize, String, String)> {
            app.sync_print_sequence_from_flag();
            let plates = (0..app.plate_count())
                .map(|i| app.build_plate_slice_input(i))
                .collect();
            let (job, title) = app
                .prepare_async_slice(plates, "Slicing test plates".into())
                .expect("slice job starts");
            let (tx, rx) = iced::futures::channel::mpsc::channel(32);
            let worker = std::thread::spawn(move || slice_worker(job, title, tx));
            let messages: Vec<Message> =
                iced::futures::executor::block_on(iced::futures::StreamExt::collect(rx));
            worker.join().expect("slice worker");
            let outputs = messages
                .into_iter()
                .rev()
                .find_map(|m| match m {
                    Message::SliceBatchDone { result, .. } => Some(result),
                    _ => None,
                })
                .expect("batch result")
                .expect("slice ok");
            outputs
                .into_iter()
                .map(|o| (o.plate, o.gcode, o.status))
                .collect()
        }

        let mut app = App::new_for_gui_test();
        if let Some(model) = app.model.as_mut().map(Arc::make_mut) {
            model.plates.push(elysian_model::PartPlate {
                name: "Plate 2".into(),
                object_indices: vec![0],
                locked: false,
            });
        }
        assert_eq!(app.plate_count(), 2);
        let default: Vec<_> = slice_all_on_worker(&mut app);
        assert_eq!(default.len(), 2);
        for kernel in [CudaKernel::Simt, CudaKernel::Tile] {
            let _ = app.update(Message::SliceCuda(Some(kernel)));
            let got = slice_all_on_worker(&mut app);
            assert_eq!(got.len(), 2, "{kernel}");
            for ((plate, gcode, status), (want_plate, want_gcode, _)) in got.iter().zip(&default) {
                assert_eq!(plate, want_plate);
                assert!(status.ends_with(&format!("({kernel})")), "{status}");
                assert!(gcode == want_gcode, "{kernel} plate {plate} gcode differs");
            }
        }
    }

    #[test]
    fn slice_backend_is_not_persisted_to_prefs_profile_or_3mf() {
        let dir = std::env::temp_dir().join(format!("elysian-ui-cuda-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut app = App::new_for_gui_test();
        let default_3mf = dir.join("default.3mf");
        app.write_project_blocking(&default_3mf).unwrap();
        let default_prefs = serde_json::to_string(&app.prefs_state.prefs).unwrap();
        let default_settings = app.settings.clone();

        let _ = app.update(Message::SliceCuda(Some(CudaKernel::Tile)));
        let cuda_3mf = dir.join("cuda.3mf");
        app.write_project_blocking(&cuda_3mf).unwrap();
        assert_eq!(
            std::fs::read(&default_3mf).unwrap(),
            std::fs::read(&cuda_3mf).unwrap(),
            "3MF project must not record the session backend"
        );
        assert_eq!(
            serde_json::to_string(&app.prefs_state.prefs).unwrap(),
            default_prefs
        );
        assert_eq!(app.settings, default_settings);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn cancel_slice_sets_atomic_flag_and_clears_progress() {
        let mut app = App::new_for_gui_test();
        let _ = app.update(Message::Slice);
        assert!(app.busy);
        let flag = app.slice_cancel.clone().expect("cancel flag");
        assert!(!flag.load(Ordering::Relaxed));
        let _ = app.update(Message::CancelSlice);
        assert!(flag.load(Ordering::Relaxed));
        assert!(!app.busy);
        assert!(app.slice_progress.is_none());
        assert!(app.status.to_ascii_lowercase().contains("cancelled"));
    }

    #[test]
    fn send_with_gcode_opens_print_modal_and_escape_closes() {
        let mut app = App::new_for_gui_test();
        app.last_gcode = Some("; gcode".into());
        assert!(!app.print_modal.open);
        let _ = app.update(Message::Send);
        assert!(app.print_modal.open);
        let _ = app.update(Message::KeyShortcut(KeyAction::Escape));
        assert!(!app.print_modal.open);
    }

    #[test]
    fn keyboard_shortcuts_switch_tools_and_preview_layers() {
        let mut app = App::new_for_gui_test();
        app.workspace = Workspace::Prepare;
        let _ = app.update(Message::KeyShortcut(KeyAction::ToolMove));
        assert_eq!(app.scene.tool, PlaterTool::Move);
        let _ = app.update(Message::KeyShortcut(KeyAction::ToolRotate));
        assert_eq!(app.scene.tool, PlaterTool::Rotate);
        let _ = app.update(Message::KeyShortcut(KeyAction::ToolScale));
        assert_eq!(app.scene.tool, PlaterTool::Scale);
        let _ = app.update(Message::KeyShortcut(KeyAction::Escape));
        assert_eq!(app.scene.tool, PlaterTool::Orbit);
    }

    #[test]
    fn preview_without_gcode_starts_slice() {
        let mut app = App::new_for_gui_test();
        app.prefs_state.prefs.auto_slice = true;
        assert!(app.last_gcode.is_none());
        let _ = app.update(Message::Workspace(Workspace::Preview));
        assert!(app.busy);
        assert_eq!(app.status, "slicing…");
    }

    #[test]
    fn preview_without_gcode_respects_auto_slice_off() {
        let mut app = App::new_for_gui_test();
        app.prefs_state.prefs.auto_slice = false;
        assert!(app.last_gcode.is_none());
        let _ = app.update(Message::Workspace(Workspace::Preview));
        assert!(!app.busy);
    }

    #[test]
    fn per_plate_dirty_cache_rejects_stale_plate_after_edit() {
        let mut app = App::new_for_gui_test();
        app.slice_cpu_blocking();
        assert!(app.plate_is_fresh(0));
        let _ = app.update(Message::WallLoops(4));
        assert!(
            !app.plate_is_fresh(0),
            "process mutation must invalidate cache"
        );
        assert!(
            !app.apply_cached_plate_slice(0),
            "stale cache must not be applied"
        );
    }

    #[test]
    fn per_slot_filament_overrides_survive_slot_switch() {
        let mut app = App::new_for_gui_test();
        let _ = app.update(Message::AddFilamentSlot);
        let _ = app.update(Message::SelectFilamentSlot(0));
        let _ = app.update(Message::NozzleTemp(235.0));
        let _ = app.update(Message::ParamPaEnable(true));
        let _ = app.update(Message::ParamPa(0.035));
        let _ = app.update(Message::SelectFilamentSlot(1));
        let _ = app.update(Message::NozzleTemp(205.0));
        let _ = app.update(Message::SelectFilamentSlot(0));
        assert_eq!(app.settings.temperature_c, 235);
        assert!(app.settings.enable_pressure_advance);
        assert!((app.settings.pressure_advance - 0.035).abs() < 1e-6);
    }

    #[test]
    fn prefs_cancel_reverts_unsaved_theme_and_grid() {
        let mut app = App::new_for_gui_test();
        assert_eq!(
            app.prefs_state.prefs.appearance,
            prefs::AppearanceTheme::StudioDark
        );
        assert!(app.scene.show_grid);
        let _ = app.update(Message::Prefs(prefs::PrefsMsg::Open));
        let _ = app.update(Message::Prefs(prefs::PrefsMsg::Appearance(
            prefs::AppearanceTheme::StudioLight,
        )));
        let _ = app.update(Message::Prefs(prefs::PrefsMsg::ShowGrid(false)));
        assert!(!app.scene.show_grid);
        let _ = app.update(Message::Prefs(prefs::PrefsMsg::Close));
        assert_eq!(
            app.prefs_state.prefs.appearance,
            prefs::AppearanceTheme::StudioDark
        );
        assert!(app.scene.show_grid);
    }

    #[test]
    fn backspace_does_not_trigger_delete_shortcut() {
        let evt = iced::Event::Keyboard(iced::keyboard::Event::KeyPressed {
            key: iced::keyboard::Key::Named(iced::keyboard::key::Named::Backspace),
            modified_key: iced::keyboard::Key::Named(iced::keyboard::key::Named::Backspace),
            physical_key: iced::keyboard::key::Physical::Code(iced::keyboard::key::Code::Backspace),
            location: iced::keyboard::Location::Standard,
            modifiers: iced::keyboard::Modifiers::empty(),
            text: None,
            repeat: false,
        });
        assert!(on_window_event(
            evt,
            iced::event::Status::Ignored,
            iced::window::Id::unique()
        )
        .is_none());
    }

    #[test]
    fn preview_with_gcode_does_not_reslice() {
        let mut app = App::new_for_gui_test();
        app.last_gcode = Some("; already".into());
        let _ = app.update(Message::Workspace(Workspace::Preview));
        assert!(!app.busy);
        assert_ne!(app.status, "slicing…");
    }

    #[test]
    fn stop_without_confirm_does_not_send() {
        let mut app = App::new_for_gui_test();
        let _ = app.update(Message::Stop);
        assert!(app.stop_confirm);
        let _ = app.update(Message::StopCancel);
        assert!(!app.stop_confirm);
    }

    #[test]
    fn print_speed_ignored_when_idle() {
        let mut app = App::new_for_gui_test();
        app.machine.gcode_state = "IDLE".into();
        app.toasts.clear();
        let _ = app.update(Message::PrintSpeed(2));
        assert!(app.toasts.iter().any(|t| t.contains("during printing")));
        app.machine.gcode_state = "RUNNING".into();
        app.toasts.clear();
        let _ = app.update(Message::PrintSpeed(2));
        assert!(!app.toasts.iter().any(|t| t.contains("during printing")));
    }

    #[test]
    fn ams_load_uses_tray_and_nozzle_temps() {
        let mut app = App::new_for_gui_test();
        app.settings.temperature_c = 210;
        app.machine.nozzle_temp_c = 219.0;
        app.ams.trays = vec![AmsTray {
            id: 1,
            ams_id: 0,
            filament_type: "PLA".into(),
            temp: Some(255.0),
            ..AmsTray::default()
        }];
        assert_eq!(app.ams_filament_temps(0, 1), (219, 255));
        app.ams.trays[0].temp = None;
        assert_eq!(app.ams_filament_temps(0, 1), (219, 210));
        app.machine.nozzle_temp_c = 0.0;
        assert_eq!(app.ams_filament_temps(0, 1), (210, 210));
    }

    #[test]
    fn support_paint_overlay_hidden_until_tool() {
        let mut app = App::new_for_gui_test();
        app.seed_support_paint_cube();
        assert_eq!(
            app.paint_overlay_count(),
            0,
            "default Prepare is plastic only"
        );
        let _ = app.update(Message::PaintSupport);
        assert!(
            app.paint_overlay_count() >= 2,
            "support paint tool should show imported blockers"
        );
        let _ = app.update(Message::PaintSeam);
        assert_eq!(
            app.paint_overlay_count(),
            0,
            "seam tool must not show support blockers"
        );
        let _ = app.update(Message::PaintClear);
        assert_eq!(app.paint_overlay_count(), 0);
    }

    #[test]
    fn axes_toggle_and_transform_tool_show_gizmo() {
        let mut app = App::new_for_gui_test();
        assert!(app.show_axes());
        assert!(!app.gizmo_visible(), "Orbit hides axes until hover");
        let _ = app.update(Message::PlaterTool(PlaterTool::Move));
        assert!(
            app.gizmo_visible(),
            "Move always shows axes when toggle is on"
        );
        let _ = app.update(Message::ShowAxes(false));
        assert!(!app.show_axes());
        assert!(!app.gizmo_visible());
        let _ = app.update(Message::ShowAxes(true));
        assert!(app.gizmo_visible());
        let _ = app.update(Message::PlaterTool(PlaterTool::Orbit));
        assert!(!app.gizmo_visible());
        let _ = app.update(Message::Viewport(ViewportEvent::CursorMoved {
            ndc_x: 0.0,
            ndc_y: 0.0,
            aspect: 1.5,
            viewport_h: 800.0,
        }));
        // NDC origin may or may not hit the cube depending on camera; hover uses AABB ray.
        let _ = app.update(Message::Viewport(ViewportEvent::CursorLeft));
        assert!(!app.gizmo_visible());
    }
}
