//! Optional cloud MQTT + HTTPS file-upload print.
//!
//! Does **not** dlopen `libbambu_networking` and does **not** ship PEMs.
//! Tokens live under `$XDG_CONFIG_HOME/elysian-studio` (never logged).
//! Cloud MQTT uses WebPKI TLS (`cloud_client_config`) and signs privileged commands
//! via `maybe_sign_ex` with automatic once-per-session `app_cert_install` + `84033545` retry.

use std::path::{Path, PathBuf};
use std::time::Duration;

use elysian_device::{AmsState, DeviceError, Frame, MachineState, PrintJob, PrinterBackend};

use crate::cloud_api::{md5_hex, CloudApi};
use crate::credentials::{
    default_config_dir, load_device_cert, load_from_dir, save_device_cert, CredentialError,
    SlicerCredentials,
};
use crate::lan_mqtt::{
    self, clear_app_cert_installed, is_app_cert_installed, mark_app_cert_installed,
    report_needs_cert_install, report_rejected, BrokerAuth,
};
use crate::mqtt::{
    ams_change_filament, ams_filament_drying, app_cert_install, chamber_light, chamber_light2,
    hms_ignore, hms_resume, hms_stop, next_sequence_id, parse_printer_cert, pause, print_speed,
    project_file_cloud_opts, resume, set_bed_temp, set_fan, set_nozzle_temp, skip_objects, stop,
    ProjectFileOpts, AMS_DRY_MODE_OFF, AMS_DRY_MODE_ON_TIME, LAN_MQTT_PORT,
};
use crate::pack::{pack_gcode_3mf, sanitize_remote_name};
use crate::session::bump_sequence_id;
use crate::signing::{maybe_sign_ex, would_sign};

/// Cloud MQTT username is `u_{uid}` (OpenBambuAPI / Home Assistant).
/// Numeric Studio/API uids are stored without the prefix.
pub fn cloud_mqtt_user(user_id: &str) -> String {
    let id = user_id.trim();
    if id.is_empty() {
        return String::new();
    }
    if id.starts_with("u_") {
        id.to_string()
    } else {
        format!("u_{id}")
    }
}

/// Public Bambu cloud MQTT brokers (OpenBambuAPI / Home Assistant Bambu Lab).
pub fn cloud_mqtt_host(region: &str) -> &'static str {
    match region.trim().to_ascii_lowercase().as_str() {
        "cn" | "china" => "cn.mqtt.bambulab.com",
        "eu" | "europe" => "eu.mqtt.bambulab.com",
        _ => "us.mqtt.bambulab.com",
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CloudSession {
    pub region: String,
    pub user_id: String,
    pub access_token: String,
    pub refresh_token: String,
    pub serial: String,
}

impl CloudSession {
    pub fn is_ready(&self) -> bool {
        !self.user_id.is_empty() && !self.access_token.is_empty() && !self.serial.is_empty()
    }

    pub fn has_bearer(&self) -> bool {
        !self.access_token.is_empty()
    }

    pub fn status_lines(&self) -> Vec<String> {
        vec![
            format!(
                "cloud_user: {}",
                if self.user_id.is_empty() {
                    "missing"
                } else {
                    "present"
                }
            ),
            format!(
                "cloud_token: {}",
                if self.access_token.is_empty() {
                    "missing"
                } else {
                    "present"
                }
            ),
            format!(
                "cloud_refresh: {}",
                if self.refresh_token.is_empty() {
                    "missing"
                } else {
                    "present"
                }
            ),
            format!(
                "cloud_region: {}",
                if self.region.is_empty() {
                    "us (default)"
                } else {
                    self.region.as_str()
                }
            ),
            format!(
                "cloud_serial: {}",
                if self.serial.is_empty() {
                    "missing"
                } else {
                    "present"
                }
            ),
            format!("cloud MQTT: {}", cloud_mqtt_host(&self.region)),
        ]
    }
}

fn read_trim(path: impl AsRef<Path>) -> Result<Option<String>, CredentialError> {
    match std::fs::read_to_string(path.as_ref()) {
        Ok(s) => {
            let t = s.trim().to_string();
            Ok(if t.is_empty() { None } else { Some(t) })
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err.into()),
    }
}

fn write_if_nonempty(path: impl AsRef<Path>, value: &str) -> Result<(), CredentialError> {
    if value.is_empty() {
        return Ok(());
    }
    let path = path.as_ref();
    std::fs::write(path, format!("{value}\n"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

pub fn store_login_tokens(
    dir: impl AsRef<Path>,
    region: &str,
    access_token: String,
    refresh_token: String,
    user_id: String,
) -> Result<CloudSession, CredentialError> {
    let dir = dir.as_ref();
    let mut session = load_cloud_session(dir).unwrap_or_default();
    if !region.is_empty() {
        session.region = region.to_string();
    }
    session.access_token = access_token;
    if !refresh_token.is_empty() {
        session.refresh_token = refresh_token;
    }
    if !user_id.is_empty() {
        session.user_id = user_id;
    }
    save_cloud_session(dir, &session)?;
    Ok(session)
}

pub fn load_cloud_session(dir: impl AsRef<Path>) -> Result<CloudSession, CredentialError> {
    let dir = dir.as_ref();
    Ok(CloudSession {
        region: read_trim(dir.join("cloud_region"))?.unwrap_or_default(),
        user_id: read_trim(dir.join("cloud_user"))?.unwrap_or_default(),
        access_token: read_trim(dir.join("cloud_token"))?.unwrap_or_default(),
        refresh_token: read_trim(dir.join("cloud_refresh"))?.unwrap_or_default(),
        serial: read_trim(dir.join("cloud_serial"))?.unwrap_or_default(),
    })
}

pub fn load_cloud_session_default() -> Result<CloudSession, CredentialError> {
    load_cloud_session(default_config_dir())
}

pub fn save_cloud_session(
    dir: impl AsRef<Path>,
    session: &CloudSession,
) -> Result<(), CredentialError> {
    let dir = dir.as_ref();
    std::fs::create_dir_all(dir)?;
    write_if_nonempty(dir.join("cloud_region"), &session.region)?;
    write_if_nonempty(dir.join("cloud_user"), &session.user_id)?;
    write_if_nonempty(dir.join("cloud_token"), &session.access_token)?;
    write_if_nonempty(dir.join("cloud_refresh"), &session.refresh_token)?;
    write_if_nonempty(dir.join("cloud_serial"), &session.serial)?;
    Ok(())
}

/// JSON-persisted OBN auth session (`auth_persist_test.cpp`), supporting
/// `firmware_beta_open` (default `false`) and atomic `0600` private file writes.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AuthSession {
    #[serde(default)]
    pub region: String,
    #[serde(default)]
    pub account: String,
    #[serde(default)]
    pub access_token: String,
    #[serde(default)]
    pub refresh_token: String,
    #[serde(default)]
    pub expires_at: String,
    #[serde(default)]
    pub user_id: String,
    #[serde(default)]
    pub user_name: String,
    #[serde(default)]
    pub nick_name: String,
    #[serde(default)]
    pub avatar: String,
    #[serde(default)]
    pub firmware_beta_open: bool,
}

/// Persistent JSON auth store matching OBN `obn::auth::Store` (`auth_persist_test.cpp`).
#[derive(Debug, Clone)]
pub struct AuthStore {
    path: PathBuf,
    session: AuthSession,
}

impl AuthStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            session: AuthSession::default(),
        }
    }

    pub fn snapshot(&self) -> AuthSession {
        self.session.clone()
    }

    pub fn load(&mut self) -> Result<(), CredentialError> {
        let text = match std::fs::read_to_string(&self.path) {
            Ok(s) => s,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(err) => return Err(err.into()),
        };
        if let Ok(parsed) = serde_json::from_str::<AuthSession>(&text) {
            self.session = parsed;
        }
        Ok(())
    }

    pub fn set(&mut self, session: AuthSession) -> Result<(), CredentialError> {
        self.session = session;
        self.persist()
    }

    pub fn update_firmware_beta(&mut self, open: bool) -> Result<(), CredentialError> {
        self.session.firmware_beta_open = open;
        self.persist()
    }

    pub fn clear(&mut self) -> Result<(), CredentialError> {
        self.session = AuthSession::default();
        let _ = std::fs::remove_file(&self.path);
        Ok(())
    }

    fn persist(&self) -> Result<(), CredentialError> {
        if let Some(parent) = self.path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let tmp = PathBuf::from(format!("{}.tmp", self.path.display()));
        // Remove any stale world-readable `.tmp` before creating a fresh 0600 file.
        let _ = std::fs::remove_file(&tmp);
        let json = serde_json::to_vec_pretty(&self.session)
            .map_err(|e| CredentialError::Message(e.to_string()))?;
        #[cfg(unix)]
        {
            use std::io::Write;
            use std::os::unix::fs::OpenOptionsExt;
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&tmp)?;
            file.write_all(&json)?;
            file.sync_all()?;
        }
        #[cfg(not(unix))]
        {
            std::fs::write(&tmp, &json)?;
        }
        std::fs::rename(&tmp, &self.path)?;
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct CloudBackend {
    pub session: CloudSession,
    pub credentials: SlicerCredentials,
    pub ams_mapping: Vec<i32>,
    pub project_opts: ProjectFileOpts,
    pub config_dir: PathBuf,
}

impl CloudBackend {
    pub fn new(session: CloudSession) -> Self {
        let config_dir = default_config_dir();
        let credentials = load_from_dir(&config_dir).unwrap_or_default();
        Self {
            session,
            credentials,
            ams_mapping: Vec::new(),
            project_opts: ProjectFileOpts::default(),
            config_dir,
        }
    }

    pub fn from_config_dir(dir: impl AsRef<Path>) -> Result<Self, DeviceError> {
        let dir = dir.as_ref().to_path_buf();
        let session =
            load_cloud_session(&dir).map_err(|err| DeviceError::Message(err.to_string()))?;
        if !session.is_ready() {
            return Err(DeviceError::Message(
                "cloud MQTT needs cloud_user, cloud_token, and cloud_serial in the config dir"
                    .into(),
            ));
        }
        let credentials = load_from_dir(&dir).unwrap_or_default();
        Ok(Self {
            session,
            credentials,
            ams_mapping: Vec::new(),
            project_opts: ProjectFileOpts::default(),
            config_dir: dir,
        })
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

    /// One cloud MQTT `pushall` for machine + AMS (Device live monitor).
    pub async fn machine_and_ams(&self) -> Result<(MachineState, AmsState), DeviceError> {
        let (mut state, ams) = lan_mqtt::fetch_status_on(self.auth(), Duration::from_secs(8))
            .await
            .map_err(Self::map_err)?;
        if state.serial.is_empty() {
            state.serial = self.session.serial.clone();
        }
        Ok((state, ams.unwrap_or_default()))
    }

    fn auth(&self) -> BrokerAuth<'_> {
        BrokerAuth {
            host: cloud_mqtt_host(&self.session.region),
            port: LAN_MQTT_PORT,
            user: cloud_mqtt_user(&self.session.user_id),
            password: self.session.access_token.as_str(),
            serial: self.session.serial.as_str(),
        }
    }

    fn map_err(err: impl std::fmt::Display) -> DeviceError {
        DeviceError::Message(err.to_string())
    }

    async fn ensure_app_cert_installed_on(&self, auth: &BrokerAuth<'_>) -> Result<(), DeviceError> {
        let serial = auth.serial;
        if is_app_cert_installed("cloud", serial) || !self.credentials.can_install_app_cert() {
            return Ok(());
        }
        let payload = app_cert_install(
            next_sequence_id(),
            self.credentials.cert_pem.as_deref().unwrap_or(""),
            self.credentials.crl_pem.as_deref().unwrap_or(""),
        );
        let report = lan_mqtt::publish_raw(
            BrokerAuth {
                host: auth.host,
                port: auth.port,
                user: auth.user.clone(),
                password: auth.password,
                serial: auth.serial,
            },
            payload.as_bytes(),
            Duration::from_secs(8),
        )
        .await
        .map_err(Self::map_err)?;
        if let Some(body) = report {
            if let Some(pem) = parse_printer_cert(&body) {
                if !serial.is_empty() {
                    let _ = save_device_cert(&self.config_dir, serial, &pem);
                }
            }
            if !report_rejected(&body) {
                mark_app_cert_installed("cloud", serial);
            }
        }
        Ok(())
    }

    async fn publish_signed_on(
        &self,
        auth: BrokerAuth<'_>,
        payload: &str,
        secured: bool,
        wait: Duration,
    ) -> Result<Option<String>, DeviceError> {
        let needs_sign = would_sign(payload, &self.credentials);
        if needs_sign {
            self.ensure_app_cert_installed_on(&auth).await?;
        }
        let device_cert = load_device_cert(&self.config_dir, auth.serial)
            .ok()
            .flatten();
        let wire = maybe_sign_ex(payload, &self.credentials, device_cert.as_deref(), secured)
            .map_err(Self::map_err)?;
        let mut report = lan_mqtt::publish_raw(
            BrokerAuth {
                host: auth.host,
                port: auth.port,
                user: auth.user.clone(),
                password: auth.password,
                serial: auth.serial,
            },
            wire.as_bytes(),
            wait,
        )
        .await
        .map_err(Self::map_err)?;

        // Retry once on 84033545 if the printer rebooted and wiped its RAM trust store.
        if needs_sign
            && report.as_deref().is_some_and(report_needs_cert_install)
            && self.credentials.can_install_app_cert()
        {
            clear_app_cert_installed("cloud", auth.serial);
            self.ensure_app_cert_installed_on(&auth).await?;
            let fresh_cert = load_device_cert(&self.config_dir, auth.serial)
                .ok()
                .flatten();
            let bumped = bump_sequence_id(payload);
            let wire2 = maybe_sign_ex(&bumped, &self.credentials, fresh_cert.as_deref(), secured)
                .map_err(Self::map_err)?;
            report = lan_mqtt::publish_raw(auth, wire2.as_bytes(), wait)
                .await
                .map_err(Self::map_err)?;
        }

        if let Some(ref body) = report {
            if report_rejected(body) {
                return Err(DeviceError::Message(format!(
                    "printer rejected cloud command: {body}"
                )));
            }
        }
        Ok(report)
    }

    async fn publish_cmd(&self, payload: &str) -> Result<(), DeviceError> {
        let secured = self.credentials.can_sign();
        self.publish_signed_on(self.auth(), payload, secured, Duration::from_secs(5))
            .await?;
        Ok(())
    }
}

impl PrinterBackend for CloudBackend {
    async fn status(&self) -> Result<MachineState, DeviceError> {
        Ok(self.machine_and_ams().await?.0)
    }

    async fn start_print(&self, job: PrintJob) -> Result<(), DeviceError> {
        if !self.session.has_bearer() {
            return Err(DeviceError::Message(
                "cloud upload needs a Bearer token (Import Studio or login)".into(),
            ));
        }
        let stem = sanitize_remote_name(&job.filename);
        let remote = format!("{stem}.gcode.3mf");
        let archive = pack_gcode_3mf(&job.gcode).map_err(Self::map_err)?;
        let hash = md5_hex(&archive);
        let mut session = self.session.clone();
        let mut api = CloudApi::new(
            &session.region,
            &session.access_token,
            &session.refresh_token,
        );
        let ticket = api
            .with_retry(|api| api.upload_file(&remote, &archive))
            .map_err(Self::map_err)?;
        session.access_token = api.access_token;
        session.refresh_token = api.refresh_token;
        let _ = save_cloud_session(&self.config_dir, &session);
        if !ticket.public_url.starts_with("https://") {
            return Err(DeviceError::Message(
                "cloud upload did not return an https file URL".into(),
            ));
        }
        tracing::info!(
            "cloud upload {} ({} bytes) → signed MQTT project_file",
            remote,
            archive.len()
        );
        let payload = project_file_cloud_opts(
            next_sequence_id(),
            &remote,
            &stem,
            1,
            &ticket.public_url,
            &hash,
            &self.ams_mapping,
            self.project_opts,
        );
        let secured = self.credentials.can_sign();
        self.publish_signed_on(
            BrokerAuth {
                host: cloud_mqtt_host(&session.region),
                port: LAN_MQTT_PORT,
                user: cloud_mqtt_user(&session.user_id),
                password: session.access_token.as_str(),
                serial: session.serial.as_str(),
            },
            &payload,
            secured,
            Duration::from_secs(8),
        )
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
        Err(DeviceError::NotImplemented)
    }

    async fn pause(&self) -> Result<(), DeviceError> {
        self.publish_cmd(&pause(next_sequence_id())).await
    }

    async fn resume(&self) -> Result<(), DeviceError> {
        self.publish_cmd(&resume(next_sequence_id())).await
    }

    async fn stop(&self) -> Result<(), DeviceError> {
        self.publish_cmd(&stop(next_sequence_id())).await
    }

    async fn set_print_speed(&self, level: u8) -> Result<(), DeviceError> {
        self.publish_cmd(&print_speed(next_sequence_id(), level))
            .await
    }

    async fn set_chamber_light(&self, on: bool) -> Result<(), DeviceError> {
        self.publish_cmd(&chamber_light(next_sequence_id(), on))
            .await?;
        self.publish_cmd(&chamber_light2(next_sequence_id(), on))
            .await
    }

    async fn set_bed_temp(&self, temp_c: u16) -> Result<(), DeviceError> {
        self.publish_cmd(&set_bed_temp(next_sequence_id(), temp_c))
            .await
    }

    async fn set_nozzle_temp(&self, temp_c: u16) -> Result<(), DeviceError> {
        self.publish_cmd(&set_nozzle_temp(next_sequence_id(), temp_c))
            .await
    }

    async fn set_fan(&self, fan_index: u8, speed: u8) -> Result<(), DeviceError> {
        self.publish_cmd(&set_fan(next_sequence_id(), fan_index, speed))
            .await
    }

    async fn ams_load(
        &self,
        ams_id: u8,
        slot_id: u8,
        old_temp: u16,
        new_temp: u16,
    ) -> Result<(), DeviceError> {
        self.publish_cmd(&ams_change_filament(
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
        self.publish_cmd(&ams_change_filament(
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
        self.publish_cmd(&ams_filament_drying(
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
        self.publish_cmd(&ams_filament_drying(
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
        self.publish_cmd(&crate::mqtt::nozzle_holder_ctrl(next_sequence_id(), action))
            .await
    }

    async fn holder_nozzle_refresh(&self, id: u32) -> Result<(), DeviceError> {
        self.publish_cmd(&crate::mqtt::holder_nozzle_refresh(next_sequence_id(), id))
            .await
    }

    async fn nozzle_info_confirm(&self, id: u32) -> Result<(), DeviceError> {
        self.publish_cmd(&crate::mqtt::nozzle_info_confirm(next_sequence_id(), id))
            .await
    }

    async fn hms_resume(&self, err: &str, job_id: &str) -> Result<(), DeviceError> {
        self.publish_cmd(&hms_resume(next_sequence_id(), err, job_id))
            .await
    }

    async fn hms_ignore(&self, err: &str, job_id: &str) -> Result<(), DeviceError> {
        self.publish_cmd(&hms_ignore(next_sequence_id(), err, job_id))
            .await
    }

    async fn hms_stop(&self, err: &str, job_id: &str) -> Result<(), DeviceError> {
        self.publish_cmd(&hms_stop(next_sequence_id(), err, job_id))
            .await
    }

    async fn skip_objects(&self, ids: &[u32]) -> Result<(), DeviceError> {
        self.publish_cmd(&skip_objects(next_sequence_id(), ids))
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn region_maps_to_public_broker() {
        assert_eq!(cloud_mqtt_host("us"), "us.mqtt.bambulab.com");
        assert_eq!(cloud_mqtt_host("EU"), "eu.mqtt.bambulab.com");
        assert_eq!(cloud_mqtt_host("cn"), "cn.mqtt.bambulab.com");
    }

    #[test]
    fn mqtt_user_prefixes_numeric_uid() {
        assert_eq!(cloud_mqtt_user("12345"), "u_12345");
        assert_eq!(cloud_mqtt_user("u_12345"), "u_12345");
        assert_eq!(cloud_mqtt_user(" 99 "), "u_99");
        assert_eq!(cloud_mqtt_user(""), "");
    }

    #[test]
    fn session_files_roundtrip() {
        let dir = std::env::temp_dir().join(format!("bambu-cloud-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("cloud_user"), "12345\n").unwrap();
        std::fs::write(dir.join("cloud_token"), "tok\n").unwrap();
        std::fs::write(dir.join("cloud_refresh"), "ref\n").unwrap();
        std::fs::write(dir.join("cloud_region"), "eu\n").unwrap();
        std::fs::write(dir.join("cloud_serial"), "01S\n").unwrap();
        let session = load_cloud_session(&dir).unwrap();
        assert!(session.is_ready());
        assert_eq!(session.region, "eu");
        assert_eq!(session.user_id, "12345");
        assert_eq!(session.refresh_token, "ref");
        assert_eq!(cloud_mqtt_host(&session.region), "eu.mqtt.bambulab.com");
        let mut copy = session.clone();
        copy.serial = "01T".into();
        save_cloud_session(&dir, &copy).unwrap();
        let loaded = load_cloud_session(&dir).unwrap();
        assert_eq!(loaded.serial, "01T");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
