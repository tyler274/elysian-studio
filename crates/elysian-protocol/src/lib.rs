#![forbid(unsafe_code)]

mod agora;
mod agora_ap;
pub mod bind;
mod camera;
mod cloud;
mod cloud_api;
pub mod cloud_print;
mod credentials;
mod extract;
mod extract_appcert;
mod extract_bootstrap;
mod extract_elf;
mod extract_live;
mod extract_unpack;
mod ftps;
pub mod hms;
mod https;
mod inventory;
mod lan_mqtt;
pub mod mqtt;
mod oauth;
pub mod oss_sign;
mod pack;
pub mod presets_sync;
mod rtsps;
mod session;
mod signing;
mod spools;
mod ssdp;
mod studio_import;
mod tls;
pub mod tunnel6000;
mod tutk;

use std::time::Duration;

use elysian_device::{AmsState, DeviceError, Frame, MachineState, PrintJob, PrinterBackend};
use thiserror::Error;

pub use agora::{
    agora_ap_hosts, agora_area_code, agora_rdt_ctrl_hello, agora_rdt_hello, app_id_from_token,
    encryption_config, encryption_salt, find_user_agora_sdk, on_encoded_video_frame,
    on_encoded_video_image_received, parse_agora_url, stream_agora_frames,
    stream_agora_frames_with_opts, AgoraJoin, ChannelMediaOptions, EncodedVideoFrameInfo,
    EncryptionConfig, RtcConnection, RtcEngineConfig, RtcSession, AREA_CODE_AS, AREA_CODE_CN,
    AREA_CODE_EU, AREA_CODE_GLOB, AREA_CODE_IN, AREA_CODE_JP, AREA_CODE_NA, AREA_CODE_US,
    CLIENT_ROLE_AUDIENCE, CLIENT_ROLE_BROADCASTER, ENCRYPTION_AES_128_GCM2,
    ENCRYPTION_AES_256_GCM2, RDT_MTYPE_CTRL, RDT_MTYPE_SETUP, RDT_MTYPE_VIDEO,
    RDT_PEER_TYPE_STUDIO, VIDEO_CODEC_H264, VIDEO_FRAME_TYPE_DELTA_FRAME,
};
pub use agora_ap::{decrypt_gcm2_packet, derive_gcm2_key, encode_rdt_frame, encrypt_gcm2_packet};
pub use camera::{
    agora_url, auth_packet, capture_chamber, describe_rtsps, jpeg_payload_len, jpeg_to_frame,
    probe_rtsps, read_jpeg_frame, rtsps_url, snapshot_jpeg, snapshot_rtsps_frame,
    stream_rtsps_frames, tutk_url, CameraFrameStats, CameraTransport, ChamberCapture, JpegStream,
    RtspsSession, LAN_CAMERA_PORT, LAN_RTSPS_PORT,
};
pub use cloud::{
    cloud_mqtt_host, cloud_mqtt_user, load_cloud_session, load_cloud_session_default,
    save_cloud_session, store_login_tokens, AuthSession, AuthStore, CloudBackend, CloudSession,
};
pub use cloud_api::{
    api_host, bind_path, build_device_region_body, build_minors_decisions_query,
    camera_serial_from_bind, camera_url_key, child_registration_key_path,
    cloud_error_is_rate_limited, cloud_http_error, device_region_path, http_user_id,
    iot_subtask_path, iot_user_id, jwt_iot_user_id, jwt_user_id, login_body, md5_hex,
    minors_decisions_path, minors_scene_codes_valid, model_mall_rating_inst_path,
    model_mall_rating_put_path, mw_user_preference_path, mw_user_recommend_path, oss_config_path,
    parse_bind_devices, parse_camera_creds, parse_camera_url_key, parse_login,
    parse_minors_decisions, parse_profile, parse_subtask_cover_info, parse_upload_ticket,
    profile_path, refresh_body, s3_config_path, slicer_device_id, slicer_http_headers, ticket_body,
    ticket_path, ttcode_after_post, ttcode_get_path, ttcode_path, ttcode_post_body,
    ttcode_should_retry_get, ttcode_should_retry_protocol, upload_ticket_body,
    user_project_detail_path, CameraCreds, CameraProto, CameraUrlKey, CloudApi, CloudApiError,
    CloudDevice, CloudProfile, DeviceRegionParams, LoginResult, MinorDecision,
    MinorsDecisionResult, SubtaskCoverInfo, UploadTicket, SLICER_AGENT_VERSION,
    SLICER_CLIENT_VERSION,
};
pub use credentials::{
    candidate_import_dirs, default_config_dir, device_cert_path, import_from_known_locations,
    load_device_cert, load_from_dir, save_device_cert, write_to_dir, CredentialError,
    DeviceCertCache, SlicerCredentials,
};
pub use extract::{
    extract_keys, extract_pems_from_bytes, extract_to_config_dir, find_all_stock_plugins,
    find_stock_plugin, ExtractKeysOpts, ExtractReport,
};
pub use ftps::{
    parse_ls_line, parse_pasv_port, parse_pasv_reply, stor as ftps_stor, FtpsEntry, LAN_FTPS_PORT,
};
pub use hms::{
    catalog_cache_path, describe_hms, fetch_catalog, load_cached_catalog, lookup_hms_intro,
    refresh_catalog, save_cached_catalog, strip_mqtt_verify_hms_json, try_filter_hms_code,
    HMS_CODE_MQTT_VERIFY_FAILED, HMS_HOST,
};
pub use https::redact_secret_headers;
pub use inventory::{
    initial_weight, length_from_weight, load_inventory, remain_percent, remaining_weight,
    save_inventory, spool_tare, weight_from_length, Inventory, InventoryFilament, InventorySpool,
    InventoryVendor,
};
pub use lan_mqtt::{
    is_cloud_broker_host, merge_push_status_json, report_error_code, report_needs_cert_install,
    report_rejected, tls_config_for_broker, MQTT_ERR_CERT_NOT_INSTALLED, MQTT_ERR_FILE_OR_SEQ,
    MQTT_ERR_VERIFY_FAILED,
};
pub use mqtt::{
    ams_change_filament, ams_filament_drying, app_cert_install, auto_stop_ams_dry, chamber_light,
    chamber_light2, gcode_line, get_version, hms_ignore, hms_resume, hms_stop,
    holder_nozzle_refresh, mqtt_report_rejected, next_sequence_id, nozzle_holder_ctrl,
    nozzle_info_confirm, parse_ams, parse_hms_items, parse_nozzle_rack, parse_ota_version,
    parse_printer_cert, parse_push_status, pause, print_speed, project_file, project_file_cloud,
    project_file_cloud_opts, project_file_with_ams, project_file_with_ams_opts, pushall,
    report_topic, request_topic, resume, set_bed_temp, set_fan, set_nozzle_temp, skip_objects,
    stop, ProjectFileOpts, AMS_DRY_MODE_OFF, AMS_DRY_MODE_ON_TIME, LAN_MQTT_PORT, LAN_MQTT_USER,
};
pub use oauth::{
    login_with_ticket, oauth_callback_url, oauth_login, open_default_browser, persist_login,
    sign_in_url, wait_for_oauth_callback, web_host, OAuthCallback, OAUTH_CALLBACK_PORT,
};
pub use pack::{
    build_model_settings_xml, build_slice_info_xml, generate_fallback_plate_png,
    makerworld_design_id_from_3mf, match_model_by_title, model_title_from_3dmodel, pack_config_3mf,
    pack_gcode_3mf, pack_sliced_3mf, plates_from_slice_info, read_3mf_entry, sanitize_remote_name,
    xml_metadata_value, CoverFileCandidate, LayerFilamentList, PackError, PlatePackInput,
    SliceFilamentInfo, SliceNozzleInfo, SliceObjectInfo, Sliced3mfInput,
};
pub use session::{
    FailbackAction, LanPriorityFsm, MqttSession, SessionConfig, SessionEvent, SessionSnapshot,
    TransportMode, DEFAULT_LAN_SILENCE_FAILBACK, DEFAULT_LAN_WATCHDOG_TICK,
};
pub use signing::{
    encrypt_field, http_app_certification_id, http_device_security_sign, http_security_headers,
    is_signable_payload, maybe_sign, maybe_sign_ex, rsa_pkcs1_sign_raw_b64, slicer_cert_id,
    would_sign, SigningError,
};
pub use spools::{
    ams_sync_body, ams_sync_valid, ams_to_swagger_color_type, batch_delete_body,
    batch_delete_params_body, filament_color_type_to_swagger, filament_config_path,
    filament_v2_ams_sync_path, filament_v2_batch_path, filament_v2_list_path, filament_v2_path,
    filament_v2_slot_mappings_sync_path, filament_v2_soft_match_pending_path,
    filament_v2_soft_match_pending_query_path, is_valid_tag_uid, load_spools, match_tray_to_spool,
    parse_cloud_filaments, parse_soft_match_pending, parse_spools_file, save_spools,
    slot_mappings_sync_body, slot_mappings_valid, soft_match_pending_action_body,
    spool_from_cloud_json, spool_to_cloud_json, spool_update_patch_to_cloud_json, spools_path,
    swagger_to_filament_color_type, AmsColorType, AmsSyncItem, AmsSyncParams, FilamentColorType,
    FilamentQueryParams, FilamentSpool, FilamentSpoolStore, SlotMappingItem,
    SlotMappingsSyncParams, SoftMatchPendingResponse,
};
pub use ssdp::{
    discover, lan_ip_from_push_status, parse_ssdp, printer_from_headers, to_device_info_json,
    DiscoveredPrinter, SsdpError, SsdpListener, SsdpRegistry, SSDP_PORT,
};
pub use studio_import::{
    auto_import_if_needed, default_studio_data_dir, detect_encrypted_engine_conf, import_studio,
    is_dummy_serial, load_lan_codes, parse_studio_conf, parse_studio_slicer_uuid, save_lan_codes,
    StudioImport, StudioImportSummary, StudioPrinter,
};
pub use tls::{
    cloud_client_config, discover_printer_ca_pem, lan_client_config, lan_pinned_client_config,
    lan_pinned_client_config_with_ca, parse_pem_certs, peek_peer_cn, peek_peer_leaf, TlsError,
};
pub use tunnel6000::{
    decode_pick_image_rgb, extract_pick_image_bounds, filter_entries_by_storage,
    infer_storage_from_path, parse_skip_objects_slice_info, pick_image_id_at, PlateSkipInfo,
    SkipObjectMeta, SkipObjectsBundle, PROJECT_FILE_MEM_PATH, SKIP_OBJECTS_MAX_COUNT,
};
pub use tutk::{
    for_each_jpeg as for_each_tutk_jpeg, iotc_masters, is_avc_sample, jpeg_from_av_sample,
    stream_ttcode_frames, stream_ttcode_frames_with_opts, stream_ttcode_frames_with_readiness,
    stream_ttcode_jpegs, tutk_download_file, tutk_download_project_file, tutk_list_files,
    tutk_region, tutk_request_media_ability, AvFrameInfo, IotcPeer, TutkPathMode, TutkReadiness,
    TutkRegion, CODEC_H264, CODEC_HEVC, CODEC_MJPEG,
};

#[derive(Debug, Error)]
pub enum ProtocolError {
    #[error(transparent)]
    Device(#[from] DeviceError),
    #[error(transparent)]
    Credential(#[from] CredentialError),
    #[error(transparent)]
    Signing(#[from] SigningError),
    #[error(transparent)]
    Ssdp(#[from] SsdpError),
    #[error(transparent)]
    Tls(#[from] TlsError),
    #[error(transparent)]
    Ftps(#[from] ftps::FtpsError),
    #[error(transparent)]
    Pack(#[from] pack::PackError),
    #[error(transparent)]
    Mqtt(#[from] lan_mqtt::MqttSessionError),
    #[error(transparent)]
    Camera(#[from] camera::CameraError),
    #[error(transparent)]
    Hms(#[from] hms::HmsError),
    #[error(transparent)]
    Https(#[from] https::HttpsError),
    #[error(transparent)]
    CloudApi(#[from] cloud_api::CloudApiError),
}

/// LAN MQTT/FTPS backend (OpenBambuAPI + open-bamboo-networking).
#[derive(Debug, Clone)]
pub struct LanBackend {
    pub host: String,
    pub access_code: String,
    pub serial: String,
    pub credentials: SlicerCredentials,
    pub ams_mapping: Vec<i32>,
    pub project_opts: ProjectFileOpts,
}

impl LanBackend {
    pub fn new(host: impl Into<String>, access_code: impl Into<String>) -> Self {
        Self {
            host: host.into(),
            access_code: access_code.into(),
            serial: String::new(),
            credentials: SlicerCredentials::default(),
            ams_mapping: Vec::new(),
            project_opts: ProjectFileOpts::default(),
        }
    }

    pub fn with_serial(mut self, serial: impl Into<String>) -> Self {
        self.serial = serial.into();
        self
    }

    pub fn with_credentials(mut self, credentials: SlicerCredentials) -> Self {
        self.credentials = credentials;
        self
    }

    pub fn with_ams_mapping(mut self, mapping: Vec<i32>) -> Self {
        self.ams_mapping = mapping;
        self
    }

    pub fn with_project_opts(mut self, opts: ProjectFileOpts) -> Self {
        self.project_opts = opts;
        self
    }

    /// One MQTT `pushall` for machine + AMS (Device live monitor).
    pub async fn machine_and_ams(&self) -> Result<(MachineState, AmsState), DeviceError> {
        let (mut state, ams) = lan_mqtt::fetch_status(
            &self.host,
            &self.access_code,
            &self.serial,
            Duration::from_secs(8),
        )
        .await
        .map_err(Self::map_err)?;
        if state.serial.is_empty() {
            state.serial = self.resolved_serial();
        }
        let _ = self.device_cert_pem();
        Ok((state, ams.unwrap_or_default()))
    }

    fn map_err(err: impl std::fmt::Display) -> DeviceError {
        DeviceError::Message(err.to_string())
    }

    fn resolved_serial(&self) -> String {
        if !self.serial.is_empty() {
            return self.serial.clone();
        }
        tls::peek_peer_cn(&self.host, LAN_MQTT_PORT).unwrap_or_default()
    }

    fn device_cert_pem(&self) -> Option<String> {
        let serial = self.resolved_serial();
        if !serial.is_empty() {
            if let Ok(Some(pem)) = load_device_cert(default_config_dir(), &serial) {
                return Some(pem);
            }
        }
        let leaf = peek_peer_leaf(&self.host, LAN_MQTT_PORT).ok()?;
        let serial = if serial.is_empty() {
            leaf.cn.clone()
        } else {
            serial
        };
        let _ = save_device_cert(default_config_dir(), &serial, &leaf.pem);
        Some(leaf.pem)
    }

    async fn ensure_app_cert_installed(&self, serial: &str) -> Result<(), DeviceError> {
        if lan_mqtt::is_app_cert_installed("lan", serial)
            || !self.credentials.can_install_app_cert()
        {
            return Ok(());
        }
        let payload = app_cert_install(
            next_sequence_id(),
            self.credentials.cert_pem.as_deref().unwrap_or(""),
            self.credentials.crl_pem.as_deref().unwrap_or(""),
        );
        let report = self
            .publish(&payload, None, false, Duration::from_secs(8))
            .await?;
        if let Some(body) = report {
            if let Some(pem) = parse_printer_cert(&body) {
                let target = if serial.is_empty() {
                    self.resolved_serial()
                } else {
                    serial.to_string()
                };
                if !target.is_empty() {
                    let _ = save_device_cert(default_config_dir(), &target, &pem);
                }
            }
            if !report_rejected(&body) {
                lan_mqtt::mark_app_cert_installed("lan", serial);
            }
        }
        Ok(())
    }

    async fn publish(
        &self,
        payload: &str,
        device_cert: Option<&str>,
        secured: bool,
        wait: Duration,
    ) -> Result<Option<String>, DeviceError> {
        lan_mqtt::publish_signed(lan_mqtt::PublishRequest {
            host: &self.host,
            access_code: &self.access_code,
            serial: &self.serial,
            payload,
            creds: &self.credentials,
            device_cert_pem: device_cert,
            secured,
            wait_report: wait,
        })
        .await
        .map_err(Self::map_err)
    }

    async fn publish_checked(
        &self,
        payload: &str,
        secured: bool,
        wait: Duration,
    ) -> Result<Option<String>, DeviceError> {
        let serial = self.resolved_serial();
        let needs_sign = secured && would_sign(payload, &self.credentials);
        if needs_sign {
            self.ensure_app_cert_installed(&serial).await?;
        }
        let device_cert = self.device_cert_pem();
        let mut report = self
            .publish(payload, device_cert.as_deref(), secured, wait)
            .await?;

        // Retry once on 84033545 if the printer rebooted and wiped its RAM trust store.
        if needs_sign
            && report.as_deref().is_some_and(report_needs_cert_install)
            && self.credentials.can_install_app_cert()
        {
            lan_mqtt::clear_app_cert_installed("lan", &serial);
            self.ensure_app_cert_installed(&serial).await?;
            let fresh_cert = self.device_cert_pem();
            let bumped = session::bump_sequence_id(payload);
            report = self
                .publish(&bumped, fresh_cert.as_deref(), secured, wait)
                .await?;
        }
        if let Some(ref body) = report {
            if report_rejected(body) {
                return Err(DeviceError::Message(format!(
                    "printer rejected command: {body}"
                )));
            }
        }
        Ok(report)
    }

    async fn command(&self, payload: String) -> Result<(), DeviceError> {
        self.commands([payload]).await
    }

    async fn commands(
        &self,
        payloads: impl IntoIterator<Item = String>,
    ) -> Result<(), DeviceError> {
        let payloads: Vec<String> = payloads.into_iter().collect();
        if payloads.is_empty() {
            return Ok(());
        }
        let (state, _) = lan_mqtt::fetch_status(
            &self.host,
            &self.access_code,
            &self.serial,
            Duration::from_secs(8),
        )
        .await
        .map_err(Self::map_err)?;
        let secured = !state.developer_mode;
        let last = payloads.len() - 1;
        for (i, payload) in payloads.iter().enumerate() {
            let wait = if i == last {
                Duration::from_secs(5)
            } else {
                Duration::from_millis(200)
            };
            self.publish_checked(payload, secured, wait).await?;
        }
        Ok(())
    }
}

impl PrinterBackend for LanBackend {
    async fn status(&self) -> Result<MachineState, DeviceError> {
        Ok(self.machine_and_ams().await?.0)
    }

    async fn start_print(&self, job: PrintJob) -> Result<(), DeviceError> {
        let (state, _) = lan_mqtt::fetch_status(
            &self.host,
            &self.access_code,
            &self.serial,
            Duration::from_secs(8),
        )
        .await
        .map_err(Self::map_err)?;
        let secured = !state.developer_mode;
        let serial = if state.serial.is_empty() {
            self.resolved_serial()
        } else {
            state.serial.clone()
        };
        if secured && self.credentials.can_install_app_cert() {
            self.ensure_app_cert_installed(&serial).await?;
        }
        let stem = sanitize_remote_name(&job.filename);
        let remote = format!("{stem}.gcode.3mf");
        let archive = pack_gcode_3mf(&job.gcode).map_err(Self::map_err)?;
        tracing::info!(
            "FTPS STOR {} -> {}:{} ({} bytes, secured={secured})",
            remote,
            self.host,
            ftps::LAN_FTPS_PORT,
            archive.len()
        );
        ftps::stor(&self.host, &self.access_code, &remote, &archive).map_err(Self::map_err)?;
        let payload = project_file_with_ams_opts(
            next_sequence_id(),
            &remote,
            &stem,
            1,
            &self.ams_mapping,
            self.project_opts,
        );
        self.publish_checked(&payload, secured, Duration::from_secs(8))
            .await?;
        Ok(())
    }

    async fn ams(&self) -> Result<AmsState, DeviceError> {
        let ams = self.machine_and_ams().await?.1;
        if ams.reports_hardware() {
            Ok(ams)
        } else {
            Err(DeviceError::Message(
                "push_status had no AMS block (external spool or older firmware)".into(),
            ))
        }
    }

    async fn camera_frame(&self) -> Result<Frame, DeviceError> {
        camera::snapshot_frame(&self.host, &self.access_code).map_err(Self::map_err)
    }

    async fn pause(&self) -> Result<(), DeviceError> {
        self.command(pause(next_sequence_id())).await
    }

    async fn resume(&self) -> Result<(), DeviceError> {
        self.command(resume(next_sequence_id())).await
    }

    async fn stop(&self) -> Result<(), DeviceError> {
        self.command(stop(next_sequence_id())).await
    }

    async fn set_print_speed(&self, level: u8) -> Result<(), DeviceError> {
        self.command(print_speed(next_sequence_id(), level)).await
    }

    async fn set_chamber_light(&self, on: bool) -> Result<(), DeviceError> {
        // Studio `DevLamp::CtrlSetChamberLight` publishes both top bars.
        self.commands([
            chamber_light(next_sequence_id(), on),
            chamber_light2(next_sequence_id(), on),
        ])
        .await
    }

    async fn set_bed_temp(&self, temp_c: u16) -> Result<(), DeviceError> {
        self.command(set_bed_temp(next_sequence_id(), temp_c)).await
    }

    async fn set_nozzle_temp(&self, temp_c: u16) -> Result<(), DeviceError> {
        self.command(set_nozzle_temp(next_sequence_id(), temp_c))
            .await
    }

    async fn set_fan(&self, fan_index: u8, speed: u8) -> Result<(), DeviceError> {
        self.command(set_fan(next_sequence_id(), fan_index, speed))
            .await
    }

    async fn ams_load(
        &self,
        ams_id: u8,
        slot_id: u8,
        old_temp: u16,
        new_temp: u16,
    ) -> Result<(), DeviceError> {
        self.command(ams_change_filament(
            next_sequence_id(),
            true,
            ams_id,
            slot_id,
            old_temp,
            new_temp,
        ))
        .await
    }

    async fn ams_unload(&self, ams_id: u8) -> Result<(), DeviceError> {
        self.command(ams_change_filament(
            next_sequence_id(),
            false,
            ams_id,
            255,
            0,
            0,
        ))
        .await
    }

    async fn ams_drying(
        &self,
        ams_id: u8,
        filament: &str,
        temp_c: u16,
        duration_h: u16,
        rotate_tray: bool,
        cooling_temp: u16,
    ) -> Result<(), DeviceError> {
        self.command(ams_filament_drying(
            next_sequence_id(),
            ams_id,
            AMS_DRY_MODE_ON_TIME,
            filament,
            temp_c,
            duration_h,
            rotate_tray,
            cooling_temp,
        ))
        .await
    }

    async fn ams_drying_stop(&self, ams_id: u8) -> Result<(), DeviceError> {
        self.command(ams_filament_drying(
            next_sequence_id(),
            ams_id,
            AMS_DRY_MODE_OFF,
            "",
            0,
            0,
            false,
            0,
        ))
        .await
    }

    async fn nozzle_holder_ctrl(&self, action: u8) -> Result<(), DeviceError> {
        self.command(crate::mqtt::nozzle_holder_ctrl(next_sequence_id(), action))
            .await
    }

    async fn holder_nozzle_refresh(&self, id: u32) -> Result<(), DeviceError> {
        self.command(crate::mqtt::holder_nozzle_refresh(next_sequence_id(), id))
            .await
    }

    async fn nozzle_info_confirm(&self, id: u32) -> Result<(), DeviceError> {
        self.command(crate::mqtt::nozzle_info_confirm(next_sequence_id(), id))
            .await
    }

    async fn hms_resume(&self, err: &str, job_id: &str) -> Result<(), DeviceError> {
        self.command(hms_resume(next_sequence_id(), err, job_id))
            .await
    }

    async fn hms_ignore(&self, err: &str, job_id: &str) -> Result<(), DeviceError> {
        self.command(hms_ignore(next_sequence_id(), err, job_id))
            .await
    }

    async fn hms_stop(&self, err: &str, job_id: &str) -> Result<(), DeviceError> {
        self.command(hms_stop(next_sequence_id(), err, job_id))
            .await
    }

    async fn skip_objects(&self, ids: &[u32]) -> Result<(), DeviceError> {
        self.command(skip_objects(next_sequence_id(), ids)).await
    }
}

/// Publish a signed or unsigned MQTT `gcode_line` (auto-installing app cert & retrying `84033545`).
pub async fn send_gcode_line(
    backend: &LanBackend,
    line: &str,
) -> Result<Option<String>, ProtocolError> {
    let (state, _) = lan_mqtt::fetch_status(
        &backend.host,
        &backend.access_code,
        &backend.serial,
        Duration::from_secs(8),
    )
    .await?;
    let payload = gcode_line(next_sequence_id(), line);
    Ok(backend
        .publish_checked(&payload, !state.developer_mode, Duration::from_secs(5))
        .await?)
}

pub async fn install_app_cert(backend: &LanBackend) -> Result<Option<String>, ProtocolError> {
    if !backend.credentials.can_install_app_cert() {
        return Err(ProtocolError::Credential(CredentialError::Message(
            "need slicer_cert.pem and slicer_crl.pem for app_cert_install".into(),
        )));
    }
    let payload = app_cert_install(
        next_sequence_id(),
        backend.credentials.cert_pem.as_deref().unwrap_or(""),
        backend.credentials.crl_pem.as_deref().unwrap_or(""),
    );
    let report = lan_mqtt::publish_signed(lan_mqtt::PublishRequest {
        host: &backend.host,
        access_code: &backend.access_code,
        serial: &backend.serial,
        payload: &payload,
        creds: &backend.credentials,
        device_cert_pem: None,
        secured: false,
        wait_report: Duration::from_secs(8),
    })
    .await?;
    let serial = backend.resolved_serial();
    if let Some(body) = &report {
        if let Some(pem) = parse_printer_cert(body) {
            if !serial.is_empty() {
                save_device_cert(default_config_dir(), &serial, &pem)?;
            }
        }
        if !report_rejected(body) && !serial.is_empty() {
            lan_mqtt::mark_app_cert_installed("lan", &serial);
        }
    }
    Ok(report)
}
