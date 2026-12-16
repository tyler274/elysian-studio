#![forbid(unsafe_code)]

use elysian_alloc as _;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::{Duration, Instant};

use clap::{Parser, Subcommand};
use elysian_config::{
    bbl_oracle_paths, load_bbl_process, overlay_bbl_profile, project_settings_json, ConfigError,
    FuzzySkinType, InfillPattern, IroningType, SeamPosition, SliceSettings, SupportType,
    SurfacePattern, TopOneWallType, WallGenerator,
};
use elysian_device::{AmsState, Frame, HmsCode, MachineState, PrintJob, PrinterBackend};
use elysian_gcode::{
    format_time_dhms, process_gcode_moves, write_gcode, write_gcode_and_process,
    write_gcode_for_objects, GcodeOptions, MoveRole, ProcessedToolpath,
};
use elysian_gpu::{
    clusterize, slice_mesh_on_cuda, slice_on_vulkan, slice_volumes_on_cuda,
    slice_volumes_with_gpu_or_cpu, slice_with_gpu_or_cpu, CudaContourJob, SliceBackend,
    SliceRequest,
};
use elysian_io::{load_3mf_timed, load_model, read_3mf_thumbnail};
use elysian_protocol::{
    bind, camera_serial_from_bind, capture_chamber, cloud_print, default_config_dir, hms,
    import_studio, install_app_cert, jpeg_to_frame, load_cloud_session, load_from_dir,
    load_lan_codes, load_spools, mqtt, pack_gcode_3mf, pack_sliced_3mf, peek_peer_cn, presets_sync,
    refresh_catalog, save_cloud_session, send_gcode_line, stream_ttcode_frames_with_opts,
    tunnel6000, CameraFrameStats, ChamberCapture, CloudApi, CloudBackend, CloudSession, LanBackend,
    LoginResult, MqttSession, PlatePackInput, ProjectFileOpts, SessionConfig, SessionEvent,
    SessionSnapshot, SliceFilamentInfo, SliceObjectInfo, Sliced3mfInput, TransportMode,
    TutkPathMode, LAN_MQTT_PORT,
};
use elysian_slicer::{
    check_print_path_conflicts, slice_mesh, slice_mesh_with_profile, slice_objects_parallel,
    slice_volumes_with_profile, LayerHeightProfile,
};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum CliError {
    #[error(transparent)]
    Io(#[from] elysian_io::IoError),
    #[error(transparent)]
    Slice(#[from] elysian_slicer::SlicerError),
    #[error(transparent)]
    Gcode(#[from] elysian_gcode::GcodeError),
    #[error(transparent)]
    Gpu(#[from] elysian_gpu::GpuError),
    #[error(transparent)]
    StdIo(#[from] std::io::Error),
    #[error(transparent)]
    Config(#[from] ConfigError),
    #[error(
        "unknown infill pattern '{0}' (rectilinear|grid|concentric|gyroid|honeycomb|3dhoneycomb|lightning|adaptivecubic|supportcubic)"
    )]
    InfillPattern(String),
    #[error("unknown seam '{0}' (aligned|rear|nearest|random)")]
    Seam(String),
    #[error("unknown ironing '{0}' (off|top|topmost|solid)")]
    Ironing(String),
    #[error("unknown wall generator '{0}' (classic|arachne)")]
    WallGenerator(String),
    #[error("unknown support type '{0}' (classic|tree)")]
    SupportType(String),
    #[error("unknown surface pattern '{0}' (rectilinear|monotonic|monotonicline|concentric)")]
    SurfacePattern(String),
    #[error("unknown one-wall-top '{0}' (off|all|topmost)")]
    TopOneWall(String),
    #[error("unknown fuzzy-skin '{0}' (none|external|all|allwalls)")]
    FuzzySkin(String),
    #[error("{0}")]
    Message(String),
}

#[derive(Parser)]
#[command(
    name = "elysian-cli",
    about = "Headless Elysian Studio slicer & printer CLI (Rust rewrite)"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
#[allow(clippy::large_enum_variant)]
enum Commands {
    /// Slice an STL or 3MF to G-code (Vulkan plane intersection when available).
    Slice {
        input: PathBuf,
        #[arg(short, long, required_unless_present = "export_gcode_3mf")]
        output: Option<PathBuf>,
        /// Bambu process JSON (follows `inherits` in the same directory).
        #[arg(long)]
        settings: Option<PathBuf>,
        /// Load upstream `0.20mm Standard @BBL H2C` (15% grid, brim 5, 5 top shells).
        #[arg(long)]
        bbl_0_20: bool,
        #[arg(long)]
        layer_height: Option<f64>,
        /// First layer height in millimeters (C++ `initial_layer_print_height`).
        #[arg(long)]
        first_layer: Option<f64>,
        #[arg(long)]
        infill: Option<f64>,
        #[arg(long)]
        walls: Option<u32>,
        #[arg(long)]
        infill_pattern: Option<String>,
        #[arg(long)]
        seam: Option<String>,
        /// Skirt loops around the first layer (0 disables).
        #[arg(long)]
        skirt: Option<u32>,
        /// Gap from object/brim to the innermost skirt loop, millimeters.
        #[arg(long)]
        skirt_distance: Option<f64>,
        /// Outer brim width in millimeters (0 disables).
        #[arg(long)]
        brim: Option<f64>,
        /// Generate supports under overhangs (type from settings, default classic).
        #[arg(long)]
        support: bool,
        /// `normal(auto)` columns or `tree(auto)` slim trunks (`classic`|`tree`).
        #[arg(long)]
        support_type: Option<String>,
        /// Overhang threshold from vertical, degrees.
        #[arg(long)]
        support_angle: Option<f64>,
        /// Solid bottom shell layers.
        #[arg(long)]
        bottom: Option<u32>,
        /// Solid top shell layers.
        #[arg(long)]
        top: Option<u32>,
        /// Ironing: off, top, topmost, or solid.
        #[arg(long)]
        ironing: Option<String>,
        /// Wall generator: classic offset loops or arachne leftover centerlines.
        #[arg(long)]
        wall_generator: Option<String>,
        /// First-layer inward offset in millimetres (`elefant_foot_compensation`).
        #[arg(long)]
        elephant_foot: Option<f64>,
        /// Outer contour XY size compensation, millimetres (`xy_contour_compensation`).
        #[arg(long)]
        xy_contour: Option<f64>,
        /// Hole XY size compensation, millimetres (`xy_hole_compensation`).
        #[arg(long)]
        xy_hole: Option<f64>,
        /// Top shell fill (`top_surface_pattern`).
        #[arg(long)]
        top_pattern: Option<String>,
        /// Bottom shell fill (`bottom_surface_pattern`).
        #[arg(long)]
        bottom_pattern: Option<String>,
        /// Only one wall on top surfaces (`top_one_wall_type`: off|all|topmost).
        #[arg(long)]
        one_wall_top: Option<String>,
        /// Fuzzy skin on walls (`fuzzy_skin`: none|external|all|allwalls).
        #[arg(long)]
        fuzzy_skin: Option<String>,
        /// Raft layers under the object (`raft_layers`). 0 disables.
        #[arg(long)]
        raft: Option<u32>,
        /// Bambu `precise_z_height`: retune the last five layers to the object top.
        #[arg(long)]
        precise_z: bool,
        /// Sequential by-object slicing (`print_sequence = "by object"`) with parallel Rayon workers.
        #[arg(long)]
        by_object: bool,
        /// Curvature/slope-driven variable adaptive layer height (`LayerHeightProfile`).
        #[arg(long)]
        adaptive_layer_height: bool,
        /// Adaptive layer height quality/speed tradeoff (`0.0` finest .. `1.0` fastest).
        #[arg(long, default_value_t = 0.5)]
        adaptive_quality: f64,
        /// Adaptive layer height Gaussian smoothing radius in mm.
        #[arg(long, default_value_t = 5.0)]
        adaptive_smooth: f64,
        /// Export a full Bambu-compatible `.gcode.3mf` archive (`slice_info.config` + MD5 + `project_settings.config`).
        #[arg(long)]
        export_gcode_3mf: Option<PathBuf>,
        /// Print `ProcessedToolpath` per-filament weight/length/cost, feature times, and H2C L/R nozzle stats.
        #[arg(long)]
        stats: bool,
        /// Force CPU triangle–plane intersection.
        #[arg(long, conflicts_with = "gpu")]
        cpu: bool,
        /// Require Vulkan compute; error if the adapter is missing.
        #[arg(long, conflicts_with = "cpu")]
        gpu: bool,
        /// Require a CUDA contour kernel (`--cuda`/`--cuda=simt` or `--cuda=tile`);
        /// error if it is unavailable. Needs a `--features cuda` build.
        #[arg(
            long,
            value_name = "KERNEL",
            num_args = 0..=1,
            require_equals = true,
            default_missing_value = "simt",
            value_parser = |s: &str| SliceRequest::parse_cuda(Some(s)),
            conflicts_with_all = ["cpu", "gpu"],
        )]
        cuda: Option<SliceRequest>,
        /// 1-based plate for multi-plate Bambu 3MF (default 1).
        #[arg(long, default_value_t = 1)]
        plate: u32,
    },
    /// Time 3MF open (read / inflate / parse / flatten). Skips if the file is missing.
    OpenTiming {
        /// Path to a 3MF (default: tests/belle/belle_zzz.3mf).
        input: Option<PathBuf>,
    },
    /// Option B slicer credentials (extract / import / status).
    Keys {
        #[command(subcommand)]
        command: KeysCommand,
    },
    /// Printer networking: discovery, telemetry, session, `:6000` files, camera, HMS, OTA, cloud APIs.
    Device {
        #[command(subcommand)]
        command: DeviceCommand,
    },
}

#[derive(Subcommand)]
enum KeysCommand {
    /// Scan a local stock plugin / known config dirs and write slicer_*.pem.
    Extract {
        /// Path to libbambu_networking.so / bambu_networking.dll.
        #[arg(long)]
        plugin: Option<PathBuf>,
        /// Destination directory (default: $XDG_CONFIG_HOME/elysian-studio).
        #[arg(long)]
        out: Option<PathBuf>,
        /// Skip sandboxed official Studio memory harvest if the on-disk scan misses.
        #[arg(long)]
        no_live: bool,
        /// Skip the isolated helper that lets the plugin self-decrypt (VMProtect).
        #[arg(long)]
        no_unpack: bool,
        /// Write the reconstructed in-memory plugin image (not committed; default scan-and-delete).
        #[arg(long)]
        dump_elf: Option<PathBuf>,
        /// Scan an existing helper dump instead of (or before) spawning VMProtect unpack.
        #[arg(long)]
        from_dump: Option<PathBuf>,
        /// Seconds to wait for seeded login, then again for interactive Studio login.
        #[arg(long, default_value_t = 90)]
        timeout: u64,
    },
    /// Show whether Option B PEMs and optional cloud token files are present.
    Status {
        #[arg(long)]
        dir: Option<PathBuf>,
    },
    /// Import LAN codes + user id from Studio, extract PEMs into the rewrite config dir.
    ImportStudio {
        /// Studio data dir (default: ~/.config/BambuStudio).
        #[arg(long)]
        studio: Option<PathBuf>,
        /// Rewrite config dir (default: $XDG_CONFIG_HOME/elysian-studio).
        #[arg(long)]
        out: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
enum FilesAction {
    /// Query `:6000` `REQUEST_MEDIA_ABILITY` (`emmc` / `udisk` / `sdcard`).
    Ability,
    /// List models or timelapses (`LIST_INFO`) across printer storages.
    List {
        /// File category: `model`, `timelapse`, `video`, or `all`.
        #[arg(long, alias = "type", default_value = "model")]
        kind: String,
        /// Storage target: `emmc`, `udisk`, `sdcard`, `internal`, or `all`.
        #[arg(long, default_value = "all")]
        storage: String,
    },
    /// Download a file (`FILE_DOWNLOAD`) from `:6000` (disk path or `mem:/26`).
    Download {
        /// Remote path or bare filename on the printer.
        remote: String,
        /// Local destination file path.
        #[arg(short, long)]
        output: PathBuf,
    },
    /// Delete one or more files (`FILE_DEL`) on `:6000`.
    Delete {
        /// Optional storage target (`emmc` / `udisk` / `sdcard`).
        #[arg(long, default_value = "")]
        storage: String,
        /// Delete by bare filename (`"delete": [...]`) instead of absolute `"paths"`.
        #[arg(long)]
        by_name: bool,
        /// One or more printer paths (or bare filenames with `--by-name`).
        #[arg(required = true)]
        paths: Vec<String>,
    },
    /// Download the in-memory Printer Preview bed JPEG (`mem:/26`).
    Preview {
        /// Destination JPEG path.
        #[arg(short, long, default_value = "bed_preview.jpg")]
        output: PathBuf,
    },
}

#[derive(Subcommand)]
#[allow(clippy::large_enum_variant)]
enum DeviceCommand {
    /// Listen for Bambu SSDP advertisements.
    Discover {
        #[arg(long, default_value_t = 3)]
        timeout: u64,
    },
    /// LAN MQTT `pushall` + `get_version` showing full H2C telemetry.
    Status {
        #[arg(long, default_value = "")]
        host: String,
        /// LAN access code (printer screen; auto-resolved from config dir if omitted).
        #[arg(long, default_value = "")]
        code: String,
        /// Serial / USN. Omit to auto-resolve or read the MQTT certificate CN.
        #[arg(long, default_value = "")]
        serial: String,
        /// Timeout in seconds waiting for telemetry.
        #[arg(long, default_value_t = 10)]
        timeout: u64,
    },
    /// Full H2C telemetry over LAN-priority MQTT with automatic cloud failback.
    H2c {
        #[arg(long, default_value = "")]
        host: String,
        #[arg(long, default_value = "")]
        code: String,
        #[arg(long, default_value = "")]
        serial: String,
        /// Force cloud MQTT only.
        #[arg(long, conflicts_with = "lan_only")]
        cloud: bool,
        /// Force LAN MQTT only (no cloud failback).
        #[arg(long, conflicts_with = "cloud")]
        lan_only: bool,
        /// Timeout in seconds waiting for telemetry.
        #[arg(long, default_value_t = 10)]
        timeout: u64,
    },
    /// Attach to persistent `MqttSession` (LAN-priority + cloud failback + `msg:1` diff merge).
    Session {
        #[arg(long, default_value = "")]
        host: String,
        #[arg(long, default_value = "")]
        code: String,
        #[arg(long, default_value = "")]
        serial: String,
        /// Disable cloud failback leg.
        #[arg(long, conflicts_with = "cloud_only")]
        lan_only: bool,
        /// Disable LAN leg.
        #[arg(long, conflicts_with = "lan_only")]
        cloud_only: bool,
        /// Stop after this many seconds.
        #[arg(long)]
        duration: Option<u64>,
        /// Stop after this many merged status updates.
        #[arg(long)]
        count: Option<usize>,
        /// Print full multi-line H2C telemetry block on every update.
        #[arg(long)]
        verbose: bool,
    },
    /// Drive `:6000` `BambuTunnelLocal` file browser & transfers (`ability`, `list`, `download`, `delete`, `preview`).
    Files {
        #[arg(long, default_value = "", global = true)]
        host: String,
        #[arg(long, default_value = "", global = true)]
        code: String,
        #[arg(long, default_value = "", global = true)]
        serial: String,
        #[command(subcommand)]
        action: FilesAction,
    },
    /// FTPS-upload a G-code file as `.gcode.3mf` and MQTT `project_file`.
    Send {
        file: PathBuf,
        #[arg(long, default_value = "")]
        host: String,
        #[arg(long, default_value = "")]
        code: String,
        #[arg(long, default_value = "")]
        serial: String,
        /// Remote basename (default: input stem).
        #[arg(long)]
        name: Option<String>,
        /// AMS tray mapping (comma-separated, 0-based). Printed and sent as `ams_mapping`.
        #[arg(long)]
        ams: Option<String>,
        /// HTTPS upload + cloud MQTT `project_file` (token in the config dir).
        #[arg(long)]
        cloud: bool,
        /// MQTT `project_file` `bed_leveling` (default false).
        #[arg(long)]
        bed_level: bool,
        /// MQTT `project_file` `flow_cali`.
        #[arg(long)]
        flow_cali: bool,
        /// MQTT `project_file` `vibration_cali`.
        #[arg(long)]
        vibration_cali: bool,
        /// MQTT `project_file` `layer_inspect`.
        #[arg(long)]
        layer_inspect: bool,
        /// MQTT `project_file` `timelapse`.
        #[arg(long)]
        timelapse: bool,
    },
    /// Start a print for a file already on printer storage (`file:///...`) with full `project_file` options.
    SdcardPrint {
        /// Remote path on printer storage (e.g. `/media/usb0/cache/model.gcode.3mf`).
        dst_file: String,
        #[arg(long, default_value = "")]
        host: String,
        #[arg(long, default_value = "")]
        code: String,
        #[arg(long, default_value = "")]
        serial: String,
        /// Subtask / project title.
        #[arg(long)]
        name: Option<String>,
        /// 1-based plate index (default 1).
        #[arg(long, default_value_t = 1)]
        plate: u32,
        /// Enable AMS (`use_ams`; auto-enabled when `--ams` or `--ams-mapping2` is given).
        #[arg(long)]
        use_ams: bool,
        /// Flat AMS mapping (`0,1,-1`).
        #[arg(long)]
        ams: Option<String>,
        /// Explicit `ams_mapping2` pairs (`<ams_id>:<slot_id>,...`, e.g. `0:0,255:0`).
        #[arg(long)]
        ams_mapping2: Option<String>,
        /// Multi-nozzle mapping (`0,1`).
        #[arg(long)]
        nozzle_mapping: Option<String>,
        /// Build plate type (`auto`, `textured_plate`, `cool_plate`, `eng_plate`, `hot_plate`).
        #[arg(long, default_value = "auto")]
        bed_type: String,
        #[arg(long)]
        bed_level: bool,
        #[arg(long, default_value_t = 0)]
        auto_bed_level: i32,
        #[arg(long)]
        flow_cali: bool,
        #[arg(long, default_value_t = 0)]
        auto_flow_cali: i32,
        #[arg(long)]
        vibration_cali: bool,
        #[arg(long)]
        layer_inspect: bool,
        #[arg(long)]
        timelapse: bool,
        #[arg(long)]
        timelapse_internal: bool,
        #[arg(long)]
        ext_change_assist: bool,
        #[arg(long, default_value_t = 0)]
        auto_offset_cali: i32,
        /// Validate and print the `project_file` JSON envelope without starting a print.
        #[arg(long)]
        dry_run: bool,
    },
    /// Dispatch a `.gcode` or `.gcode.3mf` print using transport policy (`try_lan_first|lan_only|cloud_only`) and full options.
    CloudPrint {
        /// Path to a `.gcode` or `.gcode.3mf` / `.3mf` file.
        file: PathBuf,
        #[arg(long, default_value = "")]
        host: String,
        #[arg(long, default_value = "")]
        code: String,
        #[arg(long, default_value = "")]
        serial: String,
        /// Project / task title (default: input stem).
        #[arg(long)]
        name: Option<String>,
        /// 1-based plate index (default 1).
        #[arg(long, default_value_t = 1)]
        plate: u32,
        /// Transport policy: `try_lan_first`, `lan_only`, or `cloud_only`.
        #[arg(long, default_value = "try_lan_first")]
        policy: String,
        /// Hybrid cloud record with LAN upload (`mode: "lan_file"`).
        #[arg(long)]
        use_lan_channel: bool,
        /// Skip uploading the full `.3mf` to S3 when `--use-lan-channel` is set.
        #[arg(long)]
        slim_cloud: bool,
        /// Force FTPS `:990` instead of `:6000` BRTC eMMC upload on LAN.
        #[arg(long)]
        force_ftps: bool,
        /// Enable AMS (`use_ams`; auto-enabled when `--ams` or `--ams-mapping2` is given).
        #[arg(long)]
        use_ams: bool,
        /// Flat AMS mapping (`0,1,-1`).
        #[arg(long)]
        ams: Option<String>,
        /// Explicit `ams_mapping2` pairs (`<ams_id>:<slot_id>,...`, e.g. `0:0,255:0`).
        #[arg(long)]
        ams_mapping2: Option<String>,
        /// Multi-nozzle mapping (`0,1`).
        #[arg(long)]
        nozzle_mapping: Option<String>,
        /// Build plate type (`auto`, `textured_plate`, `cool_plate`, `eng_plate`, `hot_plate`).
        #[arg(long, default_value = "auto")]
        bed_type: String,
        #[arg(long)]
        bed_level: bool,
        #[arg(long, default_value_t = 0)]
        auto_bed_level: i32,
        #[arg(long)]
        flow_cali: bool,
        #[arg(long, default_value_t = 0)]
        auto_flow_cali: i32,
        #[arg(long)]
        vibration_cali: bool,
        #[arg(long)]
        layer_inspect: bool,
        #[arg(long)]
        timelapse: bool,
        #[arg(long)]
        timelapse_internal: bool,
        #[arg(long)]
        ext_change_assist: bool,
        #[arg(long, default_value_t = 0)]
        auto_offset_cali: i32,
        /// Validate and print the cloud/LAN print envelopes without uploading or starting a print.
        #[arg(long)]
        dry_run: bool,
    },
    /// MQTT `print.command` pause.
    Pause {
        #[arg(long)]
        host: String,
        #[arg(long)]
        code: String,
        #[arg(long, default_value = "")]
        serial: String,
    },
    /// MQTT `print.command` resume.
    Resume {
        #[arg(long)]
        host: String,
        #[arg(long)]
        code: String,
        #[arg(long, default_value = "")]
        serial: String,
    },
    /// MQTT `print.command` stop.
    Stop {
        #[arg(long)]
        host: String,
        #[arg(long)]
        code: String,
        #[arg(long, default_value = "")]
        serial: String,
    },
    /// MQTT `print_speed` (1 silent … 4 ludicrous).
    Speed {
        #[arg(long)]
        host: String,
        #[arg(long)]
        code: String,
        #[arg(long, default_value = "")]
        serial: String,
        #[arg(long)]
        level: u8,
    },
    /// MQTT `set_bed_temp`.
    Bed {
        #[arg(long)]
        host: String,
        #[arg(long)]
        code: String,
        #[arg(long, default_value = "")]
        serial: String,
        #[arg(long)]
        temp: u16,
    },
    /// MQTT `set_nozzle_temp`.
    Nozzle {
        #[arg(long)]
        host: String,
        #[arg(long)]
        code: String,
        #[arg(long, default_value = "")]
        serial: String,
        #[arg(long)]
        temp: u16,
    },
    /// MQTT `set_fan` (`speed` 0–255; `index` 1 cooling / 2 aux / 3 chamber).
    Fan {
        #[arg(long)]
        host: String,
        #[arg(long)]
        code: String,
        #[arg(long, default_value = "")]
        serial: String,
        #[arg(long)]
        speed: u8,
        #[arg(long, default_value_t = 1)]
        index: u8,
    },
    /// MQTT `ams_change_filament` load.
    AmsLoad {
        #[arg(long)]
        host: String,
        #[arg(long)]
        code: String,
        #[arg(long, default_value = "")]
        serial: String,
        #[arg(long, default_value_t = 0)]
        ams: u8,
        #[arg(long, default_value_t = 0)]
        slot: u8,
        #[arg(long, default_value_t = 220)]
        old_temp: u16,
        #[arg(long, default_value_t = 220)]
        new_temp: u16,
    },
    /// MQTT `ams_change_filament` unload (`target`/`slot_id` 255).
    AmsUnload {
        #[arg(long)]
        host: String,
        #[arg(long)]
        code: String,
        #[arg(long, default_value = "")]
        serial: String,
        #[arg(long, default_value_t = 0)]
        ams: u8,
    },
    /// MQTT HMS `resume` with `err` + `job_id`.
    HmsResume {
        #[arg(long)]
        host: String,
        #[arg(long)]
        code: String,
        #[arg(long, default_value = "")]
        serial: String,
        #[arg(long)]
        err: String,
        #[arg(long)]
        job: String,
    },
    /// MQTT HMS `ignore` with `err` + `job_id`.
    HmsIgnore {
        #[arg(long)]
        host: String,
        #[arg(long)]
        code: String,
        #[arg(long, default_value = "")]
        serial: String,
        #[arg(long)]
        err: String,
        #[arg(long)]
        job: String,
    },
    /// MQTT HMS `stop` with `err` + `job_id`.
    HmsStop {
        #[arg(long)]
        host: String,
        #[arg(long)]
        code: String,
        #[arg(long, default_value = "")]
        serial: String,
        #[arg(long)]
        err: String,
        #[arg(long)]
        job: String,
    },
    /// MQTT `skip_objects` (`obj_list`).
    Skip {
        #[arg(long)]
        host: String,
        #[arg(long)]
        code: String,
        #[arg(long, default_value = "")]
        serial: String,
        /// Comma-separated object ids.
        #[arg(long)]
        objects: String,
    },
    /// Decode active HMS & `print_error` codes using per-model `hms_en_<prefix>.json` + `hms_action_<prefix>.json`.
    Hms {
        #[arg(long, default_value = "")]
        host: String,
        #[arg(long, default_value = "")]
        code: String,
        #[arg(long, default_value = "")]
        serial: String,
        /// Use cloud MQTT instead of LAN MQTT.
        #[arg(long)]
        cloud: bool,
        /// HMS catalog language (default: `en`).
        #[arg(long, default_value = "en")]
        lang: String,
        /// Fetch `e.bambulab.com/query.php` into the config dir cache.
        #[arg(long)]
        refresh: bool,
        /// Decode a 16-hex HMS code or 8-hex `print_error` offline without connecting.
        #[arg(long)]
        decode: Option<String>,
    },
    /// Query module firmware table (`info.get_version`) and cloud `/device/version` update check (read-only).
    Ota {
        #[arg(long, default_value = "")]
        host: String,
        #[arg(long, default_value = "")]
        code: String,
        #[arg(long, default_value = "")]
        serial: String,
        /// Prefer cloud MQTT over LAN for `info.get_version`.
        #[arg(long)]
        cloud: bool,
        /// Include beta firmware entries from cloud `/device/version`.
        #[arg(long)]
        include_beta: bool,
        /// Skip cloud `/device/version` HTTP check (query printer MQTT only).
        #[arg(long)]
        offline: bool,
        /// Timeout in seconds waiting for `info.get_version`.
        #[arg(long, default_value_t = 10)]
        timeout: u64,
    },
    /// List / inspect Filament Manager v2 spools (`/v1/design-user-service/my/filament/v2`) and `filament/config`.
    Filaments {
        /// Inspect a specific spool by id, filament_id, or RFID.
        #[arg(long)]
        id: Option<String>,
        /// Also fetch and print `/v1/design-user-service/filament/config`.
        #[arg(long)]
        config: bool,
        /// Read local `filament_inventory/spools.json` instead of cloud.
        #[arg(long)]
        local: bool,
    },
    /// List or fetch Cloud User Presets (`/v1/iot-service/api/slicer/setting`).
    Presets {
        /// Fetch full key/value settings for one `setting_id`.
        #[arg(long)]
        id: Option<String>,
        /// Studio bundle version filter (defaults to `02.08.02.61` when omitted).
        #[arg(long)]
        version: Option<String>,
    },
    /// List Cloud Print History (`/v1/user-service/my/tasks`).
    Tasks {
        /// Filter by printer serial (`deviceId`).
        #[arg(long)]
        serial: Option<String>,
        /// Filter by task status (`0` = all).
        #[arg(long, default_value_t = 0)]
        status: i32,
        /// Pagination offset.
        #[arg(long, default_value_t = 0)]
        offset: i32,
        /// Maximum number of tasks to return.
        #[arg(long, default_value_t = 20)]
        limit: i32,
        /// Fetch full detail for one task id (`/v1/user-service/my/task/<id>`).
        #[arg(long)]
        id: Option<String>,
    },
    /// Cloud MQTT `pushall` + `get_version` showing full H2C telemetry.
    CloudStatus {
        /// Override `cloud_serial` from the config dir.
        #[arg(long, default_value = "")]
        serial: String,
        /// Timeout in seconds waiting for telemetry.
        #[arg(long, default_value_t = 10)]
        timeout: u64,
    },
    /// `GET /v1/iot-service/api/user/bind` device list (Bearer in the config dir).
    Devices,
    /// Rename a cloud-bound printer (`PATCH /v1/iot-service/api/user/device/info`).
    Rename {
        /// Printer serial (defaults to `cloud_serial` in config dir).
        #[arg(long, default_value = "")]
        serial: String,
        /// New display name for the printer.
        #[arg(long)]
        name: String,
    },
    /// Probe a LAN printer on TCP `:3000` (`bind_detect`).
    BindDetect {
        /// Printer LAN IP (auto-resolved via SSDP if omitted).
        #[arg(long, default_value = "")]
        host: String,
        /// Timeout in seconds.
        #[arg(long, default_value_t = 5)]
        timeout: u64,
    },
    /// Log out of the cloud session (`POST /v1/user-service/my/logout`) and clear local token files.
    Logout {
        /// Skip remote cloud logout request and only clear local token files.
        #[arg(long)]
        local_only: bool,
    },
    /// Cloud login. Default is email/password; `--oauth` is Studio's browser ticket flow.
    Login {
        #[arg(long, required_unless_present_any = ["oauth", "ticket"])]
        account: Option<String>,
        #[arg(long, required_unless_present_any = ["oauth", "ticket"])]
        password: Option<String>,
        #[arg(long)]
        code: Option<String>,
        #[arg(long, default_value = "us")]
        region: String,
        /// Open bambulab.com sign-in and wait for `localhost:13618` ticket callback.
        #[arg(long)]
        oauth: bool,
        /// Exchange a ticket copied from the callback URL (skips the listener).
        #[arg(long)]
        ticket: Option<String>,
        /// Print the sign-in URL but do not launch a browser.
        #[arg(long)]
        no_open: bool,
    },
    /// MQTT `gcode_line` (Developer Mode or signed Option B).
    Gcode {
        #[arg(long)]
        host: String,
        #[arg(long)]
        code: String,
        #[arg(long, default_value = "")]
        serial: String,
        #[arg(long)]
        line: String,
    },
    /// MQTT `security.app_cert_install` (needs slicer_cert.pem + slicer_crl.pem).
    InstallCert {
        #[arg(long)]
        host: String,
        #[arg(long)]
        code: String,
        #[arg(long, default_value = "")]
        serial: String,
    },
    /// Capture decoded camera frame(s) (smart transport: native TUTK/Agora via `ttcode`, or LAN RTSPS `:322`).
    Camera {
        #[arg(long, default_value = "")]
        host: String,
        #[arg(long, default_value = "")]
        code: String,
        #[arg(long, default_value = "")]
        serial: String,
        /// Force cloud `POST .../ttcode` + native TUTK/Agora (LAN+Cloud race).
        #[arg(long, conflicts_with = "lan")]
        cloud: bool,
        /// Force pure Bambu Cloud TUTK (disables LAN `:32761` broadcast; traverses cloud master/rendezvous P2P or `:3478` relay).
        #[arg(long, conflicts_with = "lan")]
        pure_cloud: bool,
        /// Force Bambu Cloud TUTK Relay (`:3478` relay server only; disables LAN broadcast and direct P2P punches).
        #[arg(long, conflicts_with = "lan")]
        relay_only: bool,
        /// Force LAN transport (RTSPS `:322` with clean `TEARDOWN`, or A1/P1 `:6000` MJPEG).
        #[arg(long, conflicts_with_all = ["cloud", "pure_cloud", "relay_only"])]
        lan: bool,
        /// Number of continuous frames to decode before clean teardown (saves the final frame to `--output`).
        #[arg(long, default_value_t = 1)]
        frames: usize,
        /// Destination image path (`.png` writes decoded RGBA PNG; `.jpg` writes raw JPEG when available).
        #[arg(short, long, default_value = "camera_frame.png")]
        output: PathBuf,
    },
}

fn main() {
    tracing_subscriber::fmt()
        .with_env_filter({
            let filter = tracing_subscriber::EnvFilter::from_default_env()
                .add_directive("elysian_cli=info".parse().unwrap());
            #[cfg(debug_assertions)]
            let filter = filter.add_directive("elysian_protocol=debug".parse().unwrap());
            filter
        })
        .init();

    if let Err(err) = run() {
        eprintln!("error: {err}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), CliError> {
    let cli = Cli::parse();
    match cli.command {
        Commands::Slice {
            input,
            output,
            settings,
            bbl_0_20,
            layer_height,
            first_layer,
            infill,
            walls,
            infill_pattern,
            seam,
            skirt,
            skirt_distance,
            brim,
            support,
            support_type,
            support_angle,
            bottom,
            top,
            ironing,
            wall_generator,
            elephant_foot,
            xy_contour,
            xy_hole,
            top_pattern,
            bottom_pattern,
            one_wall_top,
            fuzzy_skin,
            raft,
            precise_z,
            by_object,
            adaptive_layer_height,
            adaptive_quality,
            adaptive_smooth,
            export_gcode_3mf,
            stats,
            cpu,
            gpu,
            cuda,
            plate,
        } => {
            let model = load_model(&input)?;
            let mut slice_settings = if let Some(path) = settings {
                load_bbl_process(path)?
            } else if bbl_0_20 {
                if let Some(paths) = bbl_oracle_paths() {
                    let mut s = load_bbl_process(&paths.process)?;
                    overlay_bbl_profile(&mut s, &paths.machine)?;
                    overlay_bbl_profile(&mut s, &paths.filament)?;
                    s
                } else {
                    SliceSettings::bbl_0_20()
                }
            } else {
                model.settings.clone().unwrap_or_default()
            };
            if let Some(h) = layer_height {
                slice_settings.layer_height_mm = h;
            }
            if let Some(h) = first_layer {
                slice_settings.first_layer_height_mm = h.max(1e-6);
            }
            if let Some(i) = infill {
                slice_settings.infill_density = i;
            }
            if let Some(w) = walls {
                slice_settings.wall_loops = w.max(1);
            }
            if let Some(name) = infill_pattern {
                slice_settings.infill_pattern =
                    InfillPattern::from_name(&name).ok_or(CliError::InfillPattern(name))?;
            }
            if let Some(name) = seam {
                slice_settings.seam = SeamPosition::from_name(&name).ok_or(CliError::Seam(name))?;
            }
            if let Some(s) = skirt {
                slice_settings.skirt_loops = s;
            }
            if let Some(d) = skirt_distance {
                slice_settings.skirt_distance_mm = d;
            }
            if let Some(b) = brim {
                slice_settings.brim_width_mm = b.max(0.0);
            }
            if support {
                slice_settings.enable_support = true;
            }
            if let Some(name) = support_type {
                slice_settings.support_type =
                    SupportType::from_name(&name).ok_or(CliError::SupportType(name))?;
            }
            if let Some(a) = support_angle {
                slice_settings.support_threshold_angle_deg = a.clamp(0.0, 89.0);
            }
            if let Some(n) = bottom {
                slice_settings.bottom_shell_layers = n;
            }
            if let Some(n) = top {
                slice_settings.top_shell_layers = n;
            }
            if let Some(name) = ironing {
                slice_settings.ironing_type =
                    IroningType::from_name(&name).ok_or(CliError::Ironing(name))?;
            }
            if let Some(name) = wall_generator {
                slice_settings.wall_generator =
                    WallGenerator::from_name(&name).ok_or(CliError::WallGenerator(name))?;
            }
            if let Some(mm) = elephant_foot {
                slice_settings.elephant_foot_mm = mm.max(0.0);
            }
            if let Some(mm) = xy_contour {
                slice_settings.xy_contour_compensation_mm = mm;
            }
            if let Some(mm) = xy_hole {
                slice_settings.xy_hole_compensation_mm = mm;
            }
            if let Some(name) = top_pattern {
                slice_settings.top_surface_pattern =
                    SurfacePattern::from_name(&name).ok_or(CliError::SurfacePattern(name))?;
            }
            if let Some(name) = bottom_pattern {
                slice_settings.bottom_surface_pattern =
                    SurfacePattern::from_name(&name).ok_or(CliError::SurfacePattern(name))?;
            }
            if let Some(name) = one_wall_top {
                slice_settings.top_one_wall =
                    TopOneWallType::from_name(&name).ok_or(CliError::TopOneWall(name))?;
            }
            if let Some(name) = fuzzy_skin {
                slice_settings.fuzzy_skin =
                    FuzzySkinType::from_name(&name).ok_or(CliError::FuzzySkin(name))?;
            }
            if let Some(n) = raft {
                slice_settings.raft_layers = n;
            }
            if precise_z {
                slice_settings.precise_z_height = true;
            }
            if by_object {
                slice_settings.print_sequence = "by object".into();
            }

            let opts = SliceCliOpts {
                request: cuda.unwrap_or(cpu_gpu_request(cpu, gpu)),
                plate,
                by_object: by_object || slice_settings.print_sequence_by_object(),
                adaptive_layer_height,
                adaptive_quality,
                adaptive_smooth,
                want_stats: stats || export_gcode_3mf.is_some(),
            };
            let (gcode, toolpath) = slice_file_with_options(&model, &slice_settings, opts)?;

            if let Some(out_path) = output {
                std::fs::write(&out_path, &gcode)?;
                tracing::info!("wrote {}", out_path.display());
            }
            if let Some(pkg_path) = export_gcode_3mf {
                let tp = toolpath
                    .as_ref()
                    .cloned()
                    .unwrap_or_else(|| process_gcode_moves(&gcode, &slice_settings));
                let sliced_input =
                    build_cli_sliced_3mf_input(&input, &model, &slice_settings, plate, &gcode, &tp);
                let archive = pack_sliced_3mf(&sliced_input)
                    .map_err(|err| CliError::Message(err.to_string()))?;
                std::fs::write(&pkg_path, &archive)?;
                println!(
                    "exported {} ({} bytes; plate_{plate} slice_info.config + plate_{plate}.gcode.md5 + plate_{plate}.png + project_settings.config)",
                    pkg_path.display(),
                    archive.len()
                );
            }
            if stats {
                let tp = toolpath.unwrap_or_else(|| process_gcode_moves(&gcode, &slice_settings));
                print_toolpath_stats(&tp);
            }
        }
        Commands::OpenTiming { input } => {
            let path = input.unwrap_or_else(default_open_timing_path);
            if !path.is_file() {
                println!("skip: {} is missing (CI-safe)", path.display());
                return Ok(());
            }
            let (model, t) = load_3mf_timed(&path)?;
            let t_mesh = Instant::now();
            let mut meshlets = 0usize;
            for obj in &model.objects {
                for vol in &obj.volumes {
                    meshlets += clusterize(&vol.mesh).len();
                }
            }
            let meshlet_ms = t_mesh.elapsed().as_millis();
            println!("file          {}", path.display());
            println!("open          {} ms", t.open_ms);
            println!(
                "inflate       {} ms ({} extra .model)",
                t.inflate_ms, t.extra_models
            );
            println!("parse         {} ms", t.parse_ms);
            println!("flatten       {} ms", t.flatten_ms);
            println!("settings      {} ms", t.settings_ms);
            println!("meshlets      {meshlet_ms} ms ({meshlets} clusters)");
            println!("triangles     {}", t.triangles);
            println!("total load    {} ms", t.total_ms());
        }
        Commands::Keys { command } => match command {
            KeysCommand::Extract {
                plugin,
                out,
                no_live,
                no_unpack,
                dump_elf,
                from_dump,
                timeout,
            } => {
                let report = elysian_protocol::extract_keys(elysian_protocol::ExtractKeysOpts {
                    plugin,
                    out_dir: out,
                    live: !no_live,
                    unpack: !no_unpack,
                    dump_elf,
                    from_dump,
                    timeout: Duration::from_secs(timeout.max(1)),
                })
                .map_err(|err| CliError::Message(err.to_string()))?;
                for note in &report.notes {
                    println!("{note}");
                }
                for line in report.credentials.status_lines() {
                    println!("{line}");
                }
            }
            KeysCommand::Status { dir } => {
                let dir = dir.unwrap_or_else(default_config_dir);
                let creds =
                    load_from_dir(&dir).map_err(|err| CliError::Message(err.to_string()))?;
                println!("config dir: {}", dir.display());
                for line in creds.status_lines() {
                    println!("{line}");
                }
                let cloud = load_cloud_session(&dir).unwrap_or_default();
                for line in cloud.status_lines() {
                    println!("{line}");
                }
            }
            KeysCommand::ImportStudio { studio, out } => {
                let imported = import_studio(studio.as_deref(), out.as_deref())
                    .map_err(|err| CliError::Message(err.to_string()))?;
                for line in imported.status_lines() {
                    println!("{line}");
                }
            }
        },
        Commands::Device { command } => run_device_command(command)?,
    }
    Ok(())
}

fn run_device_command(command: DeviceCommand) -> Result<(), CliError> {
    match command {
        DeviceCommand::Discover { timeout } => {
            let printers = elysian_protocol::discover(Duration::from_secs(timeout))
                .map_err(|err| CliError::Message(err.to_string()))?;
            if printers.is_empty() {
                println!("no printers advertised on UDP 2021 ({timeout}s)");
            } else {
                for p in printers {
                    println!(
                        "{}  {}  {}  ({})",
                        p.dev_id, p.dev_ip, p.dev_name, p.dev_type
                    );
                }
            }
        }
        DeviceCommand::Status {
            host,
            code,
            serial,
            timeout,
        } => {
            let target = resolve_target(&host, &code, &serial, true, false)?;
            if target.host.is_empty() || target.code.is_empty() {
                return Err(CliError::Message(
                    "device status needs LAN host & access code (pass --host/--code or configure config dir; or use `device h2c` / `device cloud-status`)".into(),
                ));
            }
            let (snap, transport) = fetch_session_telemetry(
                &target,
                SessionLegMode::LanOnly,
                Duration::from_secs(timeout.max(2)),
            )?;
            print_full_telemetry(&snap.machine, &snap.ams, &transport);
        }
        DeviceCommand::H2c {
            host,
            code,
            serial,
            cloud,
            lan_only,
            timeout,
        } => {
            let mode = if cloud {
                SessionLegMode::CloudOnly
            } else if lan_only {
                SessionLegMode::LanOnly
            } else {
                SessionLegMode::LanPriority
            };
            let target = resolve_target(&host, &code, &serial, !cloud, false)?;
            let (snap, transport) =
                fetch_session_telemetry(&target, mode, Duration::from_secs(timeout.max(2)))?;
            print_full_telemetry(&snap.machine, &snap.ams, &transport);
        }
        DeviceCommand::Session {
            host,
            code,
            serial,
            lan_only,
            cloud_only,
            duration,
            count,
            verbose,
        } => {
            let mode = if cloud_only {
                SessionLegMode::CloudOnly
            } else if lan_only {
                SessionLegMode::LanOnly
            } else {
                SessionLegMode::LanPriority
            };
            let target = resolve_target(&host, &code, &serial, !cloud_only, false)?;
            run_live_session(&target, mode, duration, count, verbose)?;
        }
        DeviceCommand::Files {
            host,
            code,
            serial,
            action,
        } => {
            let target = resolve_target(&host, &code, &serial, true, true)?;
            if target.host.is_empty() || target.code.is_empty() {
                return Err(CliError::Message(
                    "device files needs printer LAN IP and access code (pass --host/--code or ensure printer is reachable on LAN)".into(),
                ));
            }
            let serial_opt = (!target.serial.is_empty()).then_some(target.serial.as_str());
            let mut client =
                tunnel6000::TlsTunnel6000Client::connect(&target.host, &target.code, serial_opt)
                    .map_err(|err| CliError::Message(err.to_string()))?;
            match action {
                FilesAction::Ability => {
                    let ab = client
                        .media_ability()
                        .map_err(|err| CliError::Message(err.to_string()))?;
                    println!(
                        "api_version={}  storage={:?}  upload_storage={:?}  allow_internal_model_download={:?}",
                        ab.api_version,
                        ab.storage,
                        ab.upload_storage,
                        ab.allow_internal_model_download
                    );
                }
                FilesAction::List { kind, storage } => {
                    let kinds: Vec<&str> = if kind.eq_ignore_ascii_case("all") {
                        vec!["model", "timelapse"]
                    } else {
                        vec![kind.as_str()]
                    };
                    let iter_all_storage = storage.eq_ignore_ascii_case("all");
                    let storages: Vec<String> = if iter_all_storage {
                        match client.media_ability() {
                            Ok(ab) if !ab.storage.is_empty() => ab.storage,
                            _ => vec!["emmc".into(), "udisk".into(), "sdcard".into()],
                        }
                    } else {
                        vec![storage]
                    };
                    let mut total = 0usize;
                    for st_name in &storages {
                        for ft in &kinds {
                            match client.list_info(ft, st_name) {
                                Ok(entries) => {
                                    println!(
                                        "storage={}  type={}  count={}",
                                        st_name,
                                        ft,
                                        entries.len()
                                    );
                                    for e in &entries {
                                        println!(
                                            "  {}  {} B  {}  {}",
                                            e.name, e.size, e.date, e.path
                                        );
                                    }
                                    total += entries.len();
                                }
                                Err(tunnel6000::Tunnel6000Error::WireError {
                                    result: tunnel6000::RESULT_STORAGE_UNAVAILABLE,
                                    ..
                                }) if iter_all_storage => {
                                    println!("storage={st_name}  type={ft}  unavailable");
                                }
                                Err(err) => {
                                    if iter_all_storage {
                                        eprintln!("warn: list {st_name}/{ft}: {err}");
                                    } else {
                                        return Err(CliError::Message(err.to_string()));
                                    }
                                }
                            }
                        }
                    }
                    println!("total={total}");
                }
                FilesAction::Download { remote, output } => {
                    let _ = client.set_timeout(Duration::from_secs(120));
                    let outcome = client
                        .file_download(&remote, None, None)
                        .map_err(|err| CliError::Message(err.to_string()))?;
                    std::fs::write(&output, &outcome.data)?;
                    println!(
                        "downloaded {} -> {} ({} bytes, md5={})",
                        remote,
                        output.display(),
                        outcome.data.len(),
                        outcome.md5_lower
                    );
                }
                FilesAction::Delete {
                    storage,
                    by_name,
                    paths,
                } => {
                    let refs: Vec<&str> = paths.iter().map(String::as_str).collect();
                    if by_name || refs.iter().all(|p| !p.starts_with('/')) {
                        client
                            .file_delete_by_name(&refs, &storage)
                            .map_err(|err| CliError::Message(err.to_string()))?;
                    } else {
                        client
                            .file_delete(&refs, &storage)
                            .map_err(|err| CliError::Message(err.to_string()))?;
                    }
                    println!("deleted {} item(s)", paths.len());
                }
                FilesAction::Preview { output } => {
                    let _ = client.set_timeout(Duration::from_secs(30));
                    let jpeg = client
                        .download_printer_preview()
                        .map_err(|err| CliError::Message(err.to_string()))?;
                    std::fs::write(&output, &jpeg)?;
                    println!(
                        "wrote {} ({} bytes, source={})",
                        output.display(),
                        jpeg.len(),
                        tunnel6000::PRINTER_PREVIEW_MEM_PATH
                    );
                }
            }
        }
        DeviceCommand::Send {
            file,
            host,
            code,
            serial,
            name,
            ams,
            cloud,
            bed_level,
            flow_cali,
            vibration_cali,
            layer_inspect,
            timelapse,
        } => {
            let gcode = std::fs::read_to_string(&file)?;
            let filename = name.unwrap_or_else(|| {
                file.file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("job.gcode")
                    .to_string()
            });
            let mapping = parse_ams_mapping(ams.as_deref())?;
            let opts = ProjectFileOpts {
                bed_leveling: bed_level,
                flow_cali,
                vibration_cali,
                layer_inspect,
                timelapse,
            };
            println!("ams_mapping={mapping:?} project_opts={opts:?}");
            if cloud {
                let backend = CloudBackend::from_config_dir(default_config_dir())
                    .map_err(|err| CliError::Message(err.to_string()))?
                    .with_ams_mapping(mapping)
                    .with_project_opts(opts);
                block_on(backend.start_print(PrintJob { filename, gcode }))?;
            } else {
                if host.is_empty() || code.is_empty() {
                    return Err(CliError::Message(
                        "device send needs --host and --code (or pass --cloud)".into(),
                    ));
                }
                let backend = lan_backend(host, code, serial)?
                    .with_ams_mapping(mapping)
                    .with_project_opts(opts);
                block_on(backend.start_print(PrintJob { filename, gcode }))?;
            }
            println!("print command sent");
        }
        DeviceCommand::SdcardPrint {
            dst_file,
            host,
            code,
            serial,
            name,
            plate,
            use_ams,
            ams,
            ams_mapping2,
            nozzle_mapping,
            bed_type,
            bed_level,
            auto_bed_level,
            flow_cali,
            auto_flow_cali,
            vibration_cali,
            layer_inspect,
            timelapse,
            timelapse_internal,
            ext_change_assist,
            auto_offset_cali,
            dry_run,
        } => {
            let ams_flat = parse_ams_mapping(ams.as_deref())?;
            let ams_pairs = parse_ams_mapping2(ams_mapping2.as_deref())?;
            let nozzle_map = parse_nozzle_mapping(nozzle_mapping.as_deref())?;
            let title = name.unwrap_or_else(|| {
                dst_file
                    .rsplit('/')
                    .next()
                    .unwrap_or("sdcard_job")
                    .to_string()
            });
            let mut params = cloud_print::CloudPrintParams {
                dev_id: serial.clone(),
                dev_ip: host.clone(),
                access_code: code.clone(),
                project_name: title.clone(),
                task_name: title,
                remote_filename: dst_file.clone(),
                plate_index: plate.max(1),
                use_ams: use_ams || !ams_flat.is_empty() || !ams_pairs.is_empty(),
                ams_mapping: ams_flat,
                ams_mapping2: ams_pairs,
                nozzle_mapping: nozzle_map,
                bed_type,
                bed_leveling: bed_level,
                auto_bed_leveling: auto_bed_level,
                flow_cali,
                auto_flow_cali,
                vibration_cali,
                layer_inspect,
                timelapse,
                timelapse_use_internal: timelapse_internal,
                ext_change_assist,
                auto_offset_cali,
                ..Default::default()
            };
            if dry_run {
                let payload = cloud_print::build_sdcard_print_payload(
                    mqtt::next_sequence_id(),
                    &params,
                    &dst_file,
                );
                println!("dry-run: sdcard-print (no command sent)");
                println!("{payload}");
                return Ok(());
            }
            let target = resolve_target(&host, &code, &serial, true, true)?;
            if target.host.is_empty() || target.code.is_empty() {
                return Err(CliError::Message(
                    "device sdcard-print needs LAN --host and --code (or reachable LAN printer)"
                        .into(),
                ));
            }
            params.dev_id = target.serial.clone();
            params.dev_ip = target.host.clone();
            params.access_code = target.code.clone();
            let backend = lan_backend(target.host, target.code, target.serial)?;
            let report = tokio::runtime::Runtime::new()?
                .block_on(cloud_print::start_sdcard_print(
                    &backend, &params, &dst_file,
                ))
                .map_err(|err| CliError::Message(err.to_string()))?;
            match report {
                Some(body) => println!("sdcard-print reply: {body}"),
                None => println!("sdcard-print published (no reply within 8s)"),
            }
        }
        DeviceCommand::CloudPrint {
            file,
            host,
            code,
            serial,
            name,
            plate,
            policy,
            use_lan_channel,
            slim_cloud,
            force_ftps,
            use_ams,
            ams,
            ams_mapping2,
            nozzle_mapping,
            bed_type,
            bed_level,
            auto_bed_level,
            flow_cali,
            auto_flow_cali,
            vibration_cali,
            layer_inspect,
            timelapse,
            timelapse_internal,
            ext_change_assist,
            auto_offset_cali,
            dry_run,
        } => {
            let transport_policy = parse_transport_policy(&policy)?;
            let ams_flat = parse_ams_mapping(ams.as_deref())?;
            let ams_pairs = parse_ams_mapping2(ams_mapping2.as_deref())?;
            let nozzle_map = parse_nozzle_mapping(nozzle_mapping.as_deref())?;
            let title = name.unwrap_or_else(|| {
                file.file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("job")
                    .to_string()
            });
            let dir = default_config_dir();
            let cloud_session = load_cloud_session(&dir).unwrap_or_default();
            let effective_serial = if !serial.is_empty() {
                serial.clone()
            } else {
                cloud_session.serial.clone()
            };
            let mut params = cloud_print::CloudPrintParams {
                dev_id: effective_serial.clone(),
                dev_ip: host.clone(),
                access_code: code.clone(),
                project_name: title.clone(),
                task_name: title,
                remote_filename: file
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("job.gcode.3mf")
                    .to_string(),
                plate_index: plate.max(1),
                use_ams: use_ams || !ams_flat.is_empty() || !ams_pairs.is_empty(),
                ams_mapping: ams_flat,
                ams_mapping2: ams_pairs,
                nozzle_mapping: nozzle_map,
                bed_type,
                bed_leveling: bed_level,
                auto_bed_leveling: auto_bed_level,
                flow_cali,
                auto_flow_cali,
                vibration_cali,
                layer_inspect,
                timelapse,
                timelapse_use_internal: timelapse_internal,
                ext_change_assist,
                auto_offset_cali,
                use_lan_channel,
                slim_cloud,
                try_emmc_print: !force_ftps,
                force_ftps,
                ..Default::default()
            };

            if dry_run {
                let remote_name = params.effective_remote_name();
                let lan_xfer = cloud_print::choose_lan_upload_transport(
                    params.try_emmc_print,
                    params.force_ftps,
                    params.fun_hex.as_deref(),
                );
                let lan_url = match lan_xfer {
                    cloud_print::LanUploadTransport::Brtc6000 => {
                        tunnel6000::brtc_emmc_url(&remote_name)
                    }
                    cloud_print::LanUploadTransport::Ftps990 => {
                        cloud_print::build_ftp_url(&remote_name)
                    }
                };
                let mqtt_env = cloud_print::build_project_file_payload(
                    mqtt::next_sequence_id(),
                    &params,
                    &remote_name,
                    &lan_url,
                    "dry_run",
                );
                let dummy_info = cloud_print::ProjectInfo {
                    project_id: "0".into(),
                    model_id: "DRY_RUN_MODEL".into(),
                    profile_id: "0".into(),
                    upload_url: String::new(),
                    upload_ticket: String::new(),
                };
                let task_env = cloud_print::build_create_task_body(&params, &dummy_info);
                println!(
                    "dry-run: cloud-print policy={} lan_upload={:?} file={} remote={}",
                    transport_policy.as_str(),
                    lan_xfer,
                    file.display(),
                    remote_name
                );
                println!("cloud /v1/user-service/my/task envelope:\n{task_env:#}");
                println!("lan MQTT project_file envelope:\n{mqtt_env}");
                return Ok(());
            }

            let main_3mf = load_or_pack_print_3mf(&file)?;
            let need_lan =
                transport_policy != cloud_print::PrintTransportPolicy::CloudOnly || use_lan_channel;
            let target = if need_lan {
                resolve_target(&host, &code, &effective_serial, true, false)?
            } else {
                ResolvedTarget {
                    host: String::new(),
                    code: String::new(),
                    serial: effective_serial,
                    cloud: cloud_session.clone(),
                }
            };
            params.dev_id = target.serial.clone();
            params.dev_ip = target.host.clone();
            params.access_code = target.code.clone();

            let lan = if !target.host.is_empty() && !target.code.is_empty() {
                Some(lan_backend(
                    target.host.clone(),
                    target.code.clone(),
                    target.serial.clone(),
                )?)
            } else {
                None
            };
            let api = if target.cloud.has_bearer() {
                Some(
                    CloudApi::new(
                        &target.cloud.region,
                        &target.cloud.access_token,
                        &target.cloud.refresh_token,
                    )
                    .with_user_id(&target.cloud.user_id),
                )
            } else {
                None
            };

            if use_lan_channel {
                let cloud_api = api.as_ref().ok_or_else(|| {
                    CliError::Message("cloud-print --use-lan-channel requires cloud login".into())
                })?;
                let outcome = cloud_print::execute_cloud_print(
                    cloud_api, &params, &main_3mf, None, None, None,
                )
                .map_err(|err| CliError::Message(err.to_string()))?;
                println!(
                    "cloud-print queued mode={} task_id={} project_id={} md5={}",
                    outcome.mode, outcome.task_id, outcome.project_id, outcome.md5_upper
                );
            } else {
                let outcome = tokio::runtime::Runtime::new()?
                    .block_on(cloud_print::start_print_with_policy(
                        transport_policy,
                        lan.as_ref(),
                        api.as_ref(),
                        &params,
                        &main_3mf,
                        None,
                    ))
                    .map_err(|err| CliError::Message(err.to_string()))?;
                match outcome {
                    cloud_print::PrintDispatchOutcome::Lan {
                        transport,
                        remote_name,
                        url,
                    } => {
                        println!(
                            "print dispatched via LAN ({transport:?}): file={remote_name} url={url}"
                        );
                    }
                    cloud_print::PrintDispatchOutcome::Cloud(out) => {
                        println!(
                            "print dispatched via Cloud (mode={}): task_id={} project_id={} md5={}",
                            out.mode, out.task_id, out.project_id, out.md5_upper
                        );
                    }
                }
            }
        }
        DeviceCommand::Pause { host, code, serial } => {
            let backend = lan_backend(host, code, serial)?;
            block_on(backend.pause())?;
            println!("pause sent");
        }
        DeviceCommand::Resume { host, code, serial } => {
            let backend = lan_backend(host, code, serial)?;
            block_on(backend.resume())?;
            println!("resume sent");
        }
        DeviceCommand::Stop { host, code, serial } => {
            let backend = lan_backend(host, code, serial)?;
            block_on(backend.stop())?;
            println!("stop sent");
        }
        DeviceCommand::Speed {
            host,
            code,
            serial,
            level,
        } => {
            let backend = lan_backend(host, code, serial)?;
            block_on(backend.set_print_speed(level))?;
            println!("print_speed {level} sent");
        }
        DeviceCommand::Bed {
            host,
            code,
            serial,
            temp,
        } => {
            let backend = lan_backend(host, code, serial)?;
            block_on(backend.set_bed_temp(temp))?;
            println!("set_bed_temp {temp} sent");
        }
        DeviceCommand::Nozzle {
            host,
            code,
            serial,
            temp,
        } => {
            let backend = lan_backend(host, code, serial)?;
            block_on(backend.set_nozzle_temp(temp))?;
            println!("set_nozzle_temp {temp} sent");
        }
        DeviceCommand::Fan {
            host,
            code,
            serial,
            speed,
            index,
        } => {
            let backend = lan_backend(host, code, serial)?;
            block_on(backend.set_fan(index, speed))?;
            println!("set_fan index={index} speed={speed} sent");
        }
        DeviceCommand::AmsLoad {
            host,
            code,
            serial,
            ams,
            slot,
            old_temp,
            new_temp,
        } => {
            let backend = lan_backend(host, code, serial)?;
            block_on(backend.ams_load(ams, slot, old_temp, new_temp))?;
            println!("ams_change_filament load ams={ams} slot={slot} sent");
        }
        DeviceCommand::AmsUnload {
            host,
            code,
            serial,
            ams,
        } => {
            let backend = lan_backend(host, code, serial)?;
            block_on(backend.ams_unload(ams))?;
            println!("ams_change_filament unload ams={ams} sent");
        }
        DeviceCommand::HmsResume {
            host,
            code,
            serial,
            err,
            job,
        } => {
            let backend = lan_backend(host, code, serial)?;
            block_on(backend.hms_resume(&err, &job))?;
            println!("hms resume sent");
        }
        DeviceCommand::HmsIgnore {
            host,
            code,
            serial,
            err,
            job,
        } => {
            let backend = lan_backend(host, code, serial)?;
            block_on(backend.hms_ignore(&err, &job))?;
            println!("hms ignore sent");
        }
        DeviceCommand::HmsStop {
            host,
            code,
            serial,
            err,
            job,
        } => {
            let backend = lan_backend(host, code, serial)?;
            block_on(backend.hms_stop(&err, &job))?;
            println!("hms stop sent");
        }
        DeviceCommand::Skip {
            host,
            code,
            serial,
            objects,
        } => {
            let ids = parse_object_ids(&objects)?;
            let backend = lan_backend(host, code, serial)?;
            block_on(backend.skip_objects(&ids))?;
            println!("skip_objects {ids:?} sent");
        }
        DeviceCommand::Hms {
            host,
            code,
            serial,
            cloud,
            lang,
            refresh,
            decode,
        } => {
            let dir = default_config_dir();
            if refresh {
                refresh_catalog(&dir, &lang).map_err(|err| CliError::Message(err.to_string()))?;
                println!("HMS catalog cached under {}/hms/", dir.display());
            }
            if let Some(raw_code) = decode {
                let prefix_src = if !serial.is_empty() {
                    serial
                } else {
                    load_cloud_session(&dir)
                        .map(|s| s.serial)
                        .unwrap_or_default()
                };
                let cat = hms::HmsCatalog::load_for_device(&dir, &prefix_src, &lang);
                print_hms_catalog_header(&cat);
                decode_offline_hms_code(&cat, &raw_code, &prefix_src)?;
                return Ok(());
            }

            let mode = if cloud {
                SessionLegMode::CloudOnly
            } else {
                SessionLegMode::LanPriority
            };
            let target = resolve_target(&host, &code, &serial, !cloud, false)?;
            let (snap, transport) =
                fetch_session_telemetry(&target, mode, Duration::from_secs(10))?;
            let st = &snap.machine;
            let cat = hms::HmsCatalog::load_for_device(&dir, &st.serial, &lang);
            println!("device={}  transport={transport}", st.serial);
            print_hms_catalog_header(&cat);
            if st.print_error != 0 {
                let pe = cat.resolve_print_error(st.print_error, &st.serial);
                println!(
                    "[{}] print_error {}: {}",
                    pe.severity.label(),
                    pe.error_code,
                    pe.message
                );
                if !pe.actions.is_empty() {
                    let labels: Vec<String> = pe
                        .actions
                        .iter()
                        .map(|a| format!("{} (code={})", a.label, a.code))
                        .collect();
                    println!("  actions: {}", labels.join(", "));
                }
                println!("  wiki: {}", pe.wiki_url);
            }
            if st.hms.is_empty() {
                println!("no active HMS items");
            } else {
                for code in &st.hms {
                    let entry = cat.resolve_hms(*code, &st.serial);
                    println!(
                        "[{}] {} ({}): {}",
                        entry.severity.label(),
                        entry.dashed_code,
                        entry.long_error_code,
                        entry.message
                    );
                    if !entry.actions.is_empty() {
                        let labels: Vec<String> = entry
                            .actions
                            .iter()
                            .map(|a| format!("{} (code={})", a.label, a.code))
                            .collect();
                        println!("  actions: {}", labels.join(", "));
                    }
                    println!("  wiki: {}", entry.wiki_url);
                }
            }
        }
        DeviceCommand::Ota {
            host,
            code,
            serial,
            cloud,
            include_beta,
            offline,
            timeout,
        } => {
            let mode = if cloud {
                SessionLegMode::CloudOnly
            } else {
                SessionLegMode::LanPriority
            };
            let target = resolve_target(&host, &code, &serial, !cloud, false)?;
            let (modules, ota_ver, transport) =
                fetch_module_versions(&target, mode, Duration::from_secs(timeout.max(2)))?;
            println!(
                "device={}  transport={transport}  ota_version={}",
                target.serial,
                if ota_ver.is_empty() {
                    "unknown"
                } else {
                    &ota_ver
                }
            );
            if modules.is_empty() {
                println!("no module versions returned by info.get_version");
            } else {
                println!("modules ({}):", modules.len());
                for m in &modules {
                    println!(
                        "  {:<16}  sw={:<14}  hw={:<10}  product={}",
                        m.name,
                        if m.sw_ver.is_empty() { "-" } else { &m.sw_ver },
                        if m.hw_ver.is_empty() { "-" } else { &m.hw_ver },
                        if m.product_name.is_empty() {
                            "-"
                        } else {
                            &m.product_name
                        }
                    );
                }
            }
            if !offline && target.cloud.has_bearer() && !target.serial.is_empty() {
                let dir = default_config_dir();
                let mut api = CloudApi::new(
                    &target.cloud.region,
                    &target.cloud.access_token,
                    &target.cloud.refresh_token,
                )
                .with_user_id(&target.cloud.user_id);
                let v = api
                    .with_retry(|api| api.get_device_version(&target.serial, include_beta))
                    .map_err(|err| CliError::Message(err.to_string()))?;
                persist_api_tokens(&dir, &target.cloud, &api)?;
                println!("cloud /device/version (include_beta={include_beta}):\n{v:#}");
            }
        }
        DeviceCommand::Filaments { id, config, local } => {
            let dir = default_config_dir();
            if local {
                let spools = load_spools(&dir).map_err(|err| CliError::Message(err.to_string()))?;
                print_filament_spools(&spools, id.as_deref());
                return Ok(());
            }
            let (session, mut api) = load_cloud_api(&dir)?;
            let spools = api
                .with_retry(|api| api.list_filaments())
                .map_err(|err| CliError::Message(err.to_string()))?;
            persist_api_tokens(&dir, &session, &api)?;
            print_filament_spools(&spools, id.as_deref());
            if config {
                let cfg = api
                    .with_retry(|api| api.get_filament_config())
                    .map_err(|err| CliError::Message(err.to_string()))?;
                persist_api_tokens(&dir, &session, &api)?;
                println!("filament/config:\n{cfg:#}");
            }
        }
        DeviceCommand::Presets { id, version } => {
            let dir = default_config_dir();
            let (session, mut api) = load_cloud_api(&dir)?;
            if let Some(setting_id) = id {
                let map = api
                    .with_retry(|api| presets_sync::get_user_preset(api, &setting_id))
                    .map_err(|err| CliError::Message(err.to_string()))?;
                persist_api_tokens(&dir, &session, &api)?;
                println!("preset {setting_id} ({} keys):", map.len());
                for (k, v) in map {
                    println!("  {k} = {v}");
                }
            } else {
                let effective_ver = effective_presets_version(version.as_deref());
                let list = api
                    .with_retry(|api| presets_sync::list_user_presets(api, Some(effective_ver)))
                    .map_err(|err| CliError::Message(err.to_string()))?;
                persist_api_tokens(&dir, &session, &api)?;
                println!("cloud presets ({}):", list.len());
                for p in list {
                    println!(
                        "  {:<8}  {:<14}  {}  ver={}  base={}  fil={}  updated={}",
                        p.preset_type,
                        p.setting_id,
                        p.name,
                        p.version,
                        if p.base_id.is_empty() {
                            "-"
                        } else {
                            &p.base_id
                        },
                        if p.filament_id.is_empty() {
                            "-"
                        } else {
                            &p.filament_id
                        },
                        p.update_time
                    );
                }
            }
        }
        DeviceCommand::Tasks {
            serial,
            status,
            offset,
            limit,
            id,
        } => {
            let dir = default_config_dir();
            let (session, mut api) = load_cloud_api(&dir)?;
            if let Some(task_id) = id {
                let detail = api
                    .with_retry(|api| api.get_user_task_detail(&task_id))
                    .map_err(|err| CliError::Message(err.to_string()))?;
                persist_api_tokens(&dir, &session, &api)?;
                println!("{detail:#}");
            } else {
                let resp = api
                    .with_retry(|api| api.get_user_tasks(serial.as_deref(), status, offset, limit))
                    .map_err(|err| CliError::Message(err.to_string()))?;
                persist_api_tokens(&dir, &session, &api)?;
                println!(
                    "cloud tasks: total={}  showing={}  offset={}  limit={}",
                    resp.total,
                    resp.hits.len(),
                    offset,
                    limit
                );
                for t in resp.hits {
                    println!(
                        "  {}  status={}  mode={:<10}  {} ({})  {}  {}",
                        t.id,
                        t.status,
                        if t.mode.is_empty() { "-" } else { &t.mode },
                        t.device_name,
                        t.device_id,
                        t.start_time,
                        t.title
                    );
                }
            }
        }
        DeviceCommand::CloudStatus { serial, timeout } => {
            let target = resolve_target("", "", &serial, false, false)?;
            if !target.cloud.has_bearer() || target.cloud.user_id.is_empty() {
                return Err(CliError::Message(
                    "cloud MQTT needs cloud_user and cloud_token in the config dir".into(),
                ));
            }
            let (snap, transport) = fetch_session_telemetry(
                &target,
                SessionLegMode::CloudOnly,
                Duration::from_secs(timeout.max(2)),
            )?;
            print_full_telemetry(&snap.machine, &snap.ams, &transport);
        }
        DeviceCommand::Devices => {
            let dir = default_config_dir();
            let (session, mut api) = load_cloud_api(&dir)?;
            let devices = api
                .with_retry(|api| api.list_devices())
                .map_err(|err| CliError::Message(err.to_string()))?;
            persist_api_tokens(&dir, &session, &api)?;
            if devices.is_empty() {
                println!("no bound devices");
            }
            for d in devices {
                println!(
                    "{}  {}  {}  online={}  fw={}",
                    d.dev_id, d.name, d.dev_name, d.online, d.dev_ver
                );
            }
        }
        DeviceCommand::Rename { serial, name } => {
            let dir = default_config_dir();
            let (session, mut api) = load_cloud_api(&dir)?;
            let dev_id = if !serial.trim().is_empty() {
                serial.trim().to_string()
            } else {
                session.serial.clone()
            };
            if dev_id.is_empty() {
                return Err(CliError::Message(
                    "device rename needs --serial or cloud_serial in config dir".into(),
                ));
            }
            let _ = api
                .with_retry(|api| api.rename_device(&dev_id, &name))
                .map_err(|err| CliError::Message(err.to_string()))?;
            persist_api_tokens(&dir, &session, &api)?;
            println!("renamed {dev_id} -> {name}");
        }
        DeviceCommand::BindDetect { host, timeout } => {
            let ip = if !host.trim().is_empty() {
                host.trim().to_string()
            } else {
                let target = resolve_target("", "", "", true, false)?;
                if target.host.is_empty() {
                    return Err(CliError::Message(
                        "device bind-detect needs --host (or a printer advertising on SSDP)".into(),
                    ));
                }
                target.host
            };
            let det = bind::bind_detect(&ip, Duration::from_secs(timeout.max(1)))
                .map_err(|err| CliError::Message(err.to_string()))?;
            println!(
                "dev_id={}  model={}  name={}  version={}  bind={}  connect={}",
                det.dev_id,
                det.model_id,
                det.dev_name,
                det.version,
                det.bind_state,
                det.connect_type
            );
        }
        DeviceCommand::Logout { local_only } => {
            let dir = default_config_dir();
            let session = load_cloud_session(&dir).unwrap_or_default();
            if !local_only && session.has_bearer() {
                let api = CloudApi::new(
                    &session.region,
                    &session.access_token,
                    &session.refresh_token,
                )
                .with_user_id(&session.user_id);
                api.logout()
                    .map_err(|err| CliError::Message(err.to_string()))?;
                println!("cloud session logged out");
            }
            for file in ["cloud_token", "cloud_refresh"] {
                let path = dir.join(file);
                if path.exists() {
                    std::fs::remove_file(&path)?;
                }
            }
            println!("cleared local cloud tokens under {}", dir.display());
        }
        DeviceCommand::Login {
            account,
            password,
            code,
            region,
            oauth,
            ticket,
            no_open,
        } => {
            let dir = default_config_dir();
            let result = if let Some(ticket) = ticket.filter(|t| !t.trim().is_empty()) {
                elysian_protocol::login_with_ticket(&region, ticket.trim())
                    .map_err(|err| CliError::Message(err.to_string()))?
            } else if oauth {
                let url =
                    elysian_protocol::sign_in_url(&region, &elysian_protocol::oauth_callback_url());
                println!("Open this URL and sign in with Google / Apple / email:");
                println!("{url}");
                println!(
                    "Waiting on {} (Studio ticket callback)…",
                    elysian_protocol::oauth_callback_url()
                );
                elysian_protocol::oauth_login(&region, !no_open, Duration::from_secs(1200))
                    .map_err(|err| CliError::Message(err.to_string()))?
            } else {
                let account = account
                    .ok_or_else(|| CliError::Message("login needs --account or --oauth".into()))?;
                let password = password
                    .ok_or_else(|| CliError::Message("login needs --password or --oauth".into()))?;
                let result = CloudApi::login(&region, &account, &password, code.as_deref())
                    .map_err(|err| CliError::Message(err.to_string()))?;
                match result {
                    LoginResult::NeedsCode { .. } if code.is_none() => {
                        eprint!("email code: ");
                        let mut line = String::new();
                        std::io::stdin().read_line(&mut line)?;
                        CloudApi::login(&region, &account, &password, Some(line.trim()))
                            .map_err(|err| CliError::Message(err.to_string()))?
                    }
                    other => other,
                }
            };
            let session = elysian_protocol::persist_login(&dir, &region, result)
                .map_err(|err| CliError::Message(err.to_string()))?;
            for line in session.status_lines() {
                println!("{line}");
            }
        }
        DeviceCommand::Gcode {
            host,
            code,
            serial,
            line,
        } => {
            let backend = lan_backend(host, code, serial)?;
            let report = tokio::runtime::Runtime::new()?
                .block_on(send_gcode_line(&backend, &line))
                .map_err(|err| CliError::Message(err.to_string()))?;
            match report {
                Some(body) => println!("{body}"),
                None => println!("gcode_line published (no report within 5s)"),
            }
        }
        DeviceCommand::InstallCert { host, code, serial } => {
            let backend = lan_backend(host, code, serial)?;
            let report = tokio::runtime::Runtime::new()?
                .block_on(install_app_cert(&backend))
                .map_err(|err| CliError::Message(err.to_string()))?;
            match report {
                Some(body) => println!("{body}"),
                None => println!("app_cert_install published (no report within 8s)"),
            }
        }
        DeviceCommand::Camera {
            host,
            code,
            serial,
            cloud,
            pure_cloud,
            relay_only,
            lan,
            frames,
            output,
        } => {
            let path_mode = if relay_only {
                TutkPathMode::RelayOnly
            } else if pure_cloud {
                TutkPathMode::CloudOnly
            } else {
                TutkPathMode::Auto
            };
            let force_cloud = cloud || pure_cloud || relay_only;
            run_camera_capture(
                &host,
                &code,
                &serial,
                force_cloud,
                force_lan_flag(lan),
                path_mode,
                frames.max(1),
                &output,
            )?;
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Parallel Rust Slic3r helpers
// ---------------------------------------------------------------------------

fn cpu_gpu_request(cpu: bool, gpu: bool) -> SliceRequest {
    if cpu {
        SliceRequest::Cpu
    } else if gpu {
        SliceRequest::Vulkan
    } else {
        SliceRequest::Default
    }
}

#[derive(Debug, Clone, Copy)]
struct SliceCliOpts {
    request: SliceRequest,
    plate: u32,
    by_object: bool,
    adaptive_layer_height: bool,
    adaptive_quality: f64,
    adaptive_smooth: f64,
    want_stats: bool,
}

fn default_open_timing_path() -> PathBuf {
    let rel = PathBuf::from("tests/belle/belle_zzz.3mf");
    let mut candidates = vec![rel.clone()];
    if let Ok(cwd) = std::env::current_dir() {
        candidates.push(cwd.join(&rel));
    }
    candidates.push(
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join(&rel),
    );
    candidates.into_iter().find(|p| p.is_file()).unwrap_or(rel)
}

fn world_volumes_by_object_for_plate(
    model: &elysian_model::Model,
    plate: usize,
) -> Vec<Vec<elysian_model::ModelVolume>> {
    let indices = model.plate_object_indices(plate);
    let mut objects = Vec::new();
    for i in indices {
        let Some(object) = model.objects.get(i) else {
            continue;
        };
        let volumes = object.volumes_or_mesh();
        let instances = if object.instances.is_empty() {
            vec![elysian_model::Instance::default()]
        } else {
            object.instances.clone()
        };
        for inst in instances {
            let mut inst_vols = Vec::new();
            for mut vol in volumes.clone() {
                if vol.hidden {
                    continue;
                }
                vol.mesh = inst.apply_to_mesh(&vol.mesh);
                inst_vols.push(vol);
            }
            if inst_vols.iter().any(|v| v.volume_type.is_model_part()) {
                objects.push(inst_vols);
            }
        }
    }
    objects
}

fn merged_part_mesh(volumes: &[elysian_model::ModelVolume]) -> Option<elysian_geom::TriangleMesh> {
    let mut merged = elysian_geom::TriangleMesh::default();
    for v in volumes.iter().filter(|v| v.volume_type.is_model_part()) {
        merged.append(&v.mesh);
    }
    (!merged.indices.is_empty()).then_some(merged)
}

fn slice_file_with_options(
    model: &elysian_model::Model,
    settings: &SliceSettings,
    opts: SliceCliOpts,
) -> Result<(String, Option<ProcessedToolpath>), CliError> {
    if opts.plate == 0 {
        return Err(CliError::Message("plate index is 1-based (got 0)".into()));
    }
    let mut cuda = match opts.request.cuda_kernel() {
        Some(kind) => Some(CudaContourJob::new(kind).map_err(|err| {
            CliError::Message(format!(
                "{} required (--cuda) but unavailable: {err}",
                kind.label()
            ))
        })?),
        None => None,
    };
    let out = slice_plate(model, settings, opts, cuda.as_mut())?;
    if let Some(job) = &cuda {
        let s = job.stats;
        tracing::info!(
            "{}: init {:?}, mesh upload {:?}, kernel {:?}, host cull {:?}, host stitch {:?} ({} meshes, {} batches, {} candidates)",
            job.name(),
            s.init,
            s.mesh_upload,
            s.kernel,
            s.host_cull,
            s.host_stitch,
            s.meshes,
            s.batches,
            s.candidates
        );
    }
    Ok(out)
}

/// Slice one plate. `cuda` is `Some` exactly when the user asked for CUDA:
/// every contour then comes from that one job, objects in order, no fallback.
fn slice_plate(
    model: &elysian_model::Model,
    settings: &SliceSettings,
    opts: SliceCliOpts,
    mut cuda: Option<&mut CudaContourJob>,
) -> Result<(String, Option<ProcessedToolpath>), CliError> {
    let plate_idx = (opts.plate - 1) as usize;
    let cuda_tag = cuda
        .as_deref()
        .map(|job| format!(", {}", job.name()))
        .unwrap_or_default();

    if opts.by_object {
        let per_object = world_volumes_by_object_for_plate(model, plate_idx);
        if per_object.is_empty() {
            return Err(CliError::Message(format!(
                "plate {} has no printable objects ({} plate(s))",
                opts.plate,
                model.plates.len()
            )));
        }
        let results = if opts.adaptive_layer_height {
            let mut out = Vec::with_capacity(per_object.len());
            for vols in &per_object {
                let mesh = merged_part_mesh(vols)
                    .ok_or_else(|| CliError::Message("object has no printable triangles".into()))?;
                let profile = LayerHeightProfile::adaptive_for_mesh(
                    &mesh,
                    settings,
                    opts.adaptive_quality,
                    opts.adaptive_smooth,
                );
                out.push(match cuda.as_deref_mut() {
                    Some(job) => {
                        slice_volumes_on_cuda(job, vols, settings, Some(&profile), None, |_| {})?
                    }
                    None => slice_volumes_with_profile(vols, settings, &profile)?,
                });
            }
            out
        } else if let Some(job) = cuda.as_deref_mut() {
            per_object
                .iter()
                .map(|vols| slice_volumes_on_cuda(job, vols, settings, None, None, |_| {}))
                .collect::<Result<Vec<_>, _>>()?
        } else {
            let cancel = AtomicBool::new(false);
            slice_objects_parallel(&per_object, settings, &cancel, |_| {})?
        };
        if results.len() > 1 {
            check_print_path_conflicts(&results)?;
        }
        let total_layers: usize = results.iter().map(|r| r.layers.len()).sum();
        tracing::info!(
            "sliced {} object(s) by-object ({total_layers} total layers{cuda_tag})",
            results.len()
        );
        let gcode = write_gcode_for_objects(settings, &results)?;
        let tp = opts
            .want_stats
            .then(|| process_gcode_moves(&gcode, settings));
        return Ok((gcode, tp));
    }

    let volumes = model.world_volumes_for_plate(plate_idx);
    let object_settings = elysian_model::agreed_object_settings(&volumes, settings);

    if opts.adaptive_layer_height {
        let mesh = model.mesh_for_plate(plate_idx).ok_or_else(|| {
            CliError::Message(format!(
                "plate {} is empty or missing ({} plate(s))",
                opts.plate,
                model.plates.len()
            ))
        })?;
        let profile = LayerHeightProfile::adaptive_for_mesh(
            &mesh,
            &object_settings,
            opts.adaptive_quality,
            opts.adaptive_smooth,
        );
        let volume_slice = volumes
            .iter()
            .any(elysian_model::ModelVolume::needs_volume_slice);
        let sliced = match (cuda, volume_slice) {
            (Some(job), true) => {
                slice_volumes_on_cuda(job, &volumes, settings, Some(&profile), None, |_| {})?
            }
            (Some(job), false) => {
                slice_mesh_on_cuda(job, &mesh, &object_settings, Some(&profile), None, |_| {})?
            }
            (None, true) => slice_volumes_with_profile(&volumes, settings, &profile)?,
            (None, false) => slice_mesh_with_profile(&mesh, &object_settings, &profile)?,
        };
        tracing::info!(
            "sliced {} adaptive layers ({} profile knots{cuda_tag})",
            sliced.layers.len(),
            profile.knots.len()
        );
        return emit_gcode_and_opt_stats(settings, &sliced, opts.want_stats);
    }

    if volumes
        .iter()
        .any(elysian_model::ModelVolume::needs_volume_slice)
    {
        if !volumes.iter().any(|v| v.volume_type.is_model_part()) {
            return Err(CliError::Message(format!(
                "plate {} has no printable volumes ({} plate(s))",
                opts.plate,
                model.plates.len()
            )));
        }
        if matches!(opts.request, SliceRequest::Vulkan | SliceRequest::Cuda(_)) {
            tracing::info!("volume modifiers: GPU plane, Clipper booleans stay on CPU");
        }
        let (sliced, backend) = match (cuda, opts.request) {
            (Some(job), _) => (
                slice_volumes_on_cuda(job, &volumes, settings, None, None, |_| {})?,
                job.name(),
            ),
            (None, SliceRequest::Cpu) => (
                elysian_slicer::slice_volumes(&volumes, settings)?,
                SliceBackend::Cpu.as_str(),
            ),
            (None, SliceRequest::Vulkan) => {
                let (sliced, backend) = slice_volumes_with_gpu_or_cpu(&volumes, settings)?;
                if backend != SliceBackend::VulkanCompute {
                    return Err(CliError::Message(
                        "Vulkan compute required (--gpu) but no adapter".into(),
                    ));
                }
                (sliced, backend.as_str())
            }
            (None, _) => {
                let (sliced, backend) = slice_volumes_with_gpu_or_cpu(&volumes, settings)?;
                (sliced, backend.as_str())
            }
        };
        tracing::info!("sliced {} layers ({backend})", sliced.layers.len());
        return emit_gcode_and_opt_stats(settings, &sliced, opts.want_stats);
    }

    let mesh = model.mesh_for_plate(plate_idx).ok_or_else(|| {
        CliError::Message(format!(
            "plate {} is empty or missing ({} plate(s))",
            opts.plate,
            model.plates.len()
        ))
    })?;
    let (sliced, backend) = match (cuda, opts.request) {
        (Some(job), _) => (
            slice_mesh_on_cuda(job, &mesh, &object_settings, None, None, |_| {})?,
            job.name(),
        ),
        (None, SliceRequest::Cpu) => (
            slice_mesh(&mesh, &object_settings)?,
            SliceBackend::Cpu.as_str(),
        ),
        (None, SliceRequest::Vulkan) => (
            slice_on_vulkan(&mesh, &object_settings)?,
            SliceBackend::VulkanCompute.as_str(),
        ),
        (None, _) => {
            let (sliced, backend) = slice_with_gpu_or_cpu(&mesh, &object_settings)?;
            (sliced, backend.as_str())
        }
    };
    tracing::info!("sliced {} layers ({backend})", sliced.layers.len());
    emit_gcode_and_opt_stats(settings, &sliced, opts.want_stats)
}

fn emit_gcode_and_opt_stats(
    settings: &SliceSettings,
    sliced: &elysian_slicer::SliceResult,
    want_stats: bool,
) -> Result<(String, Option<ProcessedToolpath>), CliError> {
    if want_stats {
        let (gcode, tp) = write_gcode_and_process(settings, sliced, &GcodeOptions::default())?;
        Ok((gcode, Some(tp)))
    } else {
        Ok((write_gcode(settings, sliced)?, None))
    }
}

pub fn slice_file(
    model: &elysian_model::Model,
    settings: &SliceSettings,
    force_cpu: bool,
    force_gpu: bool,
    plate: u32,
) -> Result<String, CliError> {
    Ok(slice_file_with_options(
        model,
        settings,
        SliceCliOpts {
            request: cpu_gpu_request(force_cpu, force_gpu),
            plate,
            by_object: settings.print_sequence_by_object(),
            adaptive_layer_height: false,
            adaptive_quality: 0.5,
            adaptive_smooth: 5.0,
            want_stats: false,
        },
    )?
    .0)
}

fn infer_printer_model_id_cli(settings: &SliceSettings) -> String {
    if settings.nozzle_count() > 1 {
        return "O1C2".into();
    }
    let bed = settings.bed_shape();
    let w = bed.width();
    if w >= 300.0 {
        "O1C2".into()
    } else if w <= 190.0 {
        "N1".into()
    } else if settings.printer_structure.eq_ignore_ascii_case("i3") {
        "N2S".into()
    } else {
        "BL-P001".into()
    }
}

fn render_cli_plate_thumbnail(
    model: &elysian_model::Model,
    settings: &SliceSettings,
    plate_zero_based: usize,
) -> Option<Vec<u8>> {
    let w = 256u32;
    let h = 256u32;
    let mut rgba = vec![0u8; (w * h * 4) as usize];
    for y in 0..h {
        for x in 0..w {
            let idx = ((y * w + x) * 4) as usize;
            let on_grid = (x % 32 == 0) || (y % 32 == 0);
            let on_border = x < 4 || y < 4 || x >= w - 4 || y >= h - 4;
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
    let bed = settings.bed_shape();
    let (bed_min_x, bed_min_y, _, _) = bed.printable_aabb();
    let bw = bed.width().max(1.0);
    let bh = bed.height().max(1.0);
    let vols = model.world_volumes_for_plate(plate_zero_based);
    for (vi, vol) in vols.iter().enumerate() {
        let palette: [[u8; 3]; 6] = [
            [0x00, 0xAE, 0x42],
            [0x29, 0x79, 0xFF],
            [0xFF, 0x8A, 0x1A],
            [0xE5, 0x39, 0x35],
            [0xAB, 0x47, 0xBC],
            [0x26, 0xC6, 0xDA],
        ];
        let color = palette[vi % palette.len()];
        if let Some(aabb) = vol.mesh.aabb() {
            let x0 = (((aabb.min.x - bed_min_x) / bw).clamp(0.0, 1.0) * (w - 1) as f32) as u32;
            let x1 = (((aabb.max.x - bed_min_x) / bw).clamp(0.0, 1.0) * (w - 1) as f32) as u32;
            let y0 =
                ((1.0 - ((aabb.max.y - bed_min_y) / bh).clamp(0.0, 1.0)) * (h - 1) as f32) as u32;
            let y1 =
                ((1.0 - ((aabb.min.y - bed_min_y) / bh).clamp(0.0, 1.0)) * (h - 1) as f32) as u32;
            for py in y0.min(y1)..=y0.max(y1).min(h - 1) {
                for px in x0.min(x1)..=x0.max(x1).min(w - 1) {
                    let idx = ((py * w + px) * 4) as usize;
                    rgba[idx] = color[0];
                    rgba[idx + 1] = color[1];
                    rgba[idx + 2] = color[2];
                    rgba[idx + 3] = 255;
                }
            }
        }
    }
    encode_rgba_png(&Frame {
        width: w,
        height: h,
        rgba,
    })
    .ok()
}

fn build_cli_sliced_3mf_input(
    input_path: &Path,
    model: &elysian_model::Model,
    settings: &SliceSettings,
    plate_1based: u32,
    gcode: &str,
    tp: &ProcessedToolpath,
) -> Sliced3mfInput {
    let plate_zero = plate_1based.saturating_sub(1) as usize;
    let title = input_path
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("Elysian Print")
        .to_string();
    let plate_name = model
        .plates
        .get(plate_zero)
        .map(|p| p.name.clone())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| format!("Plate {plate_1based}"));

    let objects: Vec<SliceObjectInfo> = model
        .plate_object_indices(plate_zero)
        .into_iter()
        .enumerate()
        .filter_map(|(idx, obj_idx)| {
            let obj = model.objects.get(obj_idx)?;
            let name = if obj.name.trim().is_empty() {
                format!("Object {}", idx + 1)
            } else {
                obj.name.clone()
            };
            Some(SliceObjectInfo {
                identify_id: (obj_idx as u32) + 1,
                name,
                skipped: false,
            })
        })
        .collect();

    let nozzle_diameters = if settings.nozzle_diameters_mm.is_empty() {
        vec![settings.nozzle_diameter_mm.max(0.2)]
    } else {
        settings.nozzle_diameters_mm.clone()
    };
    let default_nozzle = nozzle_diameters.first().copied().unwrap_or(0.4);
    let default_fil_id = if settings.filament_id.trim().is_empty() {
        "GFA00".to_string()
    } else {
        settings.filament_id.clone()
    };
    let default_fil_type = if settings.filament_type.trim().is_empty() {
        "PLA".to_string()
    } else {
        settings.filament_type.clone()
    };
    let default_color = if settings.filament_colour.trim().is_empty() {
        "#FFFFFF".to_string()
    } else {
        settings.filament_colour.clone()
    };

    let support_used = settings.enable_support
        || tp.feature_times.iter().any(|ft| {
            matches!(
                ft.role,
                MoveRole::Support | MoveRole::SupportInterface | MoveRole::SupportIroning
            ) && ft.time_s > 0.0
        });

    let mut filaments: Vec<SliceFilamentInfo> = tp
        .filament_usage
        .iter()
        .map(|u| SliceFilamentInfo {
            id: u32::from(u.filament_id) + 1,
            filament_id: default_fil_id.clone(),
            filament_type: default_fil_type.clone(),
            color: default_color.clone(),
            used_m: u.length_mm / 1000.0,
            used_g: u.weight_g,
            nozzle_diameter: nozzle_diameters
                .get(usize::from(u.extruder_id))
                .copied()
                .unwrap_or(default_nozzle),
            used_for_object: true,
            used_for_support: support_used,
        })
        .collect();
    if filaments.is_empty() {
        let len_m = tp.summary.filament_mm / 1000.0;
        let radius_mm = settings.filament_diameter_mm.max(1.0) * 0.5;
        let vol_cm3 =
            (std::f64::consts::PI * radius_mm * radius_mm * tp.summary.filament_mm) / 1000.0;
        let density = if settings.filament_density_g_cm3 > 0.0 {
            settings.filament_density_g_cm3
        } else {
            1.24
        };
        filaments.push(SliceFilamentInfo {
            id: 1,
            filament_id: default_fil_id,
            filament_type: default_fil_type,
            color: default_color,
            used_m: len_m,
            used_g: vol_cm3 * density,
            nozzle_diameter: default_nozzle,
            used_for_object: true,
            used_for_support: support_used,
        });
    }

    let weight_g: f64 = filaments.iter().map(|f| f.used_g).sum();
    let thumbnail_png = read_3mf_thumbnail(input_path)
        .ok()
        .flatten()
        .or_else(|| render_cli_plate_thumbnail(model, settings, plate_zero));

    let mut plate_pack = PlatePackInput::minimal(plate_1based, gcode);
    plate_pack.name = plate_name;
    plate_pack.thumbnail_png = thumbnail_png;
    plate_pack.prediction_secs = tp.summary.time_s.round().max(0.0) as u64;
    plate_pack.weight_g = weight_g;
    plate_pack.printer_model_id = infer_printer_model_id_cli(settings);
    plate_pack.nozzle_diameters = nozzle_diameters;
    plate_pack.support_used = support_used;
    plate_pack.label_object_enabled = !objects.is_empty();
    plate_pack.filaments = filaments;
    plate_pack.objects = objects;

    Sliced3mfInput {
        title,
        plates: vec![plate_pack],
        project_settings_json: project_settings_json(settings).ok(),
        ..Sliced3mfInput::default()
    }
}

fn move_role_label(role: MoveRole) -> &'static str {
    match role {
        MoveRole::OuterWall => "Outer wall",
        MoveRole::InnerWall => "Inner wall",
        MoveRole::OverhangWall => "Overhang wall",
        MoveRole::SparseInfill => "Sparse infill",
        MoveRole::SolidInfill => "Internal solid infill",
        MoveRole::FloatingVerticalShell => "Floating vertical shell",
        MoveRole::TopSurface => "Top surface",
        MoveRole::BottomSurface => "Bottom surface",
        MoveRole::Bridge => "Bridge",
        MoveRole::GapInfill => "Gap infill",
        MoveRole::Support => "Support",
        MoveRole::SupportInterface => "Support interface",
        MoveRole::SupportIroning => "Support ironing",
        MoveRole::Skirt => "Skirt",
        MoveRole::Brim => "Brim",
        MoveRole::PrimeTower => "Prime tower",
        MoveRole::Ironing => "Ironing",
        MoveRole::Travel => "Travel",
        MoveRole::Retract => "Retract",
        MoveRole::Unretract => "Unretract",
        MoveRole::Wipe => "Wipe",
        MoveRole::Seam => "Seam",
        MoveRole::Custom => "Custom",
    }
}

fn slicer_nozzle_label(extruder_id: u8) -> &'static str {
    match extruder_id {
        0 => "Left Nozzle (T0)",
        1 => "Right Nozzle (T1)",
        _ => "Extruder",
    }
}

fn print_toolpath_stats(tp: &ProcessedToolpath) {
    println!("=== Slice Stats ===");
    println!(
        "estimated_time: {} ({:.1}s)  layers: {}  moves: {}",
        format_time_dhms(tp.summary.time_s),
        tp.summary.time_s,
        tp.layer_zs.len(),
        tp.summary.move_count
    );
    println!(
        "total_filament: {:.2} mm ({:.2} m)  {:.2} cm^3  {:.2} g  cost={:.2}  toolchanges={}  flush={:.1} mm^3",
        tp.summary.filament_mm,
        tp.summary.filament_mm / 1000.0,
        tp.summary.filament_cm3,
        tp.summary.filament_g,
        tp.total_cost,
        tp.toolchange_count,
        tp.total_flush_volume_mm3
    );
    if !tp.filament_usage.is_empty() {
        println!("filaments ({}):", tp.filament_usage.len());
        for f in &tp.filament_usage {
            println!(
                "  filament[{}] (T{} {}): {:.2} mm ({:.2} m)  {:.2} cm^3  {:.2} g  cost={:.2}  flush={:.1} mm^3  tower={:.2} g",
                usize::from(f.filament_id) + 1,
                f.extruder_id,
                slicer_nozzle_label(f.extruder_id),
                f.length_mm,
                f.length_mm / 1000.0,
                f.volume_cm3,
                f.weight_g,
                f.cost,
                f.flush_volume_mm3,
                f.prime_tower_g
            );
        }
    }
    if !tp.extruder_usage.is_empty() {
        println!("nozzles ({}):", tp.extruder_usage.len());
        for e in &tp.extruder_usage {
            println!(
                "  T{} ({}): time={} ({:.1}s)  filament={:.2} mm ({:.2} g)  moves={}",
                e.extruder_id,
                slicer_nozzle_label(e.extruder_id),
                format_time_dhms(e.time_s),
                e.time_s,
                e.filament_mm,
                e.filament_g,
                e.move_count
            );
        }
    }
    if !tp.feature_times.is_empty() {
        let mut sorted = tp.feature_times.clone();
        sorted.sort_by(|a, b| b.time_s.total_cmp(&a.time_s));
        println!("feature_times:");
        for ft in sorted {
            println!(
                "  {:<24}  {:>10}  ({:5.1}%)",
                move_role_label(ft.role),
                format_time_dhms(ft.time_s),
                ft.fraction * 100.0
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Device target resolution, MQTT session & telemetry formatting
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct ResolvedTarget {
    host: String,
    code: String,
    serial: String,
    cloud: CloudSession,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SessionLegMode {
    LanOnly,
    CloudOnly,
    LanPriority,
}

fn load_cloud_api(dir: &Path) -> Result<(CloudSession, CloudApi), CliError> {
    let session = load_cloud_session(dir).map_err(|err| CliError::Message(err.to_string()))?;
    if !session.has_bearer() {
        return Err(CliError::Message(
            "cloud_token missing; run `keys import-studio` or `device login`".into(),
        ));
    }
    let api = CloudApi::new(
        &session.region,
        &session.access_token,
        &session.refresh_token,
    )
    .with_user_id(&session.user_id);
    Ok((session, api))
}

fn resolve_target(
    cli_host: &str,
    cli_code: &str,
    cli_serial: &str,
    discover_lan: bool,
    allow_cloud_ip_lookup: bool,
) -> Result<ResolvedTarget, CliError> {
    let dir = default_config_dir();
    let cloud = load_cloud_session(&dir).unwrap_or_default();
    let lan_codes = load_lan_codes(&dir);

    let mut host = cli_host.trim().to_string();
    let mut code = cli_code.trim().to_string();
    let explicit_serial = !cli_serial.trim().is_empty();
    let mut serial = cli_serial.trim().to_string();

    if serial.is_empty() && !cloud.serial.is_empty() && lan_codes.contains_key(&cloud.serial) {
        serial = cloud.serial.clone();
    }

    if discover_lan && (host.is_empty() || serial.is_empty()) {
        if let Ok(printers) = elysian_protocol::discover(Duration::from_secs(2)) {
            let matched = if !serial.is_empty() {
                printers
                    .iter()
                    .find(|p| p.dev_id.eq_ignore_ascii_case(&serial))
                    .or_else(|| printers.first())
            } else {
                printers
                    .iter()
                    .find(|p| lan_codes.contains_key(&p.dev_id))
                    .or_else(|| printers.first())
            };
            if let Some(p) = matched {
                if host.is_empty() {
                    host = p.dev_ip.clone();
                }
                if serial.is_empty() {
                    serial = p.dev_id.clone();
                }
            }
        }
    }

    if serial.is_empty() && !lan_codes.is_empty() {
        serial = lan_codes
            .keys()
            .find(|k| k.starts_with("31B"))
            .or_else(|| lan_codes.keys().next())
            .cloned()
            .unwrap_or_default();
    }

    if serial.is_empty() && !host.is_empty() {
        if let Ok(cn) = peek_peer_cn(&host, LAN_MQTT_PORT) {
            if !cn.is_empty() {
                serial = cn;
            }
        }
    }

    if code.is_empty() && !serial.is_empty() {
        if let Some(c) = lan_codes.get(&serial) {
            code = c.clone();
        }
    }
    if code.is_empty() && lan_codes.len() == 1 {
        if let Some(c) = lan_codes.values().next() {
            code = c.clone();
        }
    }

    let need_bind_lookup = (code.is_empty()
        || serial.is_empty()
        || (!explicit_serial && serial == cloud.serial && !lan_codes.contains_key(&serial)))
        && cloud.has_bearer();
    if need_bind_lookup {
        let mut api = CloudApi::new(&cloud.region, &cloud.access_token, &cloud.refresh_token)
            .with_user_id(&cloud.user_id);
        if let Ok(devs) = api.with_retry(|api| api.list_devices()) {
            let _ = persist_api_tokens(&dir, &cloud, &api);
            if !explicit_serial {
                let candidate = if serial.is_empty() {
                    cloud.serial.as_str()
                } else {
                    serial.as_str()
                };
                let resolved = camera_serial_from_bind(candidate, &devs);
                if !resolved.is_empty() {
                    serial = resolved;
                }
            }
            if code.is_empty() {
                if let Some(c) = lan_codes.get(&serial) {
                    code = c.clone();
                } else if let Some(d) = devs.iter().find(|d| d.dev_id.eq_ignore_ascii_case(&serial))
                {
                    if !d.access_code.is_empty() {
                        code = d.access_code.clone();
                    }
                }
            }
        }
    }

    if serial.is_empty() && !cloud.serial.is_empty() {
        serial = cloud.serial.clone();
    }

    if allow_cloud_ip_lookup && host.is_empty() && cloud.is_ready() {
        let mut session = cloud.clone();
        if !serial.is_empty() {
            session.serial = serial.clone();
        }
        let backend = CloudBackend::new(session);
        if let Ok((st, _)) = tokio::runtime::Runtime::new()?.block_on(backend.machine_and_ams()) {
            if !st.lan_ip.is_empty() {
                host = st.lan_ip;
            }
            if serial.is_empty() && !st.serial.is_empty() {
                serial = st.serial;
            }
        }
    }

    Ok(ResolvedTarget {
        host,
        code,
        serial,
        cloud,
    })
}

fn build_session_config(
    target: &ResolvedTarget,
    mode: SessionLegMode,
) -> Result<SessionConfig, CliError> {
    if target.serial.is_empty() {
        return Err(CliError::Message(
            "could not determine printer serial (pass --serial or import Studio config)".into(),
        ));
    }
    let dir = default_config_dir();
    let creds = load_from_dir(&dir).unwrap_or_default();
    let mut cfg = SessionConfig::new(&target.serial);
    cfg.credentials = creds;
    cfg.config_dir = dir;
    if mode != SessionLegMode::CloudOnly && !target.host.is_empty() && !target.code.is_empty() {
        cfg.lan_host = Some(target.host.clone());
        cfg.lan_access_code = Some(target.code.clone());
    }
    if mode != SessionLegMode::LanOnly
        && target.cloud.has_bearer()
        && !target.cloud.user_id.is_empty()
    {
        let mut c = target.cloud.clone();
        c.serial = target.serial.clone();
        cfg.cloud = Some(c);
    }
    if cfg.lan_host.is_none() && cfg.cloud.is_none() {
        return Err(CliError::Message(
            "no usable MQTT transport configured (need LAN --host/--code or cloud session)".into(),
        ));
    }
    Ok(cfg)
}

fn transport_label(snap: &SessionSnapshot, mode: SessionLegMode) -> String {
    match mode {
        SessionLegMode::LanOnly => "lan".into(),
        SessionLegMode::CloudOnly => "cloud".into(),
        SessionLegMode::LanPriority => match snap.transport {
            TransportMode::LanPreferred => "lan (LanPreferred)".into(),
            TransportMode::CloudSubscribed if snap.lan_connected && !snap.cloud_connected => {
                "lan".into()
            }
            TransportMode::CloudSubscribed => "cloud (CloudSubscribed)".into(),
        },
    }
}

fn fetch_session_telemetry(
    target: &ResolvedTarget,
    mode: SessionLegMode,
    timeout: Duration,
) -> Result<(SessionSnapshot, String), CliError> {
    let cfg = build_session_config(target, mode)?;
    let has_lan = cfg.lan_host.is_some();
    let rt = tokio::runtime::Runtime::new()?;
    rt.block_on(async move {
        let session = MqttSession::spawn(cfg);
        let mut events = session.subscribe_events();
        let deadline = Instant::now() + timeout;
        let mut first_status_at: Option<Instant> = None;

        loop {
            let snap = session.snapshot();
            let got_status =
                snap.machine.online && (!snap.machine.gcode_state.is_empty() || snap.machine.is_np);
            if got_status && first_status_at.is_none() {
                first_status_at = Some(Instant::now());
            }
            let got_ota = !snap.machine.ota_version.is_empty();
            let lan_settled = !has_lan
                || snap.transport == TransportMode::LanPreferred
                || (snap.lan_connected && !snap.cloud_connected);
            if got_status && got_ota && lan_settled {
                let label = transport_label(&snap, mode);
                session.shutdown().await;
                return Ok((snap, label));
            }
            let now = Instant::now();
            if now >= deadline {
                let label = transport_label(&snap, mode);
                session.shutdown().await;
                if got_status {
                    return Ok((snap, label));
                }
                return Err(CliError::Message(format!(
                    "timed out after {}s waiting for MQTT push_status",
                    timeout.as_secs()
                )));
            }
            if let Some(t0) = first_status_at {
                if now.saturating_duration_since(t0) >= Duration::from_millis(1800) {
                    let label = transport_label(&snap, mode);
                    session.shutdown().await;
                    return Ok((snap, label));
                }
            }
            let wait = deadline
                .saturating_duration_since(now)
                .min(Duration::from_millis(250));
            let _ = tokio::time::timeout(wait, events.recv()).await;
        }
    })
}

fn fetch_module_versions(
    target: &ResolvedTarget,
    mode: SessionLegMode,
    timeout: Duration,
) -> Result<(Vec<elysian_device::ModuleVersionInfo>, String, String), CliError> {
    let cfg = build_session_config(target, mode)?;
    let rt = tokio::runtime::Runtime::new()?;
    rt.block_on(async move {
        let session = MqttSession::spawn(cfg);
        let mut events = session.subscribe_events();
        let deadline = Instant::now() + timeout;
        let mut requested_extra = false;

        loop {
            let now = Instant::now();
            if now >= deadline {
                let snap = session.snapshot();
                let label = transport_label(&snap, mode);
                session.shutdown().await;
                return Ok((Vec::new(), snap.machine.ota_version, label));
            }
            let wait = deadline
                .saturating_duration_since(now)
                .min(Duration::from_millis(500));
            match tokio::time::timeout(wait, events.recv()).await {
                Ok(Ok(SessionEvent::ReportReceived { payload, .. })) => {
                    if let Some(mods) = mqtt::parse_module_versions(&payload) {
                        let ota = mqtt::parse_ota_version(&payload).unwrap_or_default();
                        let snap = session.snapshot();
                        let label = transport_label(&snap, mode);
                        session.shutdown().await;
                        return Ok((mods, ota, label));
                    }
                }
                Ok(Ok(SessionEvent::ConnectionChanged {
                    lan_connected,
                    cloud_connected,
                })) if (lan_connected || cloud_connected) && !requested_extra => {
                    requested_extra = true;
                    let _ = session.request_version().await;
                }
                _ => {}
            }
        }
    })
}

fn run_live_session(
    target: &ResolvedTarget,
    mode: SessionLegMode,
    duration_secs: Option<u64>,
    max_count: Option<usize>,
    verbose: bool,
) -> Result<(), CliError> {
    let cfg = build_session_config(target, mode)?;
    let rt = tokio::runtime::Runtime::new()?;
    rt.block_on(async move {
        let session = MqttSession::spawn(cfg);
        let mut events = session.subscribe_events();
        let deadline = duration_secs.map(|s| Instant::now() + Duration::from_secs(s.max(1)));
        let mut updates = 0usize;

        println!(
            "session started: serial={} mode={mode:?} duration={duration_secs:?} count={max_count:?}",
            target.serial
        );

        loop {
            if let Some(limit) = max_count {
                if updates >= limit {
                    break;
                }
            }
            let remaining = match deadline {
                Some(dl) => {
                    let now = Instant::now();
                    if now >= dl {
                        break;
                    }
                    Some(dl.saturating_duration_since(now))
                }
                None => None,
            };

            let next_ev = match remaining {
                Some(dur) => match tokio::time::timeout(dur, events.recv()).await {
                    Ok(ev) => ev,
                    Err(_) => break,
                },
                None => events.recv().await,
            };

            match next_ev {
                Ok(SessionEvent::ConnectionChanged {
                    lan_connected,
                    cloud_connected,
                }) => {
                    println!("[conn] lan={lan_connected} cloud={cloud_connected}");
                }
                Ok(SessionEvent::TransportChanged(t)) => {
                    println!("[transport] {t:?}");
                }
                Ok(SessionEvent::SnapshotUpdated(snap)) => {
                    updates += 1;
                    let tlabel = transport_label(&snap, mode);
                    if verbose {
                        println!("--- update #{updates} ({tlabel}) ---");
                        print_full_telemetry(&snap.machine, &snap.ams, &tlabel);
                    } else {
                        print_compact_telemetry(updates, &snap.machine, &snap.ams, &tlabel);
                    }
                }
                Ok(SessionEvent::Error(msg)) => {
                    eprintln!("[session error] {msg}");
                }
                Ok(SessionEvent::ReportReceived { .. }) => {}
                Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                    eprintln!("[session] skipped {n} lagged events");
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        }

        session.shutdown().await;
        println!("session closed after {updates} update(s)");
        Ok(())
    })
}

fn format_slot_opt(slot: Option<(u8, u8)>) -> String {
    match slot {
        Some((ams, tray)) => format!("AMS{ams}:S{tray}"),
        None => "-".into(),
    }
}

fn print_compact_telemetry(idx: usize, st: &MachineState, ams: &AmsState, transport: &str) {
    let nozzles = if st.extruders.is_dual() {
        let r = st
            .extruders
            .right()
            .map(|e| format!("{:.1}/{:.1}C", e.temp_c, e.target_temp_c))
            .unwrap_or_else(|| "-".into());
        let l = st
            .extruders
            .left()
            .map(|e| format!("{:.1}/{:.1}C", e.temp_c, e.target_temp_c))
            .unwrap_or_else(|| "-".into());
        let active = match st.extruders.current_extruder {
            0 => "R",
            1 => "L",
            x => return println!("[#{idx}] transport={transport} active={x}"),
        };
        format!("R={r} L={l} active={active}")
    } else {
        format!("nozzle={:.1}/{:.1}C", st.nozzle_temp_c, st.nozzle_target_c)
    };
    println!(
        "[#{idx}] {} transport={} state={} {}% layer={}/{} eta={}m {} bed={:.1}/{:.1}C chamber={:.1}/{:.1}C ams_units={} hms={} lan_ip={} ota={}",
        st.serial,
        transport,
        st.gcode_state,
        st.mc_percent,
        st.layer_num,
        st.total_layer_num,
        st.mc_remaining_time_min,
        nozzles,
        st.bed_temp_c,
        st.bed_target_c,
        st.chamber_temp_c,
        st.chamber_target_c,
        ams.units.len(),
        st.hms.len(),
        if st.lan_ip.is_empty() { "-" } else { &st.lan_ip },
        if st.ota_version.is_empty() {
            "-"
        } else {
            &st.ota_version
        }
    );
}

fn print_full_telemetry(st: &MachineState, ams: &AmsState, transport: &str) {
    println!(
        "{}  {}  transport={}  online={}  state={}  {}%  layer={}/{}  eta={}m  spd={}({}%)  wifi={}  lan_ip={}  ota={}  developer_mode={}  file={}  err=0x{:08X}",
        st.serial,
        st.name,
        transport,
        st.online,
        st.gcode_state,
        st.mc_percent,
        st.layer_num,
        st.total_layer_num,
        st.mc_remaining_time_min,
        st.spd_lvl,
        st.spd_mag,
        st.wifi_signal,
        if st.lan_ip.is_empty() { "-" } else { &st.lan_ip },
        if st.ota_version.is_empty() { "-" } else { &st.ota_version },
        st.developer_mode,
        st.gcode_file,
        st.print_error
    );
    println!(
        "thermal: bed={:.1}/{:.1}C (state={})  chamber={:.1}/{:.1}C (ctc_state={})  fans=cool:{}/aux:{}/ch:{}/hb:{}",
        st.bed_temp_c,
        st.bed_target_c,
        st.bed_state,
        st.chamber_temp_c,
        st.chamber_target_c,
        st.chamber_ctc_state,
        st.cooling_fan,
        st.aux_fan,
        st.chamber_fan,
        st.heatbreak_fan
    );

    if st.extruders.is_dual() || !st.extruders.extruders.is_empty() {
        let active_name = match st.extruders.current_extruder {
            0 => "Right",
            1 => "Left",
            0xF => "Switching",
            _ => "Other",
        };
        println!(
            "extruders: count={}  active={} ({})  target={}  switch_state={}  busy_loading={}",
            st.extruders
                .total_count
                .max(st.extruders.extruders.len() as u8),
            st.extruders.current_extruder,
            active_name,
            st.extruders.target_extruder,
            st.extruders.switch_state,
            st.extruders.busy_loading
        );
        for e in &st.extruders.extruders {
            let side = match e.id {
                0 => "Right",
                1 => "Left",
                _ => "Aux",
            };
            let active_mark = if e.id == st.extruders.current_extruder {
                " [ACTIVE]"
            } else {
                ""
            };
            println!(
                "  extruder[{}] ({side}){active_mark}: {:.1}/{:.1}C  nozzle={}  fil={}  buf={}  hnow={}  snow={}  z_bias={:.3}",
                e.id,
                e.temp_c,
                e.target_temp_c,
                e.has_nozzle,
                e.has_filament,
                e.buffer_has_filament,
                e.hnow,
                format_slot_opt(e.snow_slot()),
                e.z_bias
            );
        }
    } else {
        println!(
            "nozzle: {:.1}/{:.1}C  diameter={}  type={}",
            st.nozzle_temp_c, st.nozzle_target_c, st.nozzle_diameter, st.nozzle_type
        );
    }

    if st.nozzle_rack.supported || st.nozzle_rack.reports_slots() {
        println!(
            "vortex_nozzle_rack: status={} ({})  pos={} ({})  cali={}  exist_mask=0x{:X}  toolhead={}  rack={}",
            st.nozzle_rack.status_label(),
            st.nozzle_rack.status,
            st.nozzle_rack.position_label(),
            st.nozzle_rack.position,
            st.nozzle_rack.cali,
            st.nozzle_rack.exist_mask,
            st.nozzle_rack.toolhead.len(),
            st.nozzle_rack.rack.len()
        );
        for slot in &st.nozzle_rack.toolhead {
            println!(
                "  toolhead[{}]: {:.1}mm {}  empty={}  color={}  wear={:.1}  fila={}",
                slot.id,
                slot.diameter,
                if slot.nozzle_type.is_empty() {
                    "-"
                } else {
                    &slot.nozzle_type
                },
                slot.empty,
                if slot.color.is_empty() {
                    "-"
                } else {
                    &slot.color
                },
                slot.wear,
                if slot.fila_id.is_empty() {
                    "-"
                } else {
                    &slot.fila_id
                }
            );
        }
        for slot in &st.nozzle_rack.rack {
            println!(
                "  rack[{}]:     {:.1}mm {}  empty={}  color={}  wear={:.1}  fila={}",
                slot.id,
                slot.diameter,
                if slot.nozzle_type.is_empty() {
                    "-"
                } else {
                    &slot.nozzle_type
                },
                slot.empty,
                if slot.color.is_empty() {
                    "-"
                } else {
                    &slot.color
                },
                slot.wear,
                if slot.fila_id.is_empty() {
                    "-"
                } else {
                    &slot.fila_id
                }
            );
        }
    }

    if st.airduct.supported || !st.airduct.parts.is_empty() || !st.airduct.modes.is_empty() {
        println!(
            "airduct: mode_cur={}  sub_mode={}  version={}  modes={}  parts={}",
            st.airduct.mode_cur,
            st.airduct.sub_mode,
            st.airduct.version,
            st.airduct.modes.len(),
            st.airduct.parts.len()
        );
        for p in &st.airduct.parts {
            println!(
                "  part[{}] (type={}): state={}->{}  func={}  range={}..{}",
                p.id, p.part_type, p.state, p.tar_state, p.func, p.range_start, p.range_end
            );
        }
    }

    if st.fila_switch.installed {
        println!(
            "fila_switch: in_a={}  in_b={}  out_a={:?}  out_b={:?}  stat={}",
            format_slot_opt(st.fila_switch.in_a),
            format_slot_opt(st.fila_switch.in_b),
            st.fila_switch.out_a_extruder,
            st.fila_switch.out_b_extruder,
            st.fila_switch.stat
        );
    }

    if ams.reports_hardware() {
        println!(
            "ams: units={}  trays={}  vir_slots={}  active_slot={:?}",
            ams.units.len(),
            ams.trays.len(),
            ams.vir_slots.len(),
            ams.active_slot
        );
        for u in &ams.units {
            let hum = u
                .humidity_percent
                .map(|p| format!("{p}%"))
                .or_else(|| u.humidity.map(|h| format!("lvl:{h}")))
                .unwrap_or_else(|| "-".into());
            let temp = u
                .temp
                .map(|t| format!("{t:.1}C"))
                .unwrap_or_else(|| "-".into());
            let dry = match u.dry_time_min {
                Some(m) if m > 0 => format!("{} ({m}m)", u.dry_status_label()),
                _ => u.dry_status_label().into(),
            };
            println!(
                "  {} (id={}, type={}): humidity={}  temp={}  dry={}  bound_ext={}  switch_in={}",
                u.display_name(),
                u.id,
                u.ams_type,
                hum,
                temp,
                dry,
                u.bound_extruder,
                u.switch_input
            );
            for t in ams.trays.iter().filter(|t| t.ams_id == u.id) {
                let rem = t
                    .remain
                    .map(|r| format!("{r}%"))
                    .unwrap_or_else(|| "-".into());
                println!(
                    "    slot {}: {} {}  color={}  remain={}  idx={}",
                    t.id,
                    if t.filament_type.is_empty() {
                        "-"
                    } else {
                        &t.filament_type
                    },
                    t.tray_sub_brands,
                    if t.color.is_empty() { "-" } else { &t.color },
                    rem,
                    t.tray_info_idx
                );
            }
        }
        if ams.units.is_empty() {
            for t in &ams.trays {
                println!(
                    "  ams[{}] slot {}: {} color={} remain={:?}%",
                    t.ams_id, t.id, t.filament_type, t.color, t.remain
                );
            }
        }
        for vs in &ams.vir_slots {
            let rem = vs
                .remain
                .map(|r| format!("{r}%"))
                .unwrap_or_else(|| "-".into());
            println!(
                "  external vir_slot[{}]: {} {}  color={}  remain={}  idx={}",
                vs.id,
                if vs.filament_type.is_empty() {
                    "-"
                } else {
                    &vs.filament_type
                },
                vs.tray_sub_brands,
                if vs.color.is_empty() { "-" } else { &vs.color },
                rem,
                vs.tray_info_idx
            );
        }
        if ams.vir_slots.is_empty() {
            if let Some(vt) = &ams.vt_tray {
                println!(
                    "  external vt_tray: {}  color={}  remain={:?}%  idx={}",
                    vt.filament_type, vt.color, vt.remain, vt.tray_info_idx
                );
            }
        }
    }

    let fun2_display = if st.fun2_hex.is_empty() {
        format!("{:X}", st.fun2)
    } else {
        st.fun2_hex.clone()
    };
    println!(
        "capabilities: is_np={}  fun=0x{:X}  fun2=0x{}  secured={}  brtc={}  emmc_print={}  internal_model_read={}  nozzle_rack={}  remote_dry={}  mqtt_homing={}  mqtt_axis={}  fila_switch={}  sdcard={:?}",
        st.is_np,
        st.fun,
        fun2_display,
        st.is_secured(),
        st.supports_brtc(),
        st.supports_emmc_print(),
        st.supports_model_internal_storage(),
        st.supports_nozzle_rack(),
        st.supports_remote_dry(),
        st.supports_mqtt_homing(),
        st.supports_mqtt_axis_ctrl(),
        st.supports_fila_switch(),
        st.sdcard_state()
    );

    if !st.ipcam.tutk_server.is_empty()
        || !st.ipcam.rtsp_url.is_empty()
        || !st.ipcam.resolution.is_empty()
    {
        println!(
            "ipcam: res={}  tutk={}  rtsp={}  record={}  timelapse={}",
            st.ipcam.resolution,
            st.ipcam.tutk_server,
            st.ipcam.rtsp_url,
            st.ipcam.ipcam_record,
            st.ipcam.timelapse
        );
    }

    if !st.hms.is_empty() || st.print_error != 0 {
        let dir = default_config_dir();
        let cat = hms::HmsCatalog::load_for_device(&dir, &st.serial, "en");
        if st.print_error != 0 {
            let pe = cat.resolve_print_error(st.print_error, &st.serial);
            println!(
                "print_error [{}] {}: {}",
                pe.severity.label(),
                pe.error_code,
                pe.message
            );
        }
        for code in &st.hms {
            let entry = cat.resolve_hms(*code, &st.serial);
            println!(
                "hms [{}] {} ({}): {}",
                entry.severity.label(),
                entry.dashed_code,
                entry.long_error_code,
                entry.message
            );
        }
    }
}

fn print_hms_catalog_header(cat: &hms::HmsCatalog) {
    println!(
        "hms_catalog: prefix={}  lang={}  info={}  actions={}",
        if cat.model_prefix.is_empty() {
            "generic"
        } else {
            &cat.model_prefix
        },
        cat.lang,
        if cat.info.is_some() {
            "loaded"
        } else {
            "missing"
        },
        if cat.actions.is_some() {
            "loaded"
        } else {
            "missing"
        }
    );
}

fn decode_offline_hms_code(cat: &hms::HmsCatalog, raw: &str, serial: &str) -> Result<(), CliError> {
    let hex: String = raw
        .trim()
        .trim_start_matches("0x")
        .trim_start_matches("0X")
        .chars()
        .filter(|c| *c != '-' && *c != '_')
        .collect();
    if hex.len() == 16 {
        let attr = u32::from_str_radix(&hex[0..8], 16)
            .map_err(|_| CliError::Message(format!("invalid 16-hex HMS code '{raw}'")))?;
        let code = u32::from_str_radix(&hex[8..16], 16)
            .map_err(|_| CliError::Message(format!("invalid 16-hex HMS code '{raw}'")))?;
        let entry = cat.resolve_hms(HmsCode { attr, code }, serial);
        println!(
            "[{}] {} ({}): {}",
            entry.severity.label(),
            entry.dashed_code,
            entry.long_error_code,
            entry.message
        );
        if !entry.actions.is_empty() {
            let labels: Vec<String> = entry
                .actions
                .iter()
                .map(|a| format!("{} (code={})", a.label, a.code))
                .collect();
            println!("  actions: {}", labels.join(", "));
        }
        println!("  wiki: {}", entry.wiki_url);
        Ok(())
    } else if hex.len() == 8 {
        let val = u32::from_str_radix(&hex, 16)
            .map_err(|_| CliError::Message(format!("invalid 8-hex print_error '{raw}'")))?;
        let pe = cat.resolve_print_error(val, serial);
        println!(
            "[{}] print_error {}: {}",
            pe.severity.label(),
            pe.error_code,
            pe.message
        );
        if !pe.actions.is_empty() {
            let labels: Vec<String> = pe
                .actions
                .iter()
                .map(|a| format!("{} (code={})", a.label, a.code))
                .collect();
            println!("  actions: {}", labels.join(", "));
        }
        println!("  wiki: {}", pe.wiki_url);
        Ok(())
    } else {
        Err(CliError::Message(format!(
            "expected 16-hex HMS code or 8-hex print_error, got '{raw}'"
        )))
    }
}

fn print_filament_spools(spools: &[elysian_protocol::FilamentSpool], filter_id: Option<&str>) {
    if let Some(fid) = filter_id {
        let matched: Vec<_> = spools
            .iter()
            .filter(|s| {
                s.spool_id.eq_ignore_ascii_case(fid)
                    || s.filament_id.eq_ignore_ascii_case(fid)
                    || s.tray_uuid.eq_ignore_ascii_case(fid)
                    || s.tag_uid.eq_ignore_ascii_case(fid)
            })
            .collect();
        if matched.is_empty() {
            println!("no spool matching '{fid}'");
            return;
        }
        for s in matched {
            println!("spool_id:       {}", s.spool_id);
            println!("brand:          {}", s.brand);
            println!("material_type:  {}", s.material_type);
            println!("series:         {}", s.series);
            println!("filament_id:    {}", s.filament_id);
            println!("color:          {} ({})", s.color_code, s.color_name);
            println!("diameter:       {:.2} mm", s.diameter);
            println!(
                "weight:         {:.0}/{:.0} g ({}%)",
                s.net_weight, s.initial_weight, s.remain_percent
            );
            println!("status:         {}", s.status);
            println!(
                "in_printer:     {} (dev={} ams={} slot={})",
                s.in_printer, s.dev_id, s.ams_id, s.slot_id
            );
            if !s.note.is_empty() {
                println!("note:           {}", s.note);
            }
        }
        return;
    }

    println!("filaments ({}):", spools.len());
    for s in spools {
        let loc = if s.in_printer {
            format!("in_printer({} AMS{}:S{})", s.dev_id, s.ams_id, s.slot_id)
        } else {
            s.status.clone()
        };
        println!(
            "  {:<10}  {:<10}  {:<12}  {:<18}  {:<9}  {:>4.0}/{:<4.0}g ({:>3}%)  {}",
            s.spool_id,
            s.filament_id,
            s.brand,
            if s.series.is_empty() {
                &s.material_type
            } else {
                &s.series
            },
            s.color_code,
            s.net_weight,
            s.initial_weight,
            s.remain_percent,
            loc
        );
    }
}

// ---------------------------------------------------------------------------
// Smart camera capture + pure-Rust PNG encoder
// ---------------------------------------------------------------------------

fn force_lan_flag(lan: bool) -> bool {
    lan
}

#[allow(clippy::too_many_arguments)]
fn run_camera_capture(
    host: &str,
    code: &str,
    serial: &str,
    force_cloud: bool,
    force_lan: bool,
    path_mode: TutkPathMode,
    target_frames: usize,
    output: &Path,
) -> Result<(), CliError> {
    let dir = default_config_dir();
    let cloud_session = load_cloud_session(&dir).unwrap_or_default();
    let has_explicit_lan = !host.trim().is_empty() && !code.trim().is_empty();

    let capture_tutk = |ser: &str,
                        lan_code: &str,
                        lan_host: &str|
     -> Result<(Frame, CameraFrameStats, usize, f64, f64), CliError> {
        if !cloud_session.has_bearer() {
            return Err(CliError::Message(
                "cloud TUTK camera requires cloud_token (run `keys import-studio` or `device login`)"
                    .into(),
            ));
        }
        let mut target_serial = if !ser.trim().is_empty() {
            ser.trim().to_string()
        } else {
            cloud_session.serial.clone()
        };
        let mut api = CloudApi::new(
            &cloud_session.region,
            &cloud_session.access_token,
            &cloud_session.refresh_token,
        )
        .with_user_id(&cloud_session.user_id);
        if target_serial.is_empty() {
            if let Ok(devs) = api.with_retry(|api| api.list_devices()) {
                target_serial = camera_serial_from_bind("", &devs);
            }
        }
        if target_serial.is_empty() {
            return Err(CliError::Message(
                "device camera --cloud needs --serial or a bound cloud printer".into(),
            ));
        }
        let lan_hint: Option<Ipv4Addr> = match path_mode {
            TutkPathMode::Auto => lan_host.trim().parse().ok(),
            TutkPathMode::CloudOnly | TutkPathMode::RelayOnly => None,
        };
        let cancelled = Arc::new(AtomicBool::new(false));
        let started = Instant::now();
        let mut first_at: Option<Instant> = None;
        let mut last_frame = None;
        let mut last_stats = CameraFrameStats::default();
        let mut count = 0usize;
        stream_ttcode_frames_with_opts(
            &mut api,
            &target_serial,
            lan_code,
            None,
            lan_hint,
            path_mode,
            &cancelled,
            None,
            |f, stats| {
                if first_at.is_none() {
                    first_at = Some(Instant::now());
                }
                count += 1;
                last_frame = Some(f);
                last_stats = stats;
                count < target_frames
            },
        )
        .map_err(|err| CliError::Message(err.to_string()))?;
        let first_s = first_at
            .map(|t| t.duration_since(started).as_secs_f64())
            .unwrap_or(0.0);
        let stream_s = first_at.map(|t| t.elapsed().as_secs_f64()).unwrap_or(0.0);
        let fps = if count > 1 && stream_s > 0.01 {
            (count - 1) as f64 / stream_s
        } else {
            0.0
        };
        persist_api_tokens(&dir, &cloud_session, &api)?;
        let frame = last_frame
            .ok_or_else(|| CliError::Message("TUTK stream produced no decoded frame".into()))?;
        Ok((frame, last_stats, count, first_s, fps))
    };

    let capture_lan =
        |h: &str, c: &str, s: &str| -> Result<(ChamberCapture, &'static str), CliError> {
            let target = resolve_target(h, c, s, true, true)?;
            if target.host.is_empty() || target.code.is_empty() {
                return Err(CliError::Message(
                    "LAN camera requires --host and --code (or reachable LAN printer)".into(),
                ));
            }
            let cap = capture_chamber(&target.host, &target.code)
                .map_err(|err| CliError::Message(err.to_string()))?;
            let transport = match &cap {
                ChamberCapture::Frame(_) => "rtsps",
                ChamberCapture::Jpeg(_) => "mjpeg",
                ChamberCapture::Rtsps { .. } => "rtsps-sdp",
            };
            Ok((cap, transport))
        };

    let write_cloud_frame = |frame: &Frame,
                             stats: CameraFrameStats,
                             count: usize,
                             first_s: f64,
                             fps: f64| {
        let transport = stats.transport.map(|t| t.label()).unwrap_or("Cloud TUTK");
        if count > 1 {
            println!(
                    "streamed {count} frames ({}x{}) via {transport} · first_frame={first_s:.2}s · {fps:.1} fps · fec_rec={} fec_lost={} dropped={}",
                    frame.width,
                    frame.height,
                    stats.fec_recovered,
                    stats.fec_lost,
                    stats.frames_dropped,
                );
        }
        write_frame_output(output, frame, transport)
    };

    if force_cloud {
        let (frame, stats, count, first_s, fps) = capture_tutk(serial, code, host)?;
        return write_cloud_frame(&frame, stats, count, first_s, fps);
    }

    if force_lan {
        let (cap, transport) = capture_lan(host, code, serial)?;
        return write_capture_output(output, cap, transport);
    }

    // Smart transport selection:
    // - Explicit --host + --code: try LAN RTSPS :322 first, fall back to TUTK if cloud session exists.
    // - Otherwise: prefer native TUTK in Cloud Mode (H2C closes :322 in Cloud Mode), fall back to LAN RTSPS.
    if has_explicit_lan {
        match capture_lan(host, code, serial) {
            Ok((cap, transport)) => return write_capture_output(output, cap, transport),
            Err(lan_err) => {
                if cloud_session.has_bearer() {
                    tracing::info!(
                        "LAN camera unavailable ({lan_err}); falling back to native TUTK"
                    );
                    let (frame, stats, count, first_s, fps) = capture_tutk(serial, code, host)?;
                    return write_cloud_frame(&frame, stats, count, first_s, fps);
                }
                return Err(lan_err);
            }
        }
    }

    if cloud_session.has_bearer() {
        match capture_tutk(serial, code, host) {
            Ok((frame, stats, count, first_s, fps)) => {
                return write_cloud_frame(&frame, stats, count, first_s, fps);
            }
            Err(tutk_err) => {
                tracing::info!("TUTK camera failed ({tutk_err}); trying LAN RTSPS");
                if let Ok((cap, transport)) = capture_lan(host, code, serial) {
                    return write_capture_output(output, cap, transport);
                }
                return Err(tutk_err);
            }
        }
    }

    let (cap, transport) = capture_lan(host, code, serial)?;
    write_capture_output(output, cap, transport)
}

fn write_capture_output(
    output: &Path,
    cap: ChamberCapture,
    transport: &str,
) -> Result<(), CliError> {
    match cap {
        ChamberCapture::Frame(frame) => write_frame_output(output, &frame, transport),
        ChamberCapture::Jpeg(jpeg) => {
            let wants_png = output
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("png"));
            if wants_png {
                let frame =
                    jpeg_to_frame(&jpeg).map_err(|err| CliError::Message(err.to_string()))?;
                write_frame_output(output, &frame, transport)
            } else {
                std::fs::write(output, &jpeg)?;
                println!(
                    "wrote {} ({} bytes, JPEG, transport={transport})",
                    output.display(),
                    jpeg.len()
                );
                Ok(())
            }
        }
        ChamberCapture::Rtsps { url, options } => Err(CliError::Message(format!(
            "RTSPS at {url} did not decode to a frame ({options})"
        ))),
    }
}

fn write_frame_output(output: &Path, frame: &Frame, transport: &str) -> Result<(), CliError> {
    let png = encode_rgba_png(frame)?;
    std::fs::write(output, &png)?;
    println!(
        "wrote {} ({} bytes, {}x{} PNG, transport={transport})",
        output.display(),
        png.len(),
        frame.width,
        frame.height
    );
    Ok(())
}

/// Pure-Rust valid RGBA PNG encoder (zlib stored blocks + IEEE CRC-32 + Adler-32).
fn encode_rgba_png(frame: &Frame) -> Result<Vec<u8>, CliError> {
    let w = frame.width as usize;
    let h = frame.height as usize;
    let expected = w
        .checked_mul(h)
        .and_then(|px| px.checked_mul(4))
        .ok_or_else(|| CliError::Message("image dimensions overflow".into()))?;
    if frame.width == 0 || frame.height == 0 || frame.rgba.len() != expected {
        return Err(CliError::Message(format!(
            "invalid RGBA frame {}x{} (len={})",
            frame.width,
            frame.height,
            frame.rgba.len()
        )));
    }

    let row_bytes = w * 4;
    let mut raw = Vec::with_capacity(h * (1 + row_bytes));
    for y in 0..h {
        raw.push(0u8); // filter type 0 (None)
        let start = y * row_bytes;
        raw.extend_from_slice(&frame.rgba[start..start + row_bytes]);
    }

    // Zlib stream with uncompressed DEFLATE stored blocks (max 65535 bytes each).
    const MAX_BLOCK: usize = 65_535;
    let blocks = raw.len().div_ceil(MAX_BLOCK).max(1);
    let mut zlib = Vec::with_capacity(2 + raw.len() + blocks * 5 + 4);
    zlib.push(0x78); // CMF: deflate, 32K window
    zlib.push(0x01); // FLG: no dict, check bits (0x7801 % 31 == 0)
    let mut offset = 0usize;
    while offset < raw.len() {
        let len = (raw.len() - offset).min(MAX_BLOCK);
        let is_final = offset + len >= raw.len();
        zlib.push(u8::from(is_final));
        let len_u16 = len as u16;
        zlib.extend_from_slice(&len_u16.to_le_bytes());
        zlib.extend_from_slice(&(!len_u16).to_le_bytes());
        zlib.extend_from_slice(&raw[offset..offset + len]);
        offset += len;
    }
    zlib.extend_from_slice(&adler32(&raw).to_be_bytes());

    let mut out = Vec::with_capacity(8 + 25 + 12 + zlib.len() + 12);
    out.extend_from_slice(&[137, 80, 78, 71, 13, 10, 26, 10]);

    let mut ihdr = [0u8; 13];
    ihdr[0..4].copy_from_slice(&frame.width.to_be_bytes());
    ihdr[4..8].copy_from_slice(&frame.height.to_be_bytes());
    ihdr[8] = 8; // bit depth
    ihdr[9] = 6; // RGBA
    ihdr[10] = 0; // compression
    ihdr[11] = 0; // filter
    ihdr[12] = 0; // interlace
    write_png_chunk(&mut out, b"IHDR", &ihdr);
    write_png_chunk(&mut out, b"IDAT", &zlib);
    write_png_chunk(&mut out, b"IEND", &[]);
    Ok(out)
}

fn write_png_chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(kind);
    out.extend_from_slice(data);
    let crc = crc32_two(kind, data);
    out.extend_from_slice(&crc.to_be_bytes());
}

fn adler32(data: &[u8]) -> u32 {
    const MOD: u32 = 65_521;
    let mut a = 1u32;
    let mut b = 0u32;
    for &byte in data {
        a = (a + u32::from(byte)) % MOD;
        b = (b + a) % MOD;
    }
    (b << 16) | a
}

fn crc32_two(head: &[u8], body: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in head.iter().chain(body.iter()) {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            if (crc & 1) != 0 {
                crc = (crc >> 1) ^ 0xEDB8_8320;
            } else {
                crc >>= 1;
            }
        }
    }
    !crc
}

// ---------------------------------------------------------------------------
// Parsing & misc helpers
// ---------------------------------------------------------------------------

fn load_or_pack_print_3mf(path: &Path) -> Result<Vec<u8>, CliError> {
    let is_3mf = path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("3mf"));
    if is_3mf {
        Ok(std::fs::read(path)?)
    } else {
        let gcode = std::fs::read_to_string(path)?;
        pack_gcode_3mf(&gcode).map_err(|err| CliError::Message(err.to_string()))
    }
}

fn parse_ams_mapping(raw: Option<&str>) -> Result<Vec<i32>, CliError> {
    let Some(raw) = raw.filter(|s| !s.trim().is_empty()) else {
        return Ok(Vec::new());
    };
    raw.split(',')
        .map(|p| {
            p.trim()
                .parse::<i32>()
                .map_err(|_| CliError::Message(format!("invalid AMS mapping '{p}'")))
        })
        .collect()
}

fn parse_ams_mapping2(raw: Option<&str>) -> Result<Vec<cloud_print::AmsSlotPair>, CliError> {
    let Some(raw) = raw.filter(|s| !s.trim().is_empty()) else {
        return Ok(Vec::new());
    };
    raw.split(',')
        .map(|item| {
            let item = item.trim();
            let (a, s) = item.split_once(':').ok_or_else(|| {
                CliError::Message(format!(
                    "invalid ams_mapping2 entry '{item}' (expected <ams_id>:<slot_id>)"
                ))
            })?;
            let ams_id = a.trim().parse::<i32>().map_err(|_| {
                CliError::Message(format!("invalid ams_id in ams_mapping2 '{item}'"))
            })?;
            let slot_id = s.trim().parse::<i32>().map_err(|_| {
                CliError::Message(format!("invalid slot_id in ams_mapping2 '{item}'"))
            })?;
            Ok(cloud_print::AmsSlotPair { ams_id, slot_id })
        })
        .collect()
}

fn parse_nozzle_mapping(raw: Option<&str>) -> Result<Vec<i32>, CliError> {
    let Some(raw) = raw.filter(|s| !s.trim().is_empty()) else {
        return Ok(Vec::new());
    };
    raw.split(',')
        .map(|p| {
            p.trim()
                .parse::<i32>()
                .map_err(|_| CliError::Message(format!("invalid nozzle mapping '{p}'")))
        })
        .collect()
}

fn parse_transport_policy(raw: &str) -> Result<cloud_print::PrintTransportPolicy, CliError> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "lan_only" | "lan" => Ok(cloud_print::PrintTransportPolicy::LanOnly),
        "try_lan_first" | "auto" => Ok(cloud_print::PrintTransportPolicy::TryLanFirst),
        "cloud_only" | "cloud" => Ok(cloud_print::PrintTransportPolicy::CloudOnly),
        other => Err(CliError::Message(format!(
            "unknown transport policy '{other}' (try_lan_first|lan_only|cloud_only)"
        ))),
    }
}

fn effective_presets_version(version: Option<&str>) -> &str {
    version
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(elysian_protocol::SLICER_CLIENT_VERSION)
}

fn parse_object_ids(raw: &str) -> Result<Vec<u32>, CliError> {
    raw.split(',')
        .filter(|p| !p.trim().is_empty())
        .map(|p| {
            p.trim()
                .parse::<u32>()
                .map_err(|_| CliError::Message(format!("invalid object id '{p}'")))
        })
        .collect()
}

fn persist_api_tokens(dir: &Path, previous: &CloudSession, api: &CloudApi) -> Result<(), CliError> {
    if api.access_token == previous.access_token && api.refresh_token == previous.refresh_token {
        return Ok(());
    }
    let mut session = previous.clone();
    session.access_token = api.access_token.clone();
    session.refresh_token = api.refresh_token.clone();
    save_cloud_session(dir, &session).map_err(|err| CliError::Message(err.to_string()))
}

fn lan_backend(host: String, code: String, serial: String) -> Result<LanBackend, CliError> {
    let creds = load_from_dir(default_config_dir()).unwrap_or_default();
    Ok(LanBackend::new(host, code)
        .with_serial(serial)
        .with_credentials(creds))
}

fn block_on<T>(
    fut: impl std::future::Future<Output = Result<T, elysian_device::DeviceError>>,
) -> Result<T, CliError> {
    tokio::runtime::Runtime::new()?
        .block_on(fut)
        .map_err(|err| CliError::Message(err.to_string()))
}

// ---------------------------------------------------------------------------
// Unit tests for CLI parsing, helpers, PNG encoding, and Wave 2 slice parity
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_legacy_slice_and_new_slicer_parity_flags() {
        // Legacy invocation still works identically
        let legacy = Cli::try_parse_from(["elysian-cli", "slice", "cube.stl", "-o", "out.gcode"])
            .expect("legacy slice");
        match legacy.command {
            Commands::Slice {
                output,
                by_object,
                adaptive_layer_height,
                export_gcode_3mf,
                stats,
                ..
            } => {
                assert_eq!(output, Some(PathBuf::from("out.gcode")));
                assert!(!by_object);
                assert!(!adaptive_layer_height);
                assert!(export_gcode_3mf.is_none());
                assert!(!stats);
            }
            _ => panic!("expected Slice"),
        }

        // New parallel Rust Slic3r parity flags
        let parity = Cli::try_parse_from([
            "elysian-cli",
            "slice",
            "model.3mf",
            "--by-object",
            "--adaptive-layer-height",
            "--adaptive-quality",
            "0.25",
            "--adaptive-smooth",
            "3.0",
            "--export-gcode-3mf",
            "out.gcode.3mf",
            "--stats",
        ])
        .expect("parity slice");
        match parity.command {
            Commands::Slice {
                output,
                by_object,
                adaptive_layer_height,
                adaptive_quality,
                adaptive_smooth,
                export_gcode_3mf,
                stats,
                ..
            } => {
                assert!(output.is_none());
                assert!(by_object);
                assert!(adaptive_layer_height);
                assert!((adaptive_quality - 0.25).abs() < 1e-9);
                assert!((adaptive_smooth - 3.0).abs() < 1e-9);
                assert_eq!(export_gcode_3mf, Some(PathBuf::from("out.gcode.3mf")));
                assert!(stats);
            }
            _ => panic!("expected Slice"),
        }
    }

    fn parse_slice(extra: &[&str]) -> Result<Option<SliceRequest>, clap::Error> {
        let args = ["elysian-cli", "slice", "cube.stl", "-o", "out.gcode"];
        let cli = Cli::try_parse_from(args.iter().chain(extra))?;
        match cli.command {
            Commands::Slice { cuda, .. } => Ok(cuda),
            _ => panic!("expected Slice"),
        }
    }

    #[test]
    fn parses_cuda_kernel_selection() {
        use elysian_gpu::CudaKernel;
        assert_eq!(parse_slice(&[]).unwrap(), None);
        assert_eq!(
            parse_slice(&["--cuda"]).unwrap(),
            Some(SliceRequest::Cuda(CudaKernel::Simt))
        );
        assert_eq!(
            parse_slice(&["--cuda=simt"]).unwrap(),
            Some(SliceRequest::Cuda(CudaKernel::Simt))
        );
        assert_eq!(
            parse_slice(&["--cuda=tile"]).unwrap(),
            Some(SliceRequest::Cuda(CudaKernel::Tile))
        );
        let bogus = parse_slice(&["--cuda=bogus"]).unwrap_err().to_string();
        assert!(
            bogus.contains("unknown --cuda kernel 'bogus' (expected simt or tile)"),
            "{bogus}"
        );
    }

    #[test]
    fn cuda_conflicts_with_cpu_and_gpu() {
        for other in ["--cpu", "--gpu"] {
            for order in [["--cuda", other], [other, "--cuda"]] {
                let err = parse_slice(&order).unwrap_err();
                assert_eq!(
                    err.kind(),
                    clap::error::ErrorKind::ArgumentConflict,
                    "{order:?}"
                );
            }
            let err = parse_slice(&["--cuda=tile", other]).unwrap_err();
            assert_eq!(err.kind(), clap::error::ErrorKind::ArgumentConflict);
        }
    }

    #[test]
    fn bare_cuda_does_not_swallow_the_next_argument() {
        let cli = Cli::try_parse_from([
            "elysian-cli",
            "slice",
            "--cuda",
            "cube.stl",
            "-o",
            "o.gcode",
        ])
        .expect("bare --cuda before input");
        match cli.command {
            Commands::Slice { input, cuda, .. } => {
                assert_eq!(input, PathBuf::from("cube.stl"));
                assert!(cuda.is_some());
            }
            _ => panic!("expected Slice"),
        }
    }

    #[cfg(not(feature = "cuda"))]
    #[test]
    fn cuda_request_without_feature_fails_before_slicing() {
        let model = elysian_model::Model::from_mesh("cube", elysian_geom::TriangleMesh::cube(10.0));
        for by_object in [false, true] {
            for adaptive_layer_height in [false, true] {
                let err = slice_file_with_options(
                    &model,
                    &SliceSettings::default(),
                    SliceCliOpts {
                        request: SliceRequest::Cuda(elysian_gpu::CudaKernel::Tile),
                        plate: 1,
                        by_object,
                        adaptive_layer_height,
                        adaptive_quality: 0.5,
                        adaptive_smooth: 5.0,
                        want_stats: false,
                    },
                )
                .expect_err("no cuda feature");
                assert_eq!(
                    err.to_string(),
                    format!(
                        "CUDA Tile required (--cuda) but unavailable: {}",
                        elysian_gpu::CudaError::NotBuilt
                    )
                );
            }
        }
    }

    #[test]
    fn parses_device_telemetry_and_session_subcommands() {
        let cli = Cli::try_parse_from(["elysian-cli", "device", "h2c", "--timeout", "15"])
            .expect("device h2c");
        assert!(matches!(
            cli.command,
            Commands::Device {
                command: DeviceCommand::H2c { timeout: 15, .. }
            }
        ));

        let cli = Cli::try_parse_from([
            "elysian-cli",
            "device",
            "status",
            "--host",
            "192.168.1.10",
            "--code",
            "12345678",
        ])
        .expect("legacy device status");
        assert!(matches!(
            cli.command,
            Commands::Device {
                command: DeviceCommand::Status { .. }
            }
        ));

        let cli = Cli::try_parse_from(["elysian-cli", "device", "cloud-status"])
            .expect("device cloud-status");
        assert!(matches!(
            cli.command,
            Commands::Device {
                command: DeviceCommand::CloudStatus { .. }
            }
        ));

        let cli = Cli::try_parse_from([
            "elysian-cli",
            "device",
            "session",
            "--duration",
            "12",
            "--count",
            "5",
            "--verbose",
        ])
        .expect("device session");
        match cli.command {
            Commands::Device {
                command:
                    DeviceCommand::Session {
                        duration,
                        count,
                        verbose,
                        ..
                    },
            } => {
                assert_eq!(duration, Some(12));
                assert_eq!(count, Some(5));
                assert!(verbose);
            }
            _ => panic!("expected Device::Session"),
        }
    }

    #[test]
    fn parses_device_files_subcommands() {
        let ab = Cli::try_parse_from(["elysian-cli", "device", "files", "ability"])
            .expect("files ability");
        assert!(matches!(
            ab.command,
            Commands::Device {
                command: DeviceCommand::Files {
                    action: FilesAction::Ability,
                    ..
                }
            }
        ));

        let list = Cli::try_parse_from([
            "elysian-cli",
            "device",
            "files",
            "--host",
            "192.168.1.165",
            "list",
            "--kind",
            "timelapse",
            "--storage",
            "udisk",
        ])
        .expect("files list");
        match list.command {
            Commands::Device {
                command:
                    DeviceCommand::Files {
                        host,
                        action: FilesAction::List { kind, storage },
                        ..
                    },
            } => {
                assert_eq!(host, "192.168.1.165");
                assert_eq!(kind, "timelapse");
                assert_eq!(storage, "udisk");
            }
            _ => panic!("expected Files::List"),
        }

        let dl = Cli::try_parse_from([
            "elysian-cli",
            "device",
            "files",
            "download",
            "/media/usb0/test.3mf",
            "-o",
            "local.3mf",
        ])
        .expect("files download");
        assert!(matches!(
            dl.command,
            Commands::Device {
                command: DeviceCommand::Files {
                    action: FilesAction::Download { .. },
                    ..
                }
            }
        ));

        let del = Cli::try_parse_from([
            "elysian-cli",
            "device",
            "files",
            "delete",
            "--storage",
            "udisk",
            "/media/usb0/old.3mf",
        ])
        .expect("files delete");
        assert!(matches!(
            del.command,
            Commands::Device {
                command: DeviceCommand::Files {
                    action: FilesAction::Delete { .. },
                    ..
                }
            }
        ));

        let prev =
            Cli::try_parse_from(["elysian-cli", "device", "files", "preview", "-o", "bed.jpg"])
                .expect("files preview");
        assert!(matches!(
            prev.command,
            Commands::Device {
                command: DeviceCommand::Files {
                    action: FilesAction::Preview { .. },
                    ..
                }
            }
        ));
    }

    #[test]
    fn parses_camera_hms_ota_cloud_rest_and_account_subcommands() {
        let cam = Cli::try_parse_from(["elysian-cli", "device", "camera", "--output", "cam.png"])
            .expect("device camera");
        assert!(matches!(
            cam.command,
            Commands::Device {
                command: DeviceCommand::Camera {
                    cloud: false,
                    pure_cloud: false,
                    relay_only: false,
                    lan: false,
                    frames: 1,
                    ..
                }
            }
        ));

        let cam_pure = Cli::try_parse_from([
            "elysian-cli",
            "device",
            "camera",
            "--pure-cloud",
            "--frames",
            "60",
            "--output",
            "pure.png",
        ])
        .expect("device camera --pure-cloud");
        assert!(matches!(
            cam_pure.command,
            Commands::Device {
                command: DeviceCommand::Camera {
                    pure_cloud: true,
                    relay_only: false,
                    frames: 60,
                    ..
                }
            }
        ));

        let cam_relay = Cli::try_parse_from([
            "elysian-cli",
            "device",
            "camera",
            "--relay-only",
            "--frames",
            "30",
        ])
        .expect("device camera --relay-only");
        assert!(matches!(
            cam_relay.command,
            Commands::Device {
                command: DeviceCommand::Camera {
                    relay_only: true,
                    frames: 30,
                    ..
                }
            }
        ));

        let hms_cmd = Cli::try_parse_from([
            "elysian-cli",
            "device",
            "hms",
            "--serial",
            "31B00A000000001",
            "--decode",
            "0704-2200-0002-0025",
        ])
        .expect("device hms");
        assert!(matches!(
            hms_cmd.command,
            Commands::Device {
                command: DeviceCommand::Hms {
                    decode: Some(_),
                    ..
                }
            }
        ));

        let ota = Cli::try_parse_from(["elysian-cli", "device", "ota", "--include-beta"])
            .expect("device ota");
        assert!(matches!(
            ota.command,
            Commands::Device {
                command: DeviceCommand::Ota {
                    include_beta: true,
                    ..
                }
            }
        ));

        let fil = Cli::try_parse_from(["elysian-cli", "device", "filaments", "--config"])
            .expect("device filaments");
        assert!(matches!(
            fil.command,
            Commands::Device {
                command: DeviceCommand::Filaments { config: true, .. }
            }
        ));

        let pre = Cli::try_parse_from([
            "elysian-cli",
            "device",
            "presets",
            "--version",
            "02.08.02.61",
        ])
        .expect("device presets");
        assert!(matches!(
            pre.command,
            Commands::Device {
                command: DeviceCommand::Presets {
                    version: Some(_),
                    ..
                }
            }
        ));
        assert_eq!(
            effective_presets_version(None),
            elysian_protocol::SLICER_CLIENT_VERSION
        );
        assert_eq!(
            effective_presets_version(Some("  ")),
            elysian_protocol::SLICER_CLIENT_VERSION
        );
        assert_eq!(
            effective_presets_version(Some("02.09.02.00")),
            "02.09.02.00"
        );

        let tasks = Cli::try_parse_from([
            "elysian-cli",
            "device",
            "tasks",
            "--limit",
            "10",
            "--offset",
            "5",
        ])
        .expect("device tasks");
        assert!(matches!(
            tasks.command,
            Commands::Device {
                command: DeviceCommand::Tasks {
                    limit: 10,
                    offset: 5,
                    ..
                }
            }
        ));

        let ren = Cli::try_parse_from([
            "elysian-cli",
            "device",
            "rename",
            "--serial",
            "31B1",
            "--name",
            "Workshop H2C",
        ])
        .expect("device rename");
        assert!(matches!(
            ren.command,
            Commands::Device {
                command: DeviceCommand::Rename { .. }
            }
        ));

        let bd = Cli::try_parse_from([
            "elysian-cli",
            "device",
            "bind-detect",
            "--host",
            "192.168.1.165",
        ])
        .expect("device bind-detect");
        assert!(matches!(
            bd.command,
            Commands::Device {
                command: DeviceCommand::BindDetect { .. }
            }
        ));

        let lo = Cli::try_parse_from(["elysian-cli", "device", "logout", "--local-only"])
            .expect("device logout");
        assert!(matches!(
            lo.command,
            Commands::Device {
                command: DeviceCommand::Logout { local_only: true }
            }
        ));
    }

    #[test]
    fn parses_sdcard_print_and_cloud_print_with_dry_run_options() {
        let sd = Cli::try_parse_from([
            "elysian-cli",
            "device",
            "sdcard-print",
            "/media/usb0/cache/test.gcode.3mf",
            "--ams-mapping2",
            "0:0,255:0",
            "--nozzle-mapping",
            "0,1",
            "--bed-type",
            "textured_plate",
            "--dry-run",
        ])
        .expect("device sdcard-print");
        match sd.command {
            Commands::Device {
                command:
                    DeviceCommand::SdcardPrint {
                        dst_file,
                        ams_mapping2,
                        nozzle_mapping,
                        bed_type,
                        dry_run,
                        ..
                    },
            } => {
                assert_eq!(dst_file, "/media/usb0/cache/test.gcode.3mf");
                assert_eq!(ams_mapping2.as_deref(), Some("0:0,255:0"));
                assert_eq!(nozzle_mapping.as_deref(), Some("0,1"));
                assert_eq!(bed_type, "textured_plate");
                assert!(dry_run);
            }
            _ => panic!("expected SdcardPrint"),
        }

        let cp = Cli::try_parse_from([
            "elysian-cli",
            "device",
            "cloud-print",
            "plate.gcode.3mf",
            "--policy",
            "cloud_only",
            "--ams-mapping2",
            "1:2",
            "--nozzle-mapping",
            "0,1",
            "--bed-type",
            "cool_plate",
            "--dry-run",
        ])
        .expect("device cloud-print");
        match cp.command {
            Commands::Device {
                command:
                    DeviceCommand::CloudPrint {
                        policy,
                        ams_mapping2,
                        nozzle_mapping,
                        bed_type,
                        dry_run,
                        ..
                    },
            } => {
                assert_eq!(policy, "cloud_only");
                assert_eq!(ams_mapping2.as_deref(), Some("1:2"));
                assert_eq!(nozzle_mapping.as_deref(), Some("0,1"));
                assert_eq!(bed_type, "cool_plate");
                assert!(dry_run);
            }
            _ => panic!("expected CloudPrint"),
        }
    }

    #[test]
    fn parses_mapping_helpers_and_transport_policy() {
        let pairs = parse_ams_mapping2(Some("0:0, 255:0, 1:3")).unwrap();
        assert_eq!(
            pairs,
            vec![
                cloud_print::AmsSlotPair {
                    ams_id: 0,
                    slot_id: 0
                },
                cloud_print::AmsSlotPair::EXTERNAL,
                cloud_print::AmsSlotPair {
                    ams_id: 1,
                    slot_id: 3
                },
            ]
        );
        assert!(parse_ams_mapping2(Some("bad")).is_err());

        assert_eq!(parse_nozzle_mapping(Some("0,1")).unwrap(), vec![0, 1]);
        assert!(parse_nozzle_mapping(Some("x")).is_err());

        assert_eq!(
            parse_transport_policy("lan_only").unwrap(),
            cloud_print::PrintTransportPolicy::LanOnly
        );
        assert_eq!(
            parse_transport_policy("try_lan_first").unwrap(),
            cloud_print::PrintTransportPolicy::TryLanFirst
        );
        assert_eq!(
            parse_transport_policy("cloud_only").unwrap(),
            cloud_print::PrintTransportPolicy::CloudOnly
        );
        assert!(parse_transport_policy("invalid").is_err());
    }

    #[test]
    fn encodes_valid_rgba_png_frame() {
        let frame = Frame {
            width: 2,
            height: 2,
            rgba: vec![
                255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 255, 255,
            ],
        };
        let png = encode_rgba_png(&frame).expect("encode png");
        assert_eq!(&png[0..8], &[137, 80, 78, 71, 13, 10, 26, 10]);
        assert_eq!(&png[12..16], b"IHDR");
        assert_eq!(u32::from_be_bytes([png[16], png[17], png[18], png[19]]), 2);
        assert_eq!(u32::from_be_bytes([png[20], png[21], png[22], png[23]]), 2);
        assert!(png.windows(4).any(|w| w == b"IDAT"));
        assert_eq!(&png[png.len() - 8..png.len() - 4], b"IEND");
    }

    #[test]
    fn slice_with_by_object_adaptive_and_stats_produces_gcode_and_toolpath() {
        let mesh = elysian_geom::TriangleMesh::cube(10.0);
        let model = elysian_model::Model::from_mesh("cube", mesh);
        let settings = SliceSettings::default();
        let (gcode, tp) = slice_file_with_options(
            &model,
            &settings,
            SliceCliOpts {
                request: SliceRequest::Cpu,
                plate: 1,
                by_object: true,
                adaptive_layer_height: true,
                adaptive_quality: 0.5,
                adaptive_smooth: 5.0,
                want_stats: true,
            },
        )
        .expect("slice by_object + adaptive + stats");
        assert!(gcode.contains("; CHANGE_LAYER"));
        let tp = tp.expect("toolpath stats");
        assert!(tp.summary.move_count > 0);
        assert!(tp.summary.filament_mm > 0.0);
        assert!(!tp.extruder_usage.is_empty());

        let pkg = pack_gcode_3mf(&gcode).expect("pack gcode.3mf");
        assert!(pkg.len() > 200);
    }
}
