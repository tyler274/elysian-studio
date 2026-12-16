//! Live LAN & Cloud MQTT session helpers (TLS 8883, WebPKI for cloud, pinned/CA for LAN).

use std::collections::HashSet;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use rumqttc::{AsyncClient, Event, Incoming, MqttOptions, QoS, Transport};
use rustls::ClientConfig;
use serde_json::{Map, Value};
use thiserror::Error;

use crate::credentials::{default_config_dir, load_device_cert, SlicerCredentials};
use crate::mqtt::{
    get_version, mqtt_report_rejected, next_sequence_id, parse_ams, parse_module_versions,
    parse_ota_version, parse_push_status, pushall, report_topic, request_topic, LAN_MQTT_PORT,
    LAN_MQTT_USER,
};
use crate::signing::maybe_sign_ex;
use crate::tls::{cloud_client_config, lan_pinned_client_config, peek_peer_cn, TlsError};
use elysian_device::{AmsState, MachineState, ModuleVersionInfo};

/// Firmware rejected an unsigned or invalid-signature privileged MQTT command.
pub const MQTT_ERR_VERIFY_FAILED: u64 = 84_033_543;
/// Firmware rejected file verify or reused `sequence_id`.
pub const MQTT_ERR_FILE_OR_SEQ: u64 = 84_033_544;
/// Firmware rejected a valid signature because the app leaf is not in RAM trust store
/// (e.g. after printer reboot: `"need reset device pub key"`).
pub const MQTT_ERR_CERT_NOT_INSTALLED: u64 = 84_033_545;

#[derive(Debug, Error)]
pub enum MqttSessionError {
    #[error("mqtt: {0}")]
    Message(String),
    #[error(transparent)]
    Tls(#[from] TlsError),
    #[error(transparent)]
    Signing(#[from] crate::signing::SigningError),
}

pub struct BrokerAuth<'a> {
    pub host: &'a str,
    pub port: u16,
    pub user: String,
    pub password: &'a str,
    pub serial: &'a str,
}

/// True when `host` is a public Bambu cloud MQTT broker (`*.bambulab.com` / `.cn`).
pub fn is_cloud_broker_host(host: &str) -> bool {
    let h = host.trim().to_ascii_lowercase();
    h.ends_with(".bambulab.com")
        || h.ends_with(".bambulab.cn")
        || h == "bambulab.com"
        || h == "bambulab.cn"
}

/// Choose the appropriate TLS config: WebPKI for cloud brokers, pinned/CA + CN=serial for LAN.
pub fn tls_config_for_broker(
    auth: &BrokerAuth<'_>,
    explicit: Option<Arc<ClientConfig>>,
) -> Result<Arc<ClientConfig>, MqttSessionError> {
    if let Some(cfg) = explicit {
        return Ok(cfg);
    }
    if is_cloud_broker_host(auth.host) {
        return cloud_client_config().map_err(Into::into);
    }
    let pinned = if auth.serial.is_empty() {
        None
    } else {
        load_device_cert(default_config_dir(), auth.serial)
            .ok()
            .flatten()
    };
    lan_pinned_client_config(auth.serial, pinned.as_deref()).map_err(Into::into)
}

pub(crate) fn mqtt_options(
    auth: &BrokerAuth<'_>,
    config: Arc<ClientConfig>,
) -> Result<MqttOptions, MqttSessionError> {
    if auth.password.is_empty() {
        return Err(MqttSessionError::Message("MQTT password is empty".into()));
    }
    let client_id = format!("elysian-{}-{}", std::process::id(), next_sequence_id());
    let mut opts = MqttOptions::new(client_id, auth.host, auth.port);
    opts.set_credentials(auth.user.as_str(), auth.password);
    opts.set_keep_alive(Duration::from_secs(60));
    opts.set_clean_session(true);
    opts.set_max_packet_size(512 * 1024, 512 * 1024);
    opts.set_transport(Transport::tls_with_config(
        rumqttc::TlsConfiguration::Rustls(config),
    ));
    Ok(opts)
}

pub fn resolve_serial(host: &str, serial: &str) -> Result<String, MqttSessionError> {
    if !serial.is_empty() {
        return Ok(serial.to_string());
    }
    tracing::info!("LAN serial not set; reading CN from {host}:{LAN_MQTT_PORT}");
    peek_peer_cn(host, LAN_MQTT_PORT).map_err(Into::into)
}

/// Extract numeric `err_code` from an MQTT report JSON (top-level or nested family object).
pub fn report_error_code(body: &str) -> Option<u64> {
    let v: Value = serde_json::from_str(body).ok()?;
    for key in ["print", "upgrade", "liveview", "security", "system", "info"] {
        if let Some(code) = v.get(key).and_then(extract_err_code) {
            return Some(code);
        }
    }
    extract_err_code(&v)
}

fn extract_err_code(v: &Value) -> Option<u64> {
    let field = v.get("err_code")?;
    field
        .as_u64()
        .or_else(|| field.as_i64().filter(|&n| n >= 0).map(|n| n as u64))
        .or_else(|| field.as_str().and_then(|s| s.trim().parse().ok()))
}

/// True when the printer rejected a signed command because its RAM trust store lacks our
/// app cert (`err_code` `84033545` / `"need reset device pub key"`).
pub fn report_needs_cert_install(body: &str) -> bool {
    if report_error_code(body) == Some(MQTT_ERR_CERT_NOT_INSTALLED) {
        return true;
    }
    body.to_ascii_lowercase()
        .contains("need reset device pub key")
}

/// True when an MQTT report indicates command failure (including `84033543` / `84033545`).
pub fn report_rejected(body: &str) -> bool {
    if mqtt_report_rejected(body) {
        return true;
    }
    if let Some(code) = report_error_code(body) {
        if code != 0 {
            return true;
        }
    }
    let Ok(v) = serde_json::from_str::<Value>(body) else {
        return false;
    };
    for key in ["upgrade", "liveview", "security", "system", "info"] {
        if let Some(res) = v
            .get(key)
            .and_then(|o| o.get("result"))
            .and_then(Value::as_str)
        {
            if res.eq_ignore_ascii_case("fail") || res.eq_ignore_ascii_case("failed") {
                return true;
            }
        }
    }
    false
}

/// Deep-merge an incoming `print.push_status` JSON frame into `acc` (`print` object map).
///
/// - When `msg == 0` (full snapshot), replaces `acc` with the full frame.
/// - When `msg == 1` (incremental delta), recursively merges nested JSON objects so
///   absent fields from earlier full snapshots are preserved.
///
/// Returns `Some(is_full_snapshot)` when `incoming` was a `push_status` frame, or `None`.
pub fn merge_push_status_json(acc: &mut Map<String, Value>, incoming: &Value) -> Option<bool> {
    let print = incoming.get("print")?.as_object()?;
    let cmd = print.get("command").and_then(Value::as_str);
    if cmd.is_some() && cmd != Some("push_status") {
        return None;
    }
    let msg_kind = print.get("msg").and_then(|m| {
        m.as_u64()
            .or_else(|| m.as_str().and_then(|s| s.parse().ok()))
    });
    let is_full = msg_kind == Some(0)
        || (msg_kind.is_none()
            && print.contains_key("gcode_state")
            && print.contains_key("bed_temper"));
    if is_full {
        *acc = print.clone();
    } else {
        deep_merge_object(acc, print);
    }
    Some(is_full)
}

fn deep_merge_object(target: &mut Map<String, Value>, patch: &Map<String, Value>) {
    for (k, v) in patch {
        match (target.get_mut(k), v) {
            (Some(Value::Object(t_obj)), Value::Object(p_obj)) => {
                deep_merge_object(t_obj, p_obj);
            }
            _ => {
                target.insert(k.clone(), v.clone());
            }
        }
    }
}

fn app_cert_cache() -> &'static Mutex<HashSet<String>> {
    static INSTALLED: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    INSTALLED.get_or_init(|| Mutex::new(HashSet::new()))
}

pub(crate) fn is_app_cert_installed(scope: &str, serial: &str) -> bool {
    if serial.is_empty() {
        return false;
    }
    let key = format!("{scope}:{serial}");
    app_cert_cache()
        .lock()
        .map(|g| g.contains(&key))
        .unwrap_or(false)
}

pub(crate) fn mark_app_cert_installed(scope: &str, serial: &str) {
    if serial.is_empty() {
        return;
    }
    let key = format!("{scope}:{serial}");
    if let Ok(mut g) = app_cert_cache().lock() {
        g.insert(key);
    }
}

pub(crate) fn clear_app_cert_installed(scope: &str, serial: &str) {
    if serial.is_empty() {
        return;
    }
    let key = format!("{scope}:{serial}");
    if let Ok(mut g) = app_cert_cache().lock() {
        g.remove(&key);
    }
}

/// Wait for `ConnAck` → `subscribe(report)` → `SubAck` so brokers (like H2C LAN `:8883`)
/// never drop commands published before the subscription is active.
///
/// Wraps the entire connect+subscribe loop in one `timeout_at` so `rumqttc::EventLoop::poll()`
/// is never cancelled mid-TLS-handshake (embedded brokers like H2C take ~650ms).
async fn connect_and_subscribe(
    client: &AsyncClient,
    eventloop: &mut rumqttc::EventLoop,
    serial: &str,
    deadline: Instant,
) -> Result<Vec<String>, MqttSessionError> {
    let mut early_messages = Vec::new();
    let mut subscribed = false;
    let res = tokio::time::timeout_at(tokio::time::Instant::from_std(deadline), async {
        loop {
            match eventloop.poll().await {
                Ok(Event::Incoming(Incoming::ConnAck(_))) => {
                    if !subscribed {
                        client
                            .subscribe(report_topic(serial), QoS::AtMostOnce)
                            .await
                            .map_err(|err| MqttSessionError::Message(err.to_string()))?;
                        subscribed = true;
                    }
                }
                Ok(Event::Incoming(Incoming::SubAck(_))) => {
                    return Ok(early_messages);
                }
                Ok(Event::Incoming(Incoming::Publish(p))) => {
                    early_messages.push(String::from_utf8_lossy(&p.payload).into_owned());
                }
                Ok(_) => {}
                Err(err) => return Err(MqttSessionError::Message(err.to_string())),
            }
        }
    })
    .await;
    match res {
        Ok(inner) => inner,
        Err(_) => Err(MqttSessionError::Message(format!(
            "MQTT connect/subscribe timed out for serial {serial}"
        ))),
    }
}

/// Connect, subscribe to `report`, `pushall`, merge incremental frames, return status + AMS.
pub async fn fetch_status(
    host: &str,
    access_code: &str,
    serial: &str,
    timeout: Duration,
) -> Result<(MachineState, Option<AmsState>), MqttSessionError> {
    if access_code.is_empty() {
        return Err(MqttSessionError::Message(
            "LAN access code is empty (printer settings → LAN)".into(),
        ));
    }
    let serial = resolve_serial(host, serial)?;
    fetch_status_on(
        BrokerAuth {
            host,
            port: LAN_MQTT_PORT,
            user: LAN_MQTT_USER.to_string(),
            password: access_code,
            serial: &serial,
        },
        timeout,
    )
    .await
}

pub async fn fetch_status_on(
    auth: BrokerAuth<'_>,
    timeout: Duration,
) -> Result<(MachineState, Option<AmsState>), MqttSessionError> {
    fetch_status_with_tls(auth, None, timeout).await
}

pub async fn fetch_status_with_tls(
    auth: BrokerAuth<'_>,
    tls: Option<Arc<ClientConfig>>,
    timeout: Duration,
) -> Result<(MachineState, Option<AmsState>), MqttSessionError> {
    let serial = if auth.serial.is_empty() {
        return Err(MqttSessionError::Message("MQTT serial is empty".into()));
    } else {
        auth.serial.to_string()
    };
    let config = tls_config_for_broker(&auth, tls)?;
    let opts = mqtt_options(&auth, config)?;
    let (client, mut eventloop) = AsyncClient::new(opts, 64);

    let deadline = Instant::now() + timeout;
    let early = connect_and_subscribe(&client, &mut eventloop, &serial, deadline).await?;

    client
        .publish(
            request_topic(&serial),
            QoS::AtMostOnce,
            false,
            pushall(next_sequence_id()),
        )
        .await
        .map_err(|err| MqttSessionError::Message(err.to_string()))?;
    client
        .publish(
            request_topic(&serial),
            QoS::AtMostOnce,
            false,
            get_version(next_sequence_id()),
        )
        .await
        .map_err(|err| MqttSessionError::Message(err.to_string()))?;

    struct StatusAccum {
        merged_print: Map<String, Value>,
        saw_status: bool,
        saw_full: bool,
        ota: Option<String>,
        modules: Vec<ModuleVersionInfo>,
        first_status_at: Option<Instant>,
        full_status_at: Option<Instant>,
    }

    impl StatusAccum {
        fn ingest(&mut self, payload: &str) {
            if let Some(ver) = parse_ota_version(payload) {
                self.ota = Some(ver);
            }
            if let Some(mods) = parse_module_versions(payload) {
                if !mods.is_empty() {
                    self.modules = mods;
                }
            }
            if let Ok(v) = serde_json::from_str::<Value>(payload) {
                if let Some(is_full) = merge_push_status_json(&mut self.merged_print, &v) {
                    self.saw_status = true;
                    if self.first_status_at.is_none() {
                        self.first_status_at = Some(Instant::now());
                    }
                    if is_full {
                        self.saw_full = true;
                        if self.full_status_at.is_none() {
                            self.full_status_at = Some(Instant::now());
                        }
                    }
                }
            }
        }
    }

    let mut acc = StatusAccum {
        merged_print: Map::new(),
        saw_status: false,
        saw_full: false,
        ota: None,
        modules: Vec::new(),
        first_status_at: None,
        full_status_at: None,
    };

    for msg in &early {
        acc.ingest(msg);
    }

    while !(acc.saw_full && acc.ota.is_some()) {
        let mut stop_at = deadline;
        if let Some(t) = acc.full_status_at {
            stop_at = stop_at.min(t + Duration::from_millis(1200));
        } else if let Some(t) = acc.first_status_at {
            stop_at = stop_at.min(t + Duration::from_millis(3500));
        }
        if Instant::now() >= stop_at {
            break;
        }
        // Pass the exact remaining deadline and break on timeout so `eventloop.poll()`
        // is never cancelled and re-polled mid-frame.
        match tokio::time::timeout_at(tokio::time::Instant::from_std(stop_at), eventloop.poll())
            .await
        {
            Ok(Ok(Event::Incoming(Incoming::Publish(p)))) => {
                let payload = String::from_utf8_lossy(&p.payload);
                acc.ingest(&payload);
            }
            Ok(Ok(_)) => {}
            Ok(Err(err)) => return Err(MqttSessionError::Message(err.to_string())),
            Err(_) => break,
        }
    }
    let _ = client.disconnect().await;

    if !acc.saw_status {
        return Err(MqttSessionError::Message(format!(
            "no push_status from {} serial {serial} within {timeout:?}",
            auth.host
        )));
    }
    let wrapped = serde_json::json!({ "print": Value::Object(acc.merged_print) }).to_string();
    let mut machine = parse_push_status(&wrapped).ok_or_else(|| {
        MqttSessionError::Message(format!(
            "merged push_status unparseable from {} serial {serial}",
            auth.host
        ))
    })?;
    if machine.serial.is_empty() {
        machine.serial = serial;
    }
    machine.online = true;
    if let Some(ver) = acc.ota {
        machine.ota_version = ver;
    }
    if !acc.modules.is_empty() {
        if machine.name.is_empty() {
            if let Some(ota_mod) = acc
                .modules
                .iter()
                .find(|m| m.name == "ota" && !m.product_name.is_empty())
            {
                machine.name = ota_mod.product_name.clone();
            }
        }
        machine.module_versions = acc.modules;
    }
    let mut ams = parse_ams(&wrapped);
    if let Some(ref mut ams_state) = ams {
        for unit in &mut ams_state.units {
            if unit.ams_sn.is_empty() {
                let id_str = unit.id.to_string();
                if let Some(m) = machine.module_versions.iter().find(|m| {
                    !m.sn.is_empty()
                        && (m.name == format!("n3f/{id_str}")
                            || m.name == format!("ams/{id_str}")
                            || m.name == format!("n3s/{id_str}")
                            || m.name == format!("ams_f1/{id_str}"))
                }) {
                    unit.ams_sn = m.sn.clone();
                }
            }
        }
    }
    Ok((machine, ams))
}

pub struct PublishRequest<'a> {
    pub host: &'a str,
    pub access_code: &'a str,
    pub serial: &'a str,
    pub payload: &'a str,
    pub creds: &'a SlicerCredentials,
    pub device_cert_pem: Option<&'a str>,
    pub secured: bool,
    pub wait_report: Duration,
}

pub async fn publish_signed(req: PublishRequest<'_>) -> Result<Option<String>, MqttSessionError> {
    if req.access_code.is_empty() {
        return Err(MqttSessionError::Message(
            "LAN access code is empty (printer settings → LAN)".into(),
        ));
    }
    let serial = resolve_serial(req.host, req.serial)?;
    let signed = maybe_sign_ex(req.payload, req.creds, req.device_cert_pem, req.secured)?;
    publish_raw(
        BrokerAuth {
            host: req.host,
            port: LAN_MQTT_PORT,
            user: LAN_MQTT_USER.to_string(),
            password: req.access_code,
            serial: &serial,
        },
        signed.as_bytes(),
        req.wait_report,
    )
    .await
}

pub async fn publish_raw(
    auth: BrokerAuth<'_>,
    payload: &[u8],
    wait_report: Duration,
) -> Result<Option<String>, MqttSessionError> {
    publish_raw_with_tls(auth, None, payload, wait_report).await
}

pub async fn publish_raw_with_tls(
    auth: BrokerAuth<'_>,
    tls: Option<Arc<ClientConfig>>,
    payload: &[u8],
    wait_report: Duration,
) -> Result<Option<String>, MqttSessionError> {
    let serial = if auth.serial.is_empty() {
        return Err(MqttSessionError::Message("MQTT serial is empty".into()));
    } else {
        auth.serial.to_string()
    };
    let config = tls_config_for_broker(&auth, tls)?;
    let opts = mqtt_options(&auth, config)?;
    let (client, mut eventloop) = AsyncClient::new(opts, 64);

    let connect_deadline = Instant::now() + Duration::from_secs(8);
    let _ = connect_and_subscribe(&client, &mut eventloop, &serial, connect_deadline).await?;

    let sent_seq = extract_sequence_id(std::str::from_utf8(payload).unwrap_or(""));
    let sent_cmd = extract_command_name(std::str::from_utf8(payload).unwrap_or(""));

    client
        .publish(
            request_topic(&serial),
            QoS::AtMostOnce,
            false,
            payload.to_vec(),
        )
        .await
        .map_err(|err| MqttSessionError::Message(err.to_string()))?;

    let flush_only = wait_report.is_zero();
    let deadline = Instant::now()
        + if flush_only {
            Duration::from_secs(2)
        } else {
            wait_report
        };
    let mut last_reply = None;
    let res = tokio::time::timeout_at(tokio::time::Instant::from_std(deadline), async {
        loop {
            match eventloop.poll().await {
                Ok(Event::Outgoing(rumqttc::Outgoing::Publish(_))) if flush_only => {
                    break;
                }
                Ok(Event::Incoming(Incoming::Publish(p))) => {
                    let body = String::from_utf8_lossy(&p.payload).into_owned();
                    if is_command_reply(&body, sent_seq.as_deref(), sent_cmd.as_deref()) {
                        last_reply = Some(body);
                        break;
                    }
                }
                Ok(Event::Incoming(Incoming::PubAck(_))) if flush_only => {
                    break;
                }
                Ok(_) => {}
                Err(err) => return Err(MqttSessionError::Message(err.to_string())),
            }
        }
        Ok::<(), MqttSessionError>(())
    })
    .await;
    if let Ok(Err(err)) = res {
        return Err(err);
    }
    let _ = client.disconnect().await;
    Ok(last_reply)
}

pub(crate) fn extract_sequence_id(payload: &str) -> Option<String> {
    let v: Value = serde_json::from_str(payload).ok()?;
    for key in [
        "print", "upgrade", "liveview", "security", "system", "info", "pushing", "camera", "xcam",
    ] {
        if let Some(seq) = v.get(key).and_then(|o| o.get("sequence_id")) {
            if let Some(s) = seq.as_str() {
                if !s.is_empty() {
                    return Some(s.to_string());
                }
            } else if let Some(n) = seq.as_u64() {
                return Some(n.to_string());
            }
        }
    }
    None
}

pub(crate) fn extract_command_name(payload: &str) -> Option<String> {
    let v: Value = serde_json::from_str(payload).ok()?;
    for key in [
        "print", "upgrade", "liveview", "security", "system", "info", "pushing", "camera", "xcam",
    ] {
        if let Some(cmd) = v
            .get(key)
            .and_then(|o| o.get("command"))
            .and_then(Value::as_str)
        {
            if !cmd.is_empty() {
                return Some(cmd.to_string());
            }
        }
    }
    None
}

/// True when `body` is a command ack/error matching `sent_seq`/`sent_cmd` (never an
/// ambient `push_status` telemetry frame, which carries `"print_error": 0`).
pub(crate) fn is_command_reply(body: &str, sent_seq: Option<&str>, sent_cmd: Option<&str>) -> bool {
    let Ok(v) = serde_json::from_str::<Value>(body) else {
        return false;
    };
    let is_push_status = v.pointer("/print/command").and_then(Value::as_str) == Some("push_status");
    if is_push_status {
        return sent_cmd == Some("pushall");
    }
    if let Some(want_seq) = sent_seq {
        if extract_sequence_id(body).as_deref() == Some(want_seq) {
            return true;
        }
    }
    if let Some(want_cmd) = sent_cmd {
        if extract_command_name(body).as_deref() == Some(want_cmd) {
            return true;
        }
    }
    // Generic command ack/rejection frame (not push_status).
    report_error_code(body).is_some()
        || body.contains("\"printer_cert\"")
        || body.contains("\"result\"")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_cloud_broker_hosts() {
        assert!(is_cloud_broker_host("us.mqtt.bambulab.com"));
        assert!(is_cloud_broker_host("cn.mqtt.bambulab.cn"));
        assert!(is_cloud_broker_host("EU.MQTT.BAMBULAB.COM"));
        assert!(!is_cloud_broker_host("192.168.1.165"));
    }

    #[test]
    fn detects_err_codes_84033543_and_84033545() {
        let unsigned = r#"{"print":{"command":"extrusion_cali_get","err_code":84033543,"sequence_id":"20001"}}"#;
        assert_eq!(report_error_code(unsigned), Some(MQTT_ERR_VERIFY_FAILED));
        assert!(report_rejected(unsigned));
        assert!(!report_needs_cert_install(unsigned));

        let no_cert = r#"{"print":{"command":"pause","err_code":84033545,"reason":"need reset device pub key","sequence_id":"20002"}}"#;
        assert_eq!(
            report_error_code(no_cert),
            Some(MQTT_ERR_CERT_NOT_INSTALLED)
        );
        assert!(report_rejected(no_cert));
        assert!(report_needs_cert_install(no_cert));

        let push = r#"{"print":{"command":"push_status","print_error":0,"gcode_state":"IDLE"}}"#;
        assert!(!report_rejected(push));
        assert!(!is_command_reply(
            push,
            Some("20001"),
            Some("app_cert_install")
        ));
    }

    #[test]
    fn merges_msg0_and_msg1_push_status_diffs() {
        let mut acc = Map::new();
        let full = serde_json::json!({
            "print": {
                "command": "push_status",
                "msg": 0,
                "gcode_state": "RUNNING",
                "bed_temper": 60.0,
                "nozzle_temper": 220.0,
                "layer_num": 10,
                "total_layer_num": 100,
                "device": {
                    "ctc": { "info": { "temp": 3932219 } },
                    "bed": { "state": 1 }
                }
            }
        });
        assert_eq!(merge_push_status_json(&mut acc, &full), Some(true));

        let delta = serde_json::json!({
            "print": {
                "command": "push_status",
                "msg": 1,
                "layer_num": 11,
                "device": {
                    "ctc": { "info": { "temp": 3932220 } }
                }
            }
        });
        assert_eq!(merge_push_status_json(&mut acc, &delta), Some(false));
        assert_eq!(acc["gcode_state"], "RUNNING");
        assert_eq!(acc["bed_temper"], 60.0);
        assert_eq!(acc["layer_num"], 11);
        assert_eq!(acc["total_layer_num"], 100);
        assert_eq!(acc["device"]["bed"]["state"], 1);
        assert_eq!(acc["device"]["ctc"]["info"]["temp"], 3932220);
    }

    #[test]
    fn matches_command_reply_ignoring_ambient_push_status() {
        let push = r#"{"print":{"command":"push_status","print_error":0,"mc_percent":50}}"#;
        assert!(!is_command_reply(push, Some("20010"), Some("pause")));

        let ack = r#"{"print":{"command":"pause","result":"success","sequence_id":"20010"}}"#;
        assert!(is_command_reply(ack, Some("20010"), Some("pause")));

        let cert = r#"{"security":{"command":"app_cert_install","printer_cert":"-----BEGIN CERTIFICATE-----\n...","result":"SUCCESS","sequence_id":"20011"}}"#;
        assert!(is_command_reply(
            cert,
            Some("20011"),
            Some("app_cert_install")
        ));
    }
}
