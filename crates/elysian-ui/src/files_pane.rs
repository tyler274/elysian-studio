//! Printer File Browser & Timelapse Pane (`:6000` LAN `BambuTunnelLocal` + remote TUTK `0x3001` status).

use std::collections::HashMap;
use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::time::Duration;

use iced::widget::{button, column, container, image, progress_bar, row, text, text_input, Space};
use iced::{Alignment, Background, Border, Color, ContentFit, Element, Fill, Task};

use elysian_device::MachineState;
use elysian_protocol::cloud_print::{start_sdcard_print, CloudPrintParams};
use elysian_protocol::tunnel6000::{
    fun2_supports_internal_model_read, infer_storage_from_path, is_internal_model_path, FileEntry,
    MediaAbility, TlsTunnel6000Client, Tunnel6000Error, LAN_TUNNEL_PORT, PRINTER_PREVIEW_MEM_PATH,
};
use elysian_protocol::{
    default_config_dir, jpeg_to_frame, load_from_dir, tutk_download_file, tutk_list_files,
    tutk_request_media_ability, CameraCreds, CloudApi, LanBackend,
};

use crate::theme;

/// Active category tab inside the Printer File Browser.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FileCategory {
    #[default]
    Models,
    Timelapses,
}

impl FileCategory {
    pub fn label(self) -> &'static str {
        match self {
            Self::Models => "Models",
            Self::Timelapses => "Timelapses",
        }
    }

    pub fn wire_type(self) -> &'static str {
        match self {
            Self::Models => "model",
            Self::Timelapses => "timelapse",
        }
    }
}

/// Active file transport indicator.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FileTransport {
    #[default]
    Idle,
    LanTunnel6000,
    TutkRemoteFallback,
    Demo,
}

impl FileTransport {
    pub fn badge(self) -> &'static str {
        match self {
            Self::Idle => "Idle",
            Self::LanTunnel6000 => "LAN :6000 TLS",
            Self::TutkRemoteFallback => "Remote TUTK 0x3001",
            Self::Demo => "LAN :6000 (Demo)",
        }
    }
}

/// Decoded RGBA image stored in UI state for thumbnails and `mem:/26` bed preview.
#[derive(Debug, Clone)]
pub struct PreviewImage {
    pub handle: image::Handle,
    pub width: u32,
    pub height: u32,
    pub bytes: usize,
    pub label: String,
}

/// Read-only connection context passed into `FilesPaneState::update`.
#[derive(Debug, Clone)]
pub struct FilesContext {
    pub host: String,
    pub access_code: String,
    pub serial: String,
    pub has_bearer: bool,
    pub fun2_hex: String,
    pub supports_internal_read: bool,
    pub has_cfg: bool,
    pub supports_liveview_preview: bool,
    pub camera_live: bool,
    pub firmware: String,
    pub lan_ip: String,
}

impl FilesContext {
    pub fn from_parts(
        host: &str,
        access_code: &str,
        serial: &str,
        has_bearer: bool,
        camera_live: bool,
        machine: &MachineState,
    ) -> Self {
        Self {
            host: host.to_string(),
            access_code: access_code.to_string(),
            serial: serial.to_string(),
            has_bearer,
            fun2_hex: machine.fun2_hex.clone(),
            supports_internal_read: machine.supports_model_internal_storage(),
            has_cfg: machine.cfg != 0,
            supports_liveview_preview: machine.supports_liveview_preview(),
            camera_live,
            firmware: machine.ota_version.clone(),
            lan_ip: machine.lan_ip.clone(),
        }
    }

    pub fn lan_ready(&self) -> bool {
        !self.host.trim().is_empty() && !self.access_code.trim().is_empty()
    }

    pub fn cloud_tutk_ready(&self) -> bool {
        self.has_bearer && !self.serial.trim().is_empty()
    }

    pub fn lan_hint(&self) -> Option<Ipv4Addr> {
        self.host
            .trim()
            .parse::<Ipv4Addr>()
            .ok()
            .or_else(|| self.lan_ip.trim().parse::<Ipv4Addr>().ok())
    }
}

/// Messages handled by [`FilesPaneState`].
#[derive(Debug, Clone)]
pub enum FilesPaneMsg {
    SelectCategory(FileCategory),
    SelectStorage(String),
    SearchChanged(String),
    SelectFile(usize),
    RefreshAbility,
    AbilityLoaded(Result<(MediaAbility, FileTransport), String>),
    RefreshFiles,
    FilesLoaded(Result<(FileCategory, String, Vec<FileEntry>, FileTransport), String>),
    FetchThumbnail(String),
    ThumbnailLoaded {
        path: String,
        result: Result<PreviewImage, String>,
    },
    DownloadFile(String),
    DownloadDestinationChosen {
        remote_path: String,
        dest: Option<PathBuf>,
    },
    DownloadFinished(Result<(String, PathBuf, usize, FileTransport), String>),
    PickDownloadFolder,
    DownloadFolderChosen(Option<PathBuf>),
    RequestDelete(String),
    ConfirmDelete,
    CancelDelete,
    DeleteFinished(Result<String, String>),
    RequestPrint(String),
    ConfirmPrint,
    CancelPrint,
    PrintFinished(Result<String, String>),
    FetchBedPreview,
    BedPreviewLoaded(Result<(PreviewImage, FileTransport), String>),
}

/// Self-contained Iced state for the Device → Files & Timelapses pane.
#[derive(Debug, Clone)]
pub struct FilesPaneState {
    pub category: FileCategory,
    pub storage: String,
    pub ability: MediaAbility,
    pub transport: FileTransport,
    pub models: Vec<FileEntry>,
    pub timelapses: Vec<FileEntry>,
    pub search: String,
    pub selected_path: Option<String>,
    pub thumbnails: HashMap<String, PreviewImage>,
    pub bed_preview: Option<PreviewImage>,
    pub busy: bool,
    pub status: String,
    pub internal_read_notice: Option<String>,
    /// Active download filename + destination while transferring.
    pub downloading: Option<(String, PathBuf)>,
    /// Most recent completed download summary (`"<file> -> <path>"`).
    pub last_download: Option<String>,
    /// Default directory for save-file dialog (starts at `~/Downloads`).
    pub download_folder: PathBuf,
    /// Safety guard: must be explicitly confirmed before `FILE_DEL` is sent.
    pub pending_delete: Option<String>,
    /// Safety guard: must be explicitly confirmed before `start_sdcard_print` is sent.
    pub pending_print: Option<String>,
    pub demo_mode: bool,
}

impl Default for FilesPaneState {
    fn default() -> Self {
        Self::new()
    }
}

impl FilesPaneState {
    pub fn new() -> Self {
        Self {
            category: FileCategory::Models,
            storage: "emmc".into(),
            ability: MediaAbility {
                api_version: 3,
                storage: vec!["emmc".into(), "udisk".into(), "sdcard".into()],
                upload_storage: vec!["emmc".into(), "udisk".into()],
                allow_internal_model_download: None,
            },
            transport: FileTransport::Idle,
            models: Vec::new(),
            timelapses: Vec::new(),
            search: String::new(),
            selected_path: None,
            thumbnails: HashMap::new(),
            bed_preview: None,
            busy: false,
            status: "Opening Files & Timelapses (LAN :6000 or remote TUTK 0x3001)…".into(),
            internal_read_notice: None,
            downloading: None,
            last_download: None,
            download_folder: download_dir(),
            pending_delete: None,
            pending_print: None,
            demo_mode: false,
        }
    }

    /// Clear cached file listings & previews when switching to another printer.
    pub fn clear_for_printer_switch(&mut self) {
        self.models.clear();
        self.timelapses.clear();
        self.thumbnails.clear();
        self.bed_preview = None;
        self.selected_path = None;
        self.internal_read_notice = None;
        self.downloading = None;
        self.pending_delete = None;
        self.pending_print = None;
        self.transport = FileTransport::Idle;
        self.busy = false;
        self.status = "Printer switched — refreshing files…".into();
    }

    /// Deterministic seeded H2C file-browser state for headless UX verification screenshots.
    pub fn seeded_h2c_demo() -> Self {
        let models = vec![
            FileEntry {
                name: "benchy_dual_h2c.gcode.3mf".into(),
                path: "/userdata/model/history/benchy_dual_h2c.gcode.3mf".into(),
                size: 4_820_112,
                time: 1_765_091_200,
                date: "2026-12-07 14:22".into(),
                storage: "emmc".into(),
            },
            FileEntry {
                name: "vortex_calibration_tower.gcode.3mf".into(),
                path: "/userdata/model/history/vortex_calibration_tower.gcode.3mf".into(),
                size: 2_318_540,
                time: 1_765_040_000,
                date: "2026-12-06 19:05".into(),
                storage: "emmc".into(),
            },
            FileEntry {
                name: "ams_riser_plate1.gcode.3mf".into(),
                path: "/userdata/model/history/ams_riser_plate1.gcode.3mf".into(),
                size: 11_640_928,
                time: 1_764_950_000,
                date: "2026-12-05 21:14".into(),
                storage: "emmc".into(),
            },
            FileEntry {
                name: "gearbox_housing_pa_cf.gcode.3mf".into(),
                path: "/mnt/udisk/gearbox_housing_pa_cf.gcode.3mf".into(),
                size: 7_910_400,
                time: 1_764_890_000,
                date: "2026-12-04 11:48".into(),
                storage: "udisk".into(),
            },
        ];
        let timelapses = vec![
            FileEntry {
                name: "timelapse_2026-12-07_benchy.mp4".into(),
                path: "/mnt/udisk/timelapse/timelapse_2026-12-07_benchy.mp4".into(),
                size: 28_441_900,
                time: 1_765_092_000,
                date: "2026-12-07 15:10".into(),
                storage: "udisk".into(),
            },
            FileEntry {
                name: "timelapse_2026-12-05_riser.mp4".into(),
                path: "/mnt/udisk/timelapse/timelapse_2026-12-05_riser.mp4".into(),
                size: 64_120_320,
                time: 1_764_960_000,
                date: "2026-12-05 23:45".into(),
                storage: "udisk".into(),
            },
        ];
        let bed_preview = Some(synthetic_bed_preview_image());
        Self {
            category: FileCategory::Models,
            storage: "emmc".into(),
            ability: MediaAbility {
                api_version: 3,
                storage: vec!["emmc".into(), "udisk".into(), "sdcard".into()],
                upload_storage: vec!["emmc".into(), "udisk".into()],
                allow_internal_model_download: Some(false),
            },
            transport: FileTransport::Demo,
            selected_path: Some(models[0].path.clone()),
            models,
            timelapses,
            search: String::new(),
            thumbnails: HashMap::new(),
            bed_preview,
            busy: false,
            status: "Connected via LAN :6000 · 4 models, 2 timelapses · mem:/26 bed preview ready."
                .into(),
            internal_read_notice: Some(
                "H2C firmware reports fun2 bit 17 = 0: /userdata/model/ SUB_FILE thumbnail reads are gated off; listing, mem:/26 bed preview, and USB/SD downloads remain available."
                    .into(),
            ),
            downloading: None,
            last_download: None,
            download_folder: download_dir(),
            pending_delete: None,
            pending_print: None,
            demo_mode: true,
        }
    }

    pub fn active_entries(&self) -> &[FileEntry] {
        match self.category {
            FileCategory::Models => &self.models,
            FileCategory::Timelapses => &self.timelapses,
        }
    }

    /// Filter active category entries by search query and path-inferred storage (`emmc`/`udisk`/`sdcard`).
    pub fn filtered_entries(&self) -> Vec<(usize, &FileEntry)> {
        let q = self.search.trim().to_ascii_lowercase();
        let st = self.storage.trim();
        self.active_entries()
            .iter()
            .enumerate()
            .filter(|(_, entry)| {
                let actual_storage = infer_storage_from_path(&entry.path, &entry.storage);
                let storage_ok = st.is_empty()
                    || st.eq_ignore_ascii_case("all")
                    || actual_storage.is_empty()
                    || actual_storage.eq_ignore_ascii_case(st);
                if !storage_ok {
                    return false;
                }
                if q.is_empty() {
                    return true;
                }
                entry.name.to_ascii_lowercase().contains(&q)
                    || entry.path.to_ascii_lowercase().contains(&q)
                    || entry.date.to_ascii_lowercase().contains(&q)
            })
            .collect()
    }

    pub fn available_storages(&self) -> Vec<String> {
        let mut out = vec!["all".to_string()];
        for s in &self.ability.storage {
            if !out.iter().any(|x| x.eq_ignore_ascii_case(s)) {
                out.push(s.clone());
            }
        }
        for s in &self.ability.upload_storage {
            if !out.iter().any(|x| x.eq_ignore_ascii_case(s)) {
                out.push(s.clone());
            }
        }
        if out.len() == 1 {
            out.extend(["emmc".into(), "udisk".into(), "sdcard".into()]);
        }
        out
    }

    pub fn selected_entry(&self) -> Option<&FileEntry> {
        let target = self.selected_path.as_deref()?;
        self.active_entries()
            .iter()
            .find(|e| e.path == target || e.name == target)
    }

    pub fn update(&mut self, msg: FilesPaneMsg, ctx: &FilesContext) -> Task<FilesPaneMsg> {
        match msg {
            FilesPaneMsg::SelectCategory(cat) => {
                self.category = cat;
                self.pending_delete = None;
                self.pending_print = None;
                self.selected_path = self.filtered_entries().first().map(|(_, e)| e.path.clone());
                if !self.demo_mode
                    && (ctx.lan_ready() || ctx.cloud_tutk_ready())
                    && self.active_entries().is_empty()
                {
                    return self.spawn_list_files(ctx.clone());
                }
                Task::none()
            }
            FilesPaneMsg::SelectStorage(storage) => {
                self.storage = storage;
                self.pending_delete = None;
                self.pending_print = None;
                self.selected_path = self.filtered_entries().first().map(|(_, e)| e.path.clone());
                if !self.demo_mode && (ctx.lan_ready() || ctx.cloud_tutk_ready()) {
                    return self.spawn_list_files(ctx.clone());
                }
                Task::none()
            }
            FilesPaneMsg::SearchChanged(q) => {
                self.search = q;
                Task::none()
            }
            FilesPaneMsg::SelectFile(idx) => {
                if let Some(entry) = self.active_entries().get(idx) {
                    self.selected_path = Some(entry.path.clone());
                    self.pending_delete = None;
                    self.pending_print = None;
                }
                Task::none()
            }
            FilesPaneMsg::RefreshAbility => {
                if self.demo_mode {
                    self.status = "Demo mode: eMMC, USB Disk, SD Card capabilities loaded.".into();
                    return Task::none();
                }
                if !ctx.lan_ready() && !ctx.cloud_tutk_ready() {
                    self.transport = FileTransport::Idle;
                    self.status =
                        "Need LAN IP + access code (:6000) or Cloud login + serial (TUTK 0x3001)."
                            .into();
                    return Task::none();
                }
                self.busy = true;
                let use_lan = ctx.lan_ready();
                self.status = if use_lan {
                    "Querying :6000 REQUEST_MEDIA_ABILITY…".into()
                } else {
                    "Querying remote TUTK 0x3001 REQUEST_MEDIA_ABILITY…".into()
                };
                let ctx_owned = ctx.clone();
                Task::perform(
                    async move {
                        tokio::task::spawn_blocking(move || {
                            if ctx_owned.lan_ready() {
                                match connect_6000(
                                    &ctx_owned.host,
                                    &ctx_owned.access_code,
                                    &ctx_owned.serial,
                                )
                                .and_then(|mut client| {
                                    client.media_ability().map_err(|e| e.to_string())
                                }) {
                                    Ok(ab) => return Ok((ab, FileTransport::LanTunnel6000)),
                                    Err(lan_err) if !ctx_owned.cloud_tutk_ready() => {
                                        return Err(lan_err)
                                    }
                                    Err(_) => {}
                                }
                            }
                            let creds = mint_tutk_creds(&ctx_owned)?;
                            let ab = tutk_request_media_ability(
                                &creds,
                                ctx_owned.lan_hint(),
                                Duration::from_secs(15),
                            )
                            .map_err(|e| e.to_string())?;
                            Ok((ab, FileTransport::TutkRemoteFallback))
                        })
                        .await
                        .map_err(|e| format!("worker join: {e}"))?
                    },
                    FilesPaneMsg::AbilityLoaded,
                )
            }
            FilesPaneMsg::AbilityLoaded(res) => {
                self.busy = false;
                match res {
                    Ok((ab, transport)) => {
                        self.transport = transport;
                        if let Some(first) = ab.storage.first() {
                            if !ab.has_storage(&self.storage) && self.storage != "all" {
                                self.storage = first.clone();
                            }
                        }
                        self.status = format!(
                            "Media ability v{} ({}): storage [{}]",
                            ab.api_version,
                            transport.badge(),
                            ab.storage.join(", ")
                        );
                        self.ability = ab;
                    }
                    Err(err) => {
                        self.status = format!("Media ability failed: {err}");
                    }
                }
                Task::none()
            }
            FilesPaneMsg::RefreshFiles => {
                if self.demo_mode {
                    self.status = format!(
                        "Demo: {} models, {} timelapses loaded.",
                        self.models.len(),
                        self.timelapses.len()
                    );
                    return Task::none();
                }
                if !ctx.lan_ready() && !ctx.cloud_tutk_ready() {
                    self.transport = FileTransport::Idle;
                    self.status =
                        "Need LAN IP + access code (:6000) or Cloud login + serial (TUTK 0x3001)."
                            .into();
                    return Task::none();
                }
                self.spawn_list_files(ctx.clone())
            }
            FilesPaneMsg::FilesLoaded(res) => {
                self.busy = false;
                match res {
                    Ok((cat, storage, mut entries, transport)) => {
                        for e in &mut entries {
                            e.storage = infer_storage_from_path(&e.path, &e.storage);
                        }
                        self.transport = transport;
                        let count = entries.len();
                        match cat {
                            FileCategory::Models => self.models = entries,
                            FileCategory::Timelapses => self.timelapses = entries,
                        }
                        self.selected_path =
                            self.filtered_entries().first().map(|(_, e)| e.path.clone());
                        if !ctx.supports_internal_read && !ctx.fun2_hex.is_empty() {
                            self.internal_read_notice = Some(
                                "This firmware has fun2 bit 17 = 0: /userdata/model/ SUB_FILE reads are unsupported; USB/SD files and mem:/26 bed preview work normally."
                                    .into(),
                            );
                        }
                        self.status = format!(
                            "Listed {count} {} via {} ({})",
                            cat.label().to_ascii_lowercase(),
                            transport.badge(),
                            if storage.is_empty() { "all" } else { &storage }
                        );
                    }
                    Err(err) => {
                        self.status = format!("File list failed: {err}");
                    }
                }
                Task::none()
            }
            FilesPaneMsg::FetchThumbnail(path) => {
                if !ctx.fun2_hex.is_empty()
                    && !fun2_supports_internal_model_read(&ctx.fun2_hex)
                    && is_internal_model_path(&path)
                {
                    let notice = "Skipped SUB_FILE thumbnail: firmware fun2 bit 17 = 0 blocks /userdata/model/ internal reads (use Bed Preview mem:/26 or USB/SD storage).";
                    self.internal_read_notice = Some(notice.into());
                    self.status = notice.into();
                    return Task::none();
                }
                if self.demo_mode {
                    self.status =
                        "Demo mode: H2C /userdata/model/ thumbnail skipped (fun2 bit 17 = 0)."
                            .into();
                    return Task::none();
                }
                if !ctx.lan_ready() {
                    self.status = "Need LAN IP + access code for :6000 SUB_FILE.".into();
                    return Task::none();
                }
                self.busy = true;
                self.status = format!("Fetching thumbnail for {path}…");
                let host = ctx.host.clone();
                let code = ctx.access_code.clone();
                let serial = ctx.serial.clone();
                let storage = if self.storage == "all" {
                    String::new()
                } else {
                    self.storage.clone()
                };
                let fun2 = if ctx.fun2_hex.is_empty() {
                    None
                } else {
                    Some(ctx.fun2_hex.clone())
                };
                let target_path = path.clone();
                Task::perform(
                    async move {
                        let result = tokio::task::spawn_blocking(move || {
                            let mut client = connect_6000(&host, &code, &serial)?;
                            let thumb_query = format!("{target_path}#Metadata/plate_1.png");
                            let entries = client
                                .sub_file(&[thumb_query.as_str()], &storage, false, fun2.as_deref())
                                .map_err(|e| match e {
                                    Tunnel6000Error::InternalModelReadUnsupported => {
                                        "Internal model thumbnail read unsupported by firmware (fun2 bit 17 = 0).".into()
                                    }
                                    other => other.to_string(),
                                })?;
                            let first = entries
                                .into_iter()
                                .find(|e| !e.data.is_empty())
                                .ok_or_else(|| "No thumbnail member returned by printer.".to_string())?;
                            decode_preview_image(&first.data, &target_path)
                        })
                        .await
                        .map_err(|e| format!("worker join: {e}"))
                        .and_then(|r| r);
                        FilesPaneMsg::ThumbnailLoaded { path, result }
                    },
                    |m| m,
                )
            }
            FilesPaneMsg::ThumbnailLoaded { path, result } => {
                self.busy = false;
                match result {
                    Ok(img) => {
                        self.status = format!(
                            "Loaded thumbnail {}×{} ({} B)",
                            img.width, img.height, img.bytes
                        );
                        self.thumbnails.insert(path, img);
                    }
                    Err(err) => {
                        if err.contains("fun2 bit 17") {
                            self.internal_read_notice = Some(err.clone());
                        }
                        self.status = format!("Thumbnail unavailable: {err}");
                    }
                }
                Task::none()
            }
            FilesPaneMsg::PickDownloadFolder => {
                let start = self.download_folder.clone();
                Task::perform(
                    async move {
                        let mut dlg = rfd::AsyncFileDialog::new();
                        if start.is_dir() {
                            dlg = dlg.set_directory(&start);
                        }
                        dlg.pick_folder().await.map(|f| f.path().to_path_buf())
                    },
                    FilesPaneMsg::DownloadFolderChosen,
                )
            }
            FilesPaneMsg::DownloadFolderChosen(dir) => {
                if let Some(d) = dir {
                    self.status = format!("Download folder set to {}", d.display());
                    self.download_folder = d;
                }
                Task::none()
            }
            FilesPaneMsg::DownloadFile(path) => {
                if self.demo_mode {
                    self.status =
                        format!("Demo mode: would prompt save dialog and download {path}.");
                    return Task::none();
                }
                if !ctx.lan_ready() && !ctx.cloud_tutk_ready() {
                    self.status =
                        "Need LAN IP + access code (:6000) or Cloud login + serial (TUTK 0x3001) to download."
                            .into();
                    return Task::none();
                }
                let fname = path
                    .rsplit('/')
                    .next()
                    .filter(|s| !s.is_empty())
                    .unwrap_or("printer_file.bin")
                    .to_string();
                let start_dir = self.download_folder.clone();
                self.status = format!("Choose save location for {fname}…");
                Task::perform(
                    async move {
                        let mut dlg = rfd::AsyncFileDialog::new().set_file_name(&fname);
                        if start_dir.is_dir() {
                            dlg = dlg.set_directory(&start_dir);
                        }
                        let dest = dlg.save_file().await.map(|f| f.path().to_path_buf());
                        FilesPaneMsg::DownloadDestinationChosen {
                            remote_path: path,
                            dest,
                        }
                    },
                    |m| m,
                )
            }
            FilesPaneMsg::DownloadDestinationChosen { remote_path, dest } => {
                let Some(dest_path) = dest else {
                    self.status = "Download cancelled.".into();
                    return Task::none();
                };
                if let Some(parent) = dest_path.parent() {
                    if !parent.as_os_str().is_empty() {
                        self.download_folder = parent.to_path_buf();
                    }
                }
                let fname = remote_path
                    .rsplit('/')
                    .next()
                    .filter(|s| !s.is_empty())
                    .unwrap_or("printer_file.bin")
                    .to_string();
                self.busy = true;
                self.downloading = Some((fname.clone(), dest_path.clone()));
                self.status = format!(
                    "Downloading {} → {} via {}…",
                    fname,
                    dest_path.display(),
                    if ctx.lan_ready() {
                        "LAN :6000"
                    } else {
                        "TUTK 0x3001"
                    }
                );
                let ctx_owned = ctx.clone();
                Task::perform(
                    async move {
                        tokio::task::spawn_blocking(move || {
                            let (data, transport) = if ctx_owned.lan_ready() {
                                match connect_6000(
                                    &ctx_owned.host,
                                    &ctx_owned.access_code,
                                    &ctx_owned.serial,
                                )
                                .and_then(|mut client| {
                                    client
                                        .file_download(&remote_path, None, None)
                                        .map_err(|e| e.to_string())
                                }) {
                                    Ok(out) => (out.data, FileTransport::LanTunnel6000),
                                    Err(lan_err) if !ctx_owned.cloud_tutk_ready() => {
                                        return Err(lan_err);
                                    }
                                    Err(_) => {
                                        let creds = mint_tutk_creds(&ctx_owned)?;
                                        let out = tutk_download_file(
                                            &creds,
                                            ctx_owned.lan_hint(),
                                            &remote_path,
                                            Duration::from_secs(60),
                                        )
                                        .map_err(|e| e.to_string())?;
                                        (out.data, FileTransport::TutkRemoteFallback)
                                    }
                                }
                            } else {
                                let creds = mint_tutk_creds(&ctx_owned)?;
                                let out = tutk_download_file(
                                    &creds,
                                    ctx_owned.lan_hint(),
                                    &remote_path,
                                    Duration::from_secs(60),
                                )
                                .map_err(|e| e.to_string())?;
                                (out.data, FileTransport::TutkRemoteFallback)
                            };
                            if let Some(parent) = dest_path.parent() {
                                if !parent.as_os_str().is_empty() {
                                    std::fs::create_dir_all(parent)
                                        .map_err(|e| format!("create dir: {e}"))?;
                                }
                            }
                            let len = data.len();
                            std::fs::write(&dest_path, &data)
                                .map_err(|e| format!("write {}: {e}", dest_path.display()))?;
                            Ok((fname, dest_path, len, transport))
                        })
                        .await
                        .map_err(|e| format!("worker join: {e}"))?
                    },
                    FilesPaneMsg::DownloadFinished,
                )
            }
            FilesPaneMsg::DownloadFinished(res) => {
                self.busy = false;
                self.downloading = None;
                match res {
                    Ok((fname, dest, len, transport)) => {
                        self.transport = transport;
                        let summary = format!(
                            "Saved {} ({}) → {} [{}]",
                            fname,
                            format_bytes(len as u64),
                            dest.display(),
                            transport.badge()
                        );
                        self.last_download = Some(summary.clone());
                        self.status = summary;
                    }
                    Err(err) => {
                        self.status = format!("Download failed: {err}");
                    }
                }
                Task::none()
            }
            FilesPaneMsg::RequestDelete(path) => {
                self.pending_print = None;
                self.pending_delete = Some(path);
                Task::none()
            }
            FilesPaneMsg::CancelDelete => {
                self.pending_delete = None;
                Task::none()
            }
            FilesPaneMsg::ConfirmDelete => {
                let Some(path) = self.pending_delete.take() else {
                    return Task::none();
                };
                if self.demo_mode {
                    self.models.retain(|e| e.path != path);
                    self.timelapses.retain(|e| e.path != path);
                    self.status = format!("Demo mode: removed {path} from local list.");
                    return Task::none();
                }
                if !ctx.lan_ready() {
                    self.status = "Need LAN IP + access code for :6000 FILE_DEL.".into();
                    return Task::none();
                }
                self.busy = true;
                self.status = format!("Deleting {path}…");
                let host = ctx.host.clone();
                let code = ctx.access_code.clone();
                let serial = ctx.serial.clone();
                let storage = if self.storage == "all" {
                    String::new()
                } else {
                    self.storage.clone()
                };
                Task::perform(
                    async move {
                        tokio::task::spawn_blocking(move || {
                            let mut client = connect_6000(&host, &code, &serial)?;
                            client
                                .file_delete(&[path.as_str()], &storage)
                                .map_err(|e| e.to_string())?;
                            Ok(format!("Deleted {path}"))
                        })
                        .await
                        .map_err(|e| format!("worker join: {e}"))?
                    },
                    FilesPaneMsg::DeleteFinished,
                )
            }
            FilesPaneMsg::DeleteFinished(res) => {
                self.busy = false;
                match res {
                    Ok(msg) => {
                        self.status = msg;
                        if !self.demo_mode && (ctx.lan_ready() || ctx.cloud_tutk_ready()) {
                            return self.spawn_list_files(ctx.clone());
                        }
                    }
                    Err(err) => {
                        self.status = format!("Delete failed: {err}");
                    }
                }
                Task::none()
            }
            FilesPaneMsg::RequestPrint(path) => {
                self.pending_delete = None;
                self.pending_print = Some(path);
                Task::none()
            }
            FilesPaneMsg::CancelPrint => {
                self.pending_print = None;
                Task::none()
            }
            FilesPaneMsg::ConfirmPrint => {
                let Some(path) = self.pending_print.take() else {
                    return Task::none();
                };
                if self.demo_mode {
                    self.status = format!(
                        "Demo mode: print confirmation received for {path} (no hardware command sent)."
                    );
                    return Task::none();
                }
                if !ctx.lan_ready() {
                    self.status =
                        "Need LAN IP + access code to start on-device print (start_sdcard_print)."
                            .into();
                    return Task::none();
                }
                self.busy = true;
                self.status = format!("Starting on-device print {path}…");
                let host = ctx.host.clone();
                let code = ctx.access_code.clone();
                let serial = ctx.serial.clone();
                Task::perform(
                    async move {
                        let creds = load_from_dir(default_config_dir()).unwrap_or_default();
                        let lan = LanBackend::new(host, code)
                            .with_serial(serial.clone())
                            .with_credentials(creds);
                        let mut params = CloudPrintParams::default();
                        params.dev_id = serial;
                        params.project_name = path
                            .rsplit('/')
                            .next()
                            .unwrap_or(&path)
                            .to_string();
                        start_sdcard_print(&lan, &params, &path)
                            .await
                            .map_err(|e| e.to_string())?;
                        Ok(format!("Started print: {path}"))
                    },
                    FilesPaneMsg::PrintFinished,
                )
            }
            FilesPaneMsg::PrintFinished(res) => {
                self.busy = false;
                self.status = match res {
                    Ok(msg) => msg,
                    Err(err) => format!("Print start failed: {err}"),
                };
                Task::none()
            }
            FilesPaneMsg::FetchBedPreview => {
                if self.demo_mode {
                    self.bed_preview = Some(synthetic_bed_preview_image());
                    self.status = "Demo mode: refreshed mem:/26 bed preview photo.".into();
                    return Task::none();
                }
                // Bambu Studio MediaPlayCtrl::start_stream / update_preview_pic:
                // skip mem:/26 while live camera playback is active, and gate on print.cfg bit 42.
                if ctx.camera_live {
                    self.status =
                        "Stop live camera first — firmware pauses mem:/26 snapshots while liveview is active."
                            .into();
                    return Task::none();
                }
                if ctx.has_cfg && !ctx.supports_liveview_preview {
                    self.status =
                        "Printer does not advertise mem:/26 bed preview (print.cfg bit 42 = 0)."
                            .into();
                    return Task::none();
                }
                if !ctx.lan_ready() && !ctx.cloud_tutk_ready() {
                    self.status =
                        "Need LAN IP + access code (:6000) or Cloud login (TUTK 0x3001) to capture mem:/26."
                            .into();
                    return Task::none();
                }
                self.busy = true;
                self.status = if ctx.lan_ready() {
                    "Capturing mem:/26 bed preview photo via :6000 (t_av=0)…".into()
                } else {
                    "Capturing mem:/26 bed preview photo via remote TUTK 0x3001…".into()
                };
                let ctx_owned = ctx.clone();
                Task::perform(
                    async move {
                        tokio::task::spawn_blocking(move || {
                            if ctx_owned.lan_ready() {
                                match connect_6000_ft(
                                    &ctx_owned.host,
                                    &ctx_owned.access_code,
                                    &ctx_owned.serial,
                                )
                                .and_then(|mut client| {
                                    client
                                        .download_printer_preview()
                                        .map_err(|e| e.to_string())
                                }) {
                                    Ok(out) => {
                                        let img = decode_preview_image(
                                            &out,
                                            "Bed preview (mem:/26)",
                                        )?;
                                        return Ok((img, FileTransport::LanTunnel6000));
                                    }
                                    Err(lan_err) if !ctx_owned.cloud_tutk_ready() => {
                                        return Err(lan_err);
                                    }
                                    Err(_) => {}
                                }
                            }
                            let creds = mint_tutk_creds(&ctx_owned)?;
                            let out = tutk_download_file(
                                &creds,
                                ctx_owned.lan_hint(),
                                PRINTER_PREVIEW_MEM_PATH,
                                Duration::from_secs(20),
                            )
                            .map_err(|e| e.to_string())?;
                            let img =
                                decode_preview_image(&out.data, "Bed preview (mem:/26, TUTK)")?;
                            Ok((img, FileTransport::TutkRemoteFallback))
                        })
                        .await
                        .map_err(|e| format!("worker join: {e}"))?
                    },
                    FilesPaneMsg::BedPreviewLoaded,
                )
            }
            FilesPaneMsg::BedPreviewLoaded(res) => {
                self.busy = false;
                match res {
                    Ok((img, transport)) => {
                        self.transport = transport;
                        self.status = format!(
                            "Captured mem:/26 bed preview ({}×{}, {}) via {}",
                            img.width,
                            img.height,
                            format_bytes(img.bytes as u64),
                            transport.badge()
                        );
                        self.bed_preview = Some(img);
                    }
                    Err(err) => {
                        self.status = format!("Bed preview (mem:/26) failed: {err}");
                    }
                }
                Task::none()
            }
        }
    }

    fn spawn_list_files(&mut self, ctx: FilesContext) -> Task<FilesPaneMsg> {
        self.busy = true;
        let cat = self.category;
        let storage = if self.storage == "all" {
            String::new()
        } else {
            self.storage.clone()
        };
        let via = if ctx.lan_ready() {
            "LAN :6000"
        } else {
            "remote TUTK 0x3001"
        };
        self.status = format!(
            "Listing {} on {} via {via}…",
            cat.label().to_ascii_lowercase(),
            if storage.is_empty() { "all" } else { &storage }
        );
        Task::perform(
            async move {
                tokio::task::spawn_blocking(move || {
                    if ctx.lan_ready() {
                        match connect_6000(&ctx.host, &ctx.access_code, &ctx.serial).and_then(
                            |mut client| {
                                client
                                    .list_info(cat.wire_type(), &storage)
                                    .map_err(|e| e.to_string())
                            },
                        ) {
                            Ok(entries) => {
                                return Ok((cat, storage, entries, FileTransport::LanTunnel6000));
                            }
                            Err(lan_err) if !ctx.cloud_tutk_ready() => return Err(lan_err),
                            Err(_) => {}
                        }
                    }
                    let creds = mint_tutk_creds(&ctx)?;
                    let entries = tutk_list_files(
                        &creds,
                        ctx.lan_hint(),
                        cat.wire_type(),
                        &storage,
                        Duration::from_secs(20),
                    )
                    .map_err(|e| e.to_string())?;
                    Ok((cat, storage, entries, FileTransport::TutkRemoteFallback))
                })
                .await
                .map_err(|e| format!("worker join: {e}"))?
            },
            FilesPaneMsg::FilesLoaded,
        )
    }

    pub fn view<'a>(&'a self, machine: &'a MachineState) -> Element<'a, FilesPaneMsg> {
        let mut storage_row = row![text("Storage:").size(12).color(theme::TEXT_MUTED)]
            .spacing(6)
            .align_y(Alignment::Center);
        for st in self.available_storages() {
            let active = self.storage.eq_ignore_ascii_case(&st);
            let label = storage_display_label(&st);
            storage_row = storage_row.push(
                button(text(label).size(12))
                    .padding([4, 10])
                    .style(move |_, status| theme::notebook_tab(active, theme::PREPARE, status))
                    .on_press(FilesPaneMsg::SelectStorage(st)),
            );
        }

        let cat_row = row![
            cat_btn(self.category == FileCategory::Models, FileCategory::Models),
            cat_btn(
                self.category == FileCategory::Timelapses,
                FileCategory::Timelapses
            ),
            Space::new().width(8),
            text_input("Filter files…", &self.search)
                .on_input(FilesPaneMsg::SearchChanged)
                .width(200)
                .style(theme::field),
            Space::new().width(Fill),
            pill(self.transport.badge(), transport_color(self.transport)),
            quiet_btn("Folder…").on_press(FilesPaneMsg::PickDownloadFolder),
            quiet_btn("Ability").on_press(FilesPaneMsg::RefreshAbility),
            quiet_btn("Refresh").on_press(FilesPaneMsg::RefreshFiles),
            button(text("Bed Preview (mem:/26)").size(12))
                .padding([4, 10])
                .style(|_, s| theme::slice_plate(s))
                .on_press(FilesPaneMsg::FetchBedPreview),
        ]
        .spacing(6)
        .align_y(Alignment::Center)
        .wrap();

        let mut top = column![cat_row, storage_row.wrap()].spacing(8);

        if let Some((fname, dest)) = &self.downloading {
            top = top.push(
                container(
                    column![
                        text(format!("Downloading {fname} → {}", dest.display()))
                            .size(11)
                            .color(theme::PREVIEW),
                        progress_bar(0.0..=100.0, 50.0).girth(5),
                    ]
                    .spacing(4),
                )
                .padding([6, 10])
                .width(Fill)
                .style(|_| theme::chip()),
            );
        } else if let Some(last) = &self.last_download {
            top = top.push(
                container(text(last.as_str()).size(11).color(theme::PREPARE))
                    .padding([5, 10])
                    .width(Fill)
                    .style(|_| theme::chip()),
            );
        }

        if let Some(notice) = &self.internal_read_notice {
            top = top.push(
                container(
                    text(notice.as_str())
                        .size(11)
                        .color(theme::PLATE_ORANGE),
                )
                .padding([6, 10])
                .width(Fill)
                .style(|_| container::Style {
                    background: Some(Background::Color(Color::from_rgba(1.0, 0.54, 0.10, 0.12))),
                    border: Border {
                        color: theme::PLATE_ORANGE,
                        width: 1.0,
                        radius: 4.0.into(),
                    },
                    ..container::Style::default()
                }),
            );
        } else if !machine.fun2_hex.is_empty() && !machine.supports_model_internal_storage() {
            top = top.push(
                container(
                    text("Note: printer fun2 bit 17 = 0 — internal /userdata/model/ thumbnails are blocked by firmware; USB/SD files and mem:/26 bed preview work.")
                        .size(11)
                        .color(theme::PLATE_ORANGE),
                )
                .padding([6, 10])
                .width(Fill)
                .style(|_| theme::chip()),
            );
        }

        // Safety confirmation banners
        if let Some(path) = &self.pending_print {
            top = top.push(confirm_banner(
                &format!("Start printing on-device file '{path}'?"),
                "Confirm Print",
                theme::PREPARE,
                FilesPaneMsg::ConfirmPrint,
                FilesPaneMsg::CancelPrint,
            ));
        }
        if let Some(path) = &self.pending_delete {
            top = top.push(confirm_banner(
                &format!("Permanently delete '{path}' from printer storage?"),
                "Confirm Delete",
                Color::from_rgb8(0xC3, 0x42, 0x3F),
                FilesPaneMsg::ConfirmDelete,
                FilesPaneMsg::CancelDelete,
            ));
        }

        // File list (left)
        let filtered = self.filtered_entries();
        let mut list_col = column![].spacing(6);
        if filtered.is_empty() {
            list_col = list_col.push(
                text(if self.busy {
                    "Loading files from printer…"
                } else {
                    "No matching files in this storage view."
                })
                .size(12)
                .color(theme::TEXT_MUTED),
            );
        }
        for (orig_idx, entry) in filtered {
            let selected = self.selected_path.as_deref() == Some(entry.path.as_str());
            let entry_path = entry.path.clone();
            let dl_path = entry.path.clone();
            let thumb_path = entry.path.clone();
            let print_path = entry.path.clone();
            let del_path = entry.path.clone();
            let is_model = self.category == FileCategory::Models;
            let mut actions = row![
                quiet_btn("Thumb").on_press(FilesPaneMsg::FetchThumbnail(thumb_path)),
                quiet_btn("Download").on_press(FilesPaneMsg::DownloadFile(dl_path)),
            ]
            .spacing(4);
            if is_model {
                actions = actions.push(
                    button(text("Print").size(11))
                        .padding([3, 8])
                        .style(|_, s| theme::slice_plate(s))
                        .on_press(FilesPaneMsg::RequestPrint(print_path)),
                );
            }
            actions = actions.push(
                quiet_btn(text("Delete").size(11).color(Color::from_rgb8(0xE0, 0x6C, 0x69)))
                    .on_press(FilesPaneMsg::RequestDelete(del_path)),
            );

            let inferred_storage = infer_storage_from_path(&entry.path, &entry.storage);
            let card_body = row![
                button(
                    column![
                        text(&entry.name).size(13),
                        text(format!(
                            "{} · {} · {}",
                            storage_display_label(&inferred_storage),
                            format_bytes(entry.size),
                            if entry.date.is_empty() { "—" } else { &entry.date }
                        ))
                        .size(11)
                        .color(theme::TEXT_MUTED),
                        text(entry_path).size(10).color(theme::TEXT_MUTED),
                    ]
                    .spacing(2)
                    .width(Fill),
                )
                .width(Fill)
                .padding([4, 6])
                .style(|_, s| theme::dropdown_item(s))
                .on_press(FilesPaneMsg::SelectFile(orig_idx)),
                actions.align_y(Alignment::Center),
            ]
            .spacing(8)
            .align_y(Alignment::Center);

            list_col = list_col.push(
                container(card_body)
                    .padding(8)
                    .width(Fill)
                    .style(move |_| {
                        let p = theme::tokens();
                        container::Style {
                            background: Some(Background::Color(p.inactive)),
                            border: Border {
                                color: if selected { p.prepare } else { p.card_border },
                                width: if selected { 1.5 } else { 1.0 },
                                radius: 4.0.into(),
                            },
                            ..container::Style::default()
                        }
                    }),
            );
        }

        let files_card = container(
            column![
                row![
                    text(format!(
                        "{} ({})",
                        self.category.label(),
                        self.active_entries().len()
                    ))
                    .size(theme::TITLE_SIZE),
                    Space::new().width(Fill),
                    text(self.status.as_str())
                        .size(11)
                        .color(theme::TEXT_MUTED),
                ]
                .align_y(Alignment::Center),
                list_col,
            ]
            .spacing(8),
        )
        .padding(12)
        .width(Fill)
        .style(|_| theme::card());

        // Right column: Selected file thumbnail + mem:/26 Bed Preview
        let selected_thumb: Element<'_, FilesPaneMsg> = if let Some(entry) = self.selected_entry() {
            if let Some(img) = self.thumbnails.get(&entry.path) {
                column![
                    text(&entry.name).size(12),
                    image(img.handle.clone())
                        .width(Fill)
                        .height(170)
                        .content_fit(ContentFit::Contain),
                    text(format!("{}×{} · {}", img.width, img.height, format_bytes(img.bytes as u64)))
                        .size(11)
                        .color(theme::TEXT_MUTED),
                ]
                .spacing(6)
                .into()
            } else {
                column![
                    text(&entry.name).size(12),
                    text(format!(
                        "Size: {} · Storage: {}",
                        format_bytes(entry.size),
                        storage_display_label(&entry.storage)
                    ))
                    .size(11)
                    .color(theme::TEXT_MUTED),
                    text("No thumbnail loaded yet (click Thumb to request SUB_FILE).")
                        .size(11)
                        .color(theme::TEXT_MUTED),
                ]
                .spacing(4)
                .into()
            }
        } else {
            text("Select a file to inspect details or fetch its thumbnail.")
                .size(12)
                .color(theme::TEXT_MUTED)
                .into()
        };

        let bed_preview_body: Element<'_, FilesPaneMsg> = if let Some(img) = &self.bed_preview {
            column![
                image(img.handle.clone())
                    .width(Fill)
                    .height(210)
                    .content_fit(ContentFit::Contain),
                text(format!(
                    "{} · {}×{} ({})",
                    img.label,
                    img.width,
                    img.height,
                    format_bytes(img.bytes as u64)
                ))
                .size(11)
                .color(theme::TEXT_MUTED),
            ]
            .spacing(6)
            .into()
        } else {
            text("Click 'Bed Preview (mem:/26)' to fetch a live buildplate photo over :6000.")
                .size(12)
                .color(theme::TEXT_MUTED)
                .into()
        };

        let right_col = column![
            container(
                column![
                    text("Bed Preview (mem:/26)").size(theme::TITLE_SIZE),
                    container(bed_preview_body)
                        .padding(8)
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
                ]
                .spacing(8),
            )
            .padding(12)
            .width(Fill)
            .style(|_| theme::card()),
            container(
                column![
                    text("Selected File Preview").size(theme::TITLE_SIZE),
                    selected_thumb,
                ]
                .spacing(8),
            )
            .padding(12)
            .width(Fill)
            .style(|_| theme::card()),
        ]
        .spacing(10)
        .width(360);

        column![top, row![files_card, right_col].spacing(12)]
            .spacing(10)
            .width(Fill)
            .into()
    }
}

fn mint_tutk_creds(ctx: &FilesContext) -> Result<CameraCreds, String> {
    let dir = default_config_dir();
    let mut api = CloudApi::from_config_dir_auto_refresh(&dir).map_err(|e| e.to_string())?;
    let fw = (!ctx.firmware.is_empty()).then_some(ctx.firmware.as_str());
    let mut creds = api
        .with_retry(|api| api.mint_camera_creds_with(&ctx.serial, fw))
        .map_err(|e| e.to_string())?;
    if creds.device.is_empty() {
        creds.device = ctx.serial.clone();
    }
    Ok(creds)
}

fn connect_6000(host: &str, code: &str, serial: &str) -> Result<TlsTunnel6000Client, String> {
    let serial_opt = (!serial.trim().is_empty()).then_some(serial.trim());
    TlsTunnel6000Client::connect_with_timeout(
        host.trim(),
        LAN_TUNNEL_PORT,
        code.trim(),
        serial_opt,
        Duration::from_secs(10),
    )
    .map_err(|e| e.to_string())
}

/// File-transfer `:6000` connection with `t_av = 0` (stock `ft_*` mode used for `mem:/26`).
fn connect_6000_ft(host: &str, code: &str, serial: &str) -> Result<TlsTunnel6000Client, String> {
    let serial_opt = (!serial.trim().is_empty()).then_some(serial.trim());
    TlsTunnel6000Client::connect_with_t_av(
        host.trim(),
        LAN_TUNNEL_PORT,
        code.trim(),
        serial_opt,
        Duration::from_secs(10),
        0,
    )
    .map_err(|e| e.to_string())
}

pub(crate) fn decode_preview_image(bytes: &[u8], label: &str) -> Result<PreviewImage, String> {
    if bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        let (width, height, rgba) = crate::decode_png(bytes)?;
        return Ok(PreviewImage {
            handle: image::Handle::from_rgba(width, height, rgba),
            width,
            height,
            bytes: bytes.len(),
            label: label.to_string(),
        });
    }
    let frame = jpeg_to_frame(bytes).map_err(|e| e.to_string())?;
    Ok(PreviewImage {
        handle: image::Handle::from_rgba(frame.width, frame.height, frame.rgba),
        width: frame.width,
        height: frame.height,
        bytes: bytes.len(),
        label: label.to_string(),
    })
}

fn download_dir() -> PathBuf {
    std::env::var_os("HOME")
        .map(|h| PathBuf::from(h).join("Downloads"))
        .unwrap_or_else(|| default_config_dir().join("downloads"))
}

pub fn storage_display_label(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "" | "all" => "All Storage".into(),
        "emmc" | "internal" => "eMMC".into(),
        "udisk" => "USB Disk".into(),
        "sdcard" => "SD Card".into(),
        other => other.to_string(),
    }
}

pub fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.0} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

fn transport_color(t: FileTransport) -> Color {
    match t {
        FileTransport::LanTunnel6000 | FileTransport::Demo => theme::PREPARE,
        FileTransport::TutkRemoteFallback => theme::PREVIEW,
        FileTransport::Idle => theme::TEXT_MUTED,
    }
}

fn cat_btn(active: bool, cat: FileCategory) -> Element<'static, FilesPaneMsg> {
    button(text(cat.label()).size(12))
        .padding([5, 12])
        .style(move |_, s| theme::notebook_tab(active, theme::PREPARE, s))
        .on_press(FilesPaneMsg::SelectCategory(cat))
        .into()
}

fn quiet_btn<'a>(content: impl Into<Element<'a, FilesPaneMsg>>) -> button::Button<'a, FilesPaneMsg> {
    button(content)
        .padding([4, 9])
        .style(|_, status| theme::quiet(status))
}

fn pill<'a>(label: &'a str, color: Color) -> Element<'a, FilesPaneMsg> {
    container(text(label).size(11).color(color))
        .padding([3, 8])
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

fn confirm_banner<'a>(
    prompt: &str,
    confirm_label: &'a str,
    accent: Color,
    on_confirm: FilesPaneMsg,
    on_cancel: FilesPaneMsg,
) -> Element<'a, FilesPaneMsg> {
    let prompt = prompt.to_string();
    container(
        row![
            text(prompt).size(12).color(theme::TEXT),
            Space::new().width(Fill),
            quiet_btn("Cancel").on_press(on_cancel),
            button(text(confirm_label).size(12).color(Color::WHITE))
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
                .on_press(on_confirm),
        ]
        .spacing(8)
        .align_y(Alignment::Center),
    )
    .padding([8, 12])
    .width(Fill)
    .style(move |_| container::Style {
        background: Some(Background::Color(Color { a: 0.16, ..accent })),
        border: Border {
            color: accent,
            width: 1.0,
            radius: 4.0.into(),
        },
        ..container::Style::default()
    })
    .into()
}

/// Crisp synthetic H2C buildplate preview RGBA image for deterministic headless UX screenshots.
fn synthetic_bed_preview_image() -> PreviewImage {
    let w = 320u32;
    let h = 180u32;
    let mut rgba = vec![0u8; (w * h * 4) as usize];
    for y in 0..h {
        for x in 0..w {
            let idx = ((y * w + x) * 4) as usize;
            // Subtle dark chamber perspective grid + buildplate silhouette
            let in_plate = x >= 44 && x <= 276 && y >= 28 && y <= 156;
            let grid = in_plate && ((x - 44) % 24 == 0 || (y - 28) % 24 == 0);
            let model_box = x >= 128 && x <= 192 && y >= 64 && y <= 120;
            let (r, g, b) = if model_box {
                (0x1A, 0x9B, 0x8A)
            } else if grid {
                (0x38, 0x42, 0x4C)
            } else if in_plate {
                (0x22, 0x26, 0x2C)
            } else {
                (0x11, 0x13, 0x17)
            };
            rgba[idx] = r;
            rgba[idx + 1] = g;
            rgba[idx + 2] = b;
            rgba[idx + 3] = 255;
        }
    }
    let bytes = rgba.len();
    PreviewImage {
        handle: image::Handle::from_rgba(w, h, rgba),
        width: w,
        height: h,
        bytes,
        label: "H2C Bed Preview (mem:/26)".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn files_filtering_by_category_storage_and_search() {
        let mut st = FilesPaneState::seeded_h2c_demo();
        assert_eq!(st.category, FileCategory::Models);
        assert_eq!(st.filtered_entries().len(), 3); // 3 on emmc

        st.storage = "all".into();
        assert_eq!(st.filtered_entries().len(), 4);

        st.search = "vortex".into();
        let hits = st.filtered_entries();
        assert_eq!(hits.len(), 1);
        assert!(hits[0].1.name.contains("vortex"));

        st.search.clear();
        st.category = FileCategory::Timelapses;
        assert_eq!(st.filtered_entries().len(), 2);
    }

    #[test]
    fn print_and_delete_require_explicit_confirmation_guard() {
        let mut st = FilesPaneState::seeded_h2c_demo();
        let ctx = FilesContext {
            host: String::new(),
            access_code: String::new(),
            serial: "31B000000000001".into(),
            has_bearer: false,
            fun2_hex: "2011FF".into(),
            supports_internal_read: false,
            has_cfg: true,
            supports_liveview_preview: true,
            camera_live: false,
            firmware: "01.03.00.00".into(),
            lan_ip: String::new(),
        };
        let initial_models = st.models.len();

        // RequestPrint only arms pending_print — never executes print directly
        let _ = st.update(
            FilesPaneMsg::RequestPrint("/userdata/model/history/benchy_dual_h2c.gcode.3mf".into()),
            &ctx,
        );
        assert!(st.pending_print.is_some());
        assert!(st.pending_delete.is_none());

        // Cancel clears guard
        let _ = st.update(FilesPaneMsg::CancelPrint, &ctx);
        assert!(st.pending_print.is_none());

        // RequestDelete arms guard without deleting
        let target = st.models[0].path.clone();
        let _ = st.update(FilesPaneMsg::RequestDelete(target.clone()), &ctx);
        assert_eq!(st.pending_delete.as_deref(), Some(target.as_str()));
        assert_eq!(st.models.len(), initial_models);

        let _ = st.update(FilesPaneMsg::CancelDelete, &ctx);
        assert!(st.pending_delete.is_none());
        assert_eq!(st.models.len(), initial_models);
    }

    #[test]
    fn fun2_bit17_zero_blocks_internal_sub_file_with_notice() {
        let mut st = FilesPaneState::new();
        let ctx = FilesContext {
            host: "192.168.1.20".into(),
            access_code: "12345678".into(),
            serial: "31B000000000001".into(),
            has_bearer: false,
            fun2_hex: "2011FF".into(), // H2C: bit 17 is 0
            supports_internal_read: false,
            has_cfg: true,
            supports_liveview_preview: true,
            camera_live: false,
            firmware: "01.03.00.00".into(),
            lan_ip: "192.168.1.20".into(),
        };
        let _ = st.update(
            FilesPaneMsg::FetchThumbnail("/userdata/model/history/test.gcode.3mf".into()),
            &ctx,
        );
        assert!(st
            .internal_read_notice
            .as_deref()
            .is_some_and(|n| n.contains("fun2 bit 17 = 0")));
        assert!(!st.busy);
    }

    #[test]
    fn path_inferred_storage_prevents_emmc_leaking_into_udisk_filter() {
        let mut st = FilesPaneState::new();
        st.models = vec![
            FileEntry {
                name: "internal.gcode.3mf".into(),
                path: "/userdata/model/internal.gcode.3mf".into(),
                size: 1024,
                time: 0,
                date: String::new(),
                // Firmware bug: stamps requested "udisk" even on /userdata/model/...
                storage: "udisk".into(),
            },
            FileEntry {
                name: "usb.gcode.3mf".into(),
                path: "/mnt/udisk/usb.gcode.3mf".into(),
                size: 2048,
                time: 0,
                date: String::new(),
                storage: "udisk".into(),
            },
        ];
        st.storage = "udisk".into();
        let udisk_hits = st.filtered_entries();
        assert_eq!(udisk_hits.len(), 1);
        assert_eq!(udisk_hits[0].1.name, "usb.gcode.3mf");

        st.storage = "emmc".into();
        let emmc_hits = st.filtered_entries();
        assert_eq!(emmc_hits.len(), 1);
        assert_eq!(emmc_hits[0].1.name, "internal.gcode.3mf");
    }

    #[test]
    fn storage_and_byte_formatting() {
        assert_eq!(storage_display_label("emmc"), "eMMC");
        assert_eq!(storage_display_label("udisk"), "USB Disk");
        assert_eq!(storage_display_label("sdcard"), "SD Card");
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(2048), "2 KB");
        assert_eq!(format_bytes(5 * 1024 * 1024), "5.0 MB");
    }

    #[test]
    fn mem26_bed_preview_guards_liveview_and_cfg_bit_42() {
        let mut st = FilesPaneState::new();
        let mut ctx = FilesContext {
            host: "192.168.1.20".into(),
            access_code: "12345678".into(),
            serial: "31B000000000001".into(),
            has_bearer: false,
            fun2_hex: "2011FF".into(),
            supports_internal_read: false,
            has_cfg: true,
            supports_liveview_preview: true,
            camera_live: true,
            firmware: "01.03.00.00".into(),
            lan_ip: "192.168.1.20".into(),
        };
        let _ = st.update(FilesPaneMsg::FetchBedPreview, &ctx);
        assert!(!st.busy);
        assert!(st.status.contains("live camera"));

        ctx.camera_live = false;
        ctx.supports_liveview_preview = false;
        let _ = st.update(FilesPaneMsg::FetchBedPreview, &ctx);
        assert!(!st.busy);
        assert!(st.status.contains("bit 42"));
    }
}
