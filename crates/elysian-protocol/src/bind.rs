//! Printer LAN bind/detect (TCP `:3000`), PIN bind, cloud unbind, and WebView SSO tickets.
//!
//! Mirrors ClusterM/open-bamboo-networking `src/lan_bind_tcp.cpp`, `src/bind_cloud.cpp`,
//! and `research/08.06-bind.md`:
//! - TCP `:3000` plaintext framing: `0xA5 0xA5 | u16_le total_len | UTF-8 JSON | 0xA7 0xA7`
//! - `bind_detect`: `{"login":{"command":"detect","sequence_id":"20000"}}`
//! - `bind_lan_to_account`: `login` -> `wait_auth` ticket -> `GET` + `POST /v1/user-service/my/ticket/<T>` -> `SUCCESS`
//! - `pin_bind`: `POST /v1/user-service/my/pincode/<PIN>` body `{"pincode":"<PIN>"}`
//! - `unbind_device`: `DELETE /v1/iot-service/api/user/bind` body `{"dev_id":"<serial>","force":false}`
//! - `request_web_sso_ticket`: `GET /v1/user-service/user/ticket` then `POST /v1/user-service/my/ticket/<T>`

use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use thiserror::Error;

use crate::cloud::cloud_mqtt_host;
use crate::cloud_api::{api_host, CloudApi, CloudApiError};
use crate::oauth::{percent_encode_query, web_host};

pub const LAN_BIND_PORT: u16 = 3000;
pub const BIND_FRAME_HEAD: [u8; 2] = [0xA5, 0xA5];
pub const BIND_FRAME_TAIL: [u8; 2] = [0xA7, 0xA7];
const MIN_FRAME_LEN: usize = 6;

#[derive(Debug, Error)]
pub enum BindError {
    #[error("bind: {0}")]
    Message(String),
    #[error("bind: printer refused login/detect ({reason})")]
    PrinterRefused {
        reason: String,
        err_code: Option<i32>,
    },
    #[error("bind: timed out ({0})")]
    Timeout(&'static str),
    #[error(transparent)]
    Cloud(#[from] CloudApiError),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum BindJobStage {
    Connect = 0,
    Login = 1,
    WaitForLogin = 2,
    GetIdentify = 3,
    WaitAuth = 4,
    Finished = 5,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DetectResult {
    pub command: String,
    pub result_msg: String,
    pub dev_id: String,
    pub model_id: String,
    pub dev_name: String,
    pub version: String,
    pub bind_state: String,
    pub connect_type: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LoginReport {
    pub status: String,
    pub ticket: String,
    pub reason: String,
    pub err_code: Option<i32>,
}

// ---------------------------------------------------------------------------
// TCP :3000 binary framing & JSON builders/parsers
// ---------------------------------------------------------------------------

/// Encode a JSON string into a TCP `:3000` frame: `A5 A5 | u16_le total_len | json | A7 A7`.
pub fn encode_bind_frame(json_payload: &str) -> Result<Vec<u8>, BindError> {
    let total = MIN_FRAME_LEN + json_payload.len();
    if total > u16::MAX as usize {
        return Err(BindError::Message("bind frame exceeds 65535 bytes".into()));
    }
    let mut out = Vec::with_capacity(total);
    out.extend_from_slice(&BIND_FRAME_HEAD);
    out.extend_from_slice(&(total as u16).to_le_bytes());
    out.extend_from_slice(json_payload.as_bytes());
    out.extend_from_slice(&BIND_FRAME_TAIL);
    Ok(out)
}

/// Drain all complete `A5 A5 ... A7 A7` frames from `buf`, leaving any partial tail intact.
pub fn drain_bind_frames(buf: &mut Vec<u8>) -> Vec<String> {
    let mut out = Vec::new();
    loop {
        let Some(pos) = buf.windows(2).position(|w| w == BIND_FRAME_HEAD) else {
            // Keep a single trailing 0xA5 in case the second byte arrives in the next read.
            if buf.last() == Some(&BIND_FRAME_HEAD[0]) {
                buf.drain(..buf.len() - 1);
            } else {
                buf.clear();
            }
            break;
        };
        if pos > 0 {
            buf.drain(..pos);
        }
        if buf.len() < 4 {
            break;
        }
        let total = u16::from_le_bytes([buf[2], buf[3]]) as usize;
        if total < MIN_FRAME_LEN {
            buf.drain(..2);
            continue;
        }
        if buf.len() < total {
            break;
        }
        if buf[total - 2..total] != BIND_FRAME_TAIL {
            buf.drain(..2);
            continue;
        }
        let payload = String::from_utf8_lossy(&buf[4..total - 2]).into_owned();
        out.push(payload);
        buf.drain(..total);
    }
    out
}

pub fn build_detect_json(sequence_id: u32) -> String {
    json!({
        "login": {
            "command": "detect",
            "sequence_id": sequence_id.to_string(),
        }
    })
    .to_string()
}

pub fn build_login_json(
    timezone: &str,
    improved: bool,
    region: &str,
    country_code: Option<&str>,
) -> String {
    let api = format!("https://{}/", api_host(region));
    let iot = format!("https://{}/v1", api_host(region));
    let emqx = format!("ssl://{}:8883", cloud_mqtt_host(region));
    let base_domain = web_host(region)
        .trim_start_matches("https://")
        .trim_start_matches("http://")
        .trim_end_matches('/');
    let cc = country_code
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            if region.eq_ignore_ascii_case("cn") || region.eq_ignore_ascii_case("china") {
                "CN"
            } else {
                "US"
            }
        });
    json!({
        "login": {
            "command": "login",
            "sequence_id": "20001",
            "apix": api,
            "base_domain": base_domain,
            "iot": iot,
            "emqx": emqx,
            "environment": "",
            "timezone": timezone,
            "e-improved": improved,
            "tutk": cc,
            "wifi": cc,
        }
    })
    .to_string()
}

pub fn parse_login_report(payload: &str) -> Option<LoginReport> {
    let v: Value = serde_json::from_str(payload).ok()?;
    let login = v.get("login")?.as_object()?;
    if login.get("command").and_then(Value::as_str) != Some("login_report") {
        return None;
    }
    let status = login
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let ticket = login
        .get("ticket")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let reason = login
        .get("reason")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let mut err_code = None;
    if reason.starts_with('{') {
        if let Ok(rv) = serde_json::from_str::<Value>(&reason) {
            err_code = rv.get("err_code").and_then(|c| {
                c.as_i64()
                    .map(|n| n as i32)
                    .or_else(|| c.as_str().and_then(|s| s.parse().ok()))
            });
        }
    }
    Some(LoginReport {
        status,
        ticket,
        reason,
        err_code,
    })
}

pub fn parse_detect_reply(payload: &str) -> Result<Option<DetectResult>, BindError> {
    let Ok(v) = serde_json::from_str::<Value>(payload) else {
        return Ok(None);
    };
    let Some(login) = v.get("login").and_then(Value::as_object) else {
        return Ok(None);
    };
    let cmd = login.get("command").and_then(Value::as_str).unwrap_or("");
    if cmd == "login_report" {
        if let Some(rep) = parse_login_report(payload) {
            if rep.status == "FAILURE" {
                return Err(BindError::PrinterRefused {
                    reason: rep.reason,
                    err_code: rep.err_code,
                });
            }
        }
        return Ok(None);
    }
    if cmd != "detect" {
        return Ok(None);
    }
    let get_str = |k: &str| {
        login
            .get(k)
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()
    };
    let dev_id = get_str("id");
    if dev_id.is_empty() {
        return Err(BindError::Message("detect reply missing printer id".into()));
    }
    Ok(Some(DetectResult {
        command: "detect".into(),
        result_msg: "success".into(),
        dev_id,
        model_id: get_str("model"),
        dev_name: get_str("name"),
        version: get_str("version"),
        bind_state: get_str("bind"),
        connect_type: get_str("connect"),
    }))
}

// ---------------------------------------------------------------------------
// Live TCP :3000 LAN bind_detect & account bind
// ---------------------------------------------------------------------------

fn connect_tcp_timeout(host: &str, port: u16, timeout: Duration) -> Result<TcpStream, BindError> {
    let mut addrs = (host, port).to_socket_addrs()?;
    let addr = addrs
        .next()
        .ok_or_else(|| BindError::Message(format!("could not resolve {host}:{port}")))?;
    let stream = TcpStream::connect_timeout(&addr, timeout)?;
    stream.set_read_timeout(Some(Duration::from_millis(500)))?;
    stream.set_write_timeout(Some(timeout))?;
    Ok(stream)
}

/// Probe a LAN printer on TCP `:3000` (`bambu_network_bind_detect`).
pub fn bind_detect(dev_ip: &str, timeout: Duration) -> Result<DetectResult, BindError> {
    if dev_ip.trim().is_empty() {
        return Err(BindError::Message("empty dev_ip".into()));
    }
    let mut stream = connect_tcp_timeout(dev_ip, LAN_BIND_PORT, timeout)?;
    let frame = encode_bind_frame(&build_detect_json(20000))?;
    stream.write_all(&frame)?;
    stream.flush()?;

    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        match stream.read(&mut tmp) {
            Ok(0) => break,
            Ok(n) => buf.extend_from_slice(&tmp[..n]),
            Err(err)
                if err.kind() == std::io::ErrorKind::WouldBlock
                    || err.kind() == std::io::ErrorKind::TimedOut => {}
            Err(err) => return Err(err.into()),
        }
        for payload in drain_bind_frames(&mut buf) {
            if let Some(res) = parse_detect_reply(&payload)? {
                return Ok(res);
            }
        }
    }
    Err(BindError::Timeout("waiting for :3000 detect reply"))
}

pub type BindStageCallback<'a> = &'a mut dyn FnMut(BindJobStage, &str);

/// Account-bind a LAN printer over TCP `:3000` + cloud device-ticket validation (`bambu_network_bind`).
pub fn bind_lan_to_account(
    api: &CloudApi,
    dev_ip: &str,
    timezone: &str,
    improved: bool,
    country_code: Option<&str>,
    timeout: Duration,
    mut on_stage: Option<BindStageCallback<'_>>,
) -> Result<(), BindError> {
    let mut emit = |stage: BindJobStage, msg: &str| {
        if let Some(cb) = on_stage.as_deref_mut() {
            cb(stage, msg);
        }
    };
    emit(BindJobStage::Connect, "");
    if api.access_token.is_empty() {
        return Err(BindError::Message("not logged in".into()));
    }
    if dev_ip.trim().is_empty() {
        return Err(BindError::Message("empty dev_ip".into()));
    }

    let mut stream =
        connect_tcp_timeout(dev_ip, LAN_BIND_PORT, timeout.min(Duration::from_secs(5)))?;
    emit(BindJobStage::Login, "");
    let login_json = build_login_json(timezone, improved, &api.region, country_code);
    let frame = encode_bind_frame(&login_json)?;
    stream.write_all(&frame)?;
    stream.flush()?;
    emit(BindJobStage::WaitForLogin, "");

    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    let mut ticket = String::new();
    let mut cloud_done = false;
    let mut saw_success = false;
    let deadline = Instant::now() + timeout;

    while Instant::now() < deadline {
        match stream.read(&mut tmp) {
            Ok(0) => break,
            Ok(n) => buf.extend_from_slice(&tmp[..n]),
            Err(err)
                if err.kind() == std::io::ErrorKind::WouldBlock
                    || err.kind() == std::io::ErrorKind::TimedOut => {}
            Err(err) => return Err(err.into()),
        }
        for payload in drain_bind_frames(&mut buf) {
            let Some(rep) = parse_login_report(&payload) else {
                continue;
            };
            if rep.status == "FAILURE" {
                return Err(BindError::PrinterRefused {
                    reason: rep.reason,
                    err_code: rep.err_code,
                });
            }
            if rep.status == "wait_auth" && !rep.ticket.is_empty() && ticket.is_empty() {
                ticket = rep.ticket;
                emit(BindJobStage::GetIdentify, "");
            }
            if rep.status == "SUCCESS" {
                saw_success = true;
            }
        }

        if !ticket.is_empty() && !cloud_done {
            emit(BindJobStage::WaitAuth, "");
            validate_device_ticket(api, &ticket)?;
            cloud_done = true;
        }
        if cloud_done && saw_success {
            emit(BindJobStage::Finished, "");
            return Ok(());
        }
    }

    if ticket.is_empty() {
        return Err(BindError::Timeout("waiting for wait_auth ticket"));
    }
    if !cloud_done {
        return Err(BindError::Timeout("validating cloud device ticket"));
    }
    emit(BindJobStage::Finished, "");
    Ok(())
}

// ---------------------------------------------------------------------------
// Cloud bind / PIN bind / unbind / WebView SSO endpoints
// ---------------------------------------------------------------------------

pub fn my_ticket_path(ticket: &str) -> String {
    format!(
        "/v1/user-service/my/ticket/{}",
        percent_encode_query(ticket)
    )
}

pub fn user_ticket_mint_path() -> &'static str {
    "/v1/user-service/user/ticket"
}

pub fn my_pincode_path(pin_code: &str) -> String {
    format!(
        "/v1/user-service/my/pincode/{}",
        percent_encode_query(pin_code)
    )
}

pub fn user_bind_list_path(dev_ids: &[&str]) -> String {
    let joined = dev_ids
        .iter()
        .map(|id| percent_encode_query(id))
        .collect::<Vec<_>>()
        .join(",");
    format!("/v1/iot-service/api/user/bind_list?dev_ids={joined}")
}

/// Validate and bind a device ticket minted by TCP `:3000` `wait_auth`.
pub fn validate_device_ticket(api: &CloudApi, ticket: &str) -> Result<(), CloudApiError> {
    let path = my_ticket_path(ticket);
    let _ = api.send_json("GET", &path, None)?;
    let _ = api.send_json("POST", &path, Some(&json!({ "ticket": ticket })))?;
    Ok(())
}

/// Bind a printer using the 6-character PIN displayed on the printer screen (`bambu_network_ping_bind`).
pub fn pin_bind(api: &CloudApi, pin_code: &str) -> Result<String, CloudApiError> {
    let pin = pin_code.trim();
    if pin.is_empty() {
        return Err(CloudApiError::Message("empty pin code".into()));
    }
    let path = my_pincode_path(pin);
    let body = json!({ "pincode": pin });
    let v = api.send_json("POST", &path, Some(&body))?;
    let dev_id = v
        .get("deviceId")
        .or_else(|| v.pointer("/data/deviceId"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    Ok(dev_id)
}

/// Unbind a printer from the signed-in cloud account (`bambu_network_unbind`).
pub fn unbind_device(api: &CloudApi, dev_id: &str) -> Result<(), CloudApiError> {
    let dev_id = dev_id.trim();
    if dev_id.is_empty() {
        return Err(CloudApiError::Message("empty dev_id".into()));
    }
    let body = json!({
        "dev_id": dev_id,
        "force": false,
    });
    let _ = api.send_json("DELETE", crate::cloud_api::bind_path(), Some(&body))?;
    Ok(())
}

/// Mint and bind a WebView / MakerWorld SSO ticket (`bambu_network_request_bind_ticket`).
pub fn request_web_sso_ticket(api: &CloudApi) -> Result<String, CloudApiError> {
    let mint = api.send_json("GET", user_ticket_mint_path(), None)?;
    let ticket = mint
        .get("ticket")
        .or_else(|| mint.pointer("/data/ticket"))
        .or_else(|| mint.pointer("/data/bind_ticket"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| CloudApiError::Message("user/ticket response missing ticket".into()))?
        .to_string();
    let bind_path = my_ticket_path(&ticket);
    let _ = api.send_json("POST", &bind_path, Some(&json!({ "ticket": ticket })))?;
    Ok(ticket)
}

/// Query cloud bind ownership for one or more device IDs (`bambu_network_query_bind_status`).
pub fn query_bind_status(api: &CloudApi, dev_ids: &[&str]) -> Result<Value, CloudApiError> {
    let path = user_bind_list_path(dev_ids);
    api.send_json("GET", &path, None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bind_frame_roundtrip_and_partial_reads() {
        let f1 = encode_bind_frame(r#"{"login":{"command":"detect"}}"#).unwrap();
        let f2 = encode_bind_frame(r#"{"login":{"command":"login_report","status":"SUCCESS"}}"#)
            .unwrap();
        assert_eq!(&f1[0..2], &BIND_FRAME_HEAD);
        assert_eq!(&f1[f1.len() - 2..], &BIND_FRAME_TAIL);
        let len = u16::from_le_bytes([f1[2], f1[3]]) as usize;
        assert_eq!(len, f1.len());

        // Feed garbage prefix + partial frame + rest
        let mut buf = vec![0x00, 0x11];
        buf.extend_from_slice(&f1[..10]);
        assert!(drain_bind_frames(&mut buf).is_empty());
        buf.extend_from_slice(&f1[10..]);
        buf.extend_from_slice(&f2);
        let frames = drain_bind_frames(&mut buf);
        assert_eq!(frames.len(), 2);
        assert!(frames[0].contains("\"detect\""));
        assert!(frames[1].contains("\"SUCCESS\""));
        assert!(buf.is_empty());
    }

    #[test]
    fn parses_detect_reply_and_lan_only_rejection() {
        let ok = r#"{"login":{"bind":"occupied","command":"detect","connect":"cloud","id":"31B800000000001","model":"O1C2","name":"H2C","version":"01.02.00.00"}}"#;
        let det = parse_detect_reply(ok).unwrap().unwrap();
        assert_eq!(det.dev_id, "31B800000000001");
        assert_eq!(det.model_id, "O1C2");
        assert_eq!(det.bind_state, "occupied");
        assert_eq!(det.connect_type, "cloud");

        let refused = r#"{"login":{"sequence_id":1000,"command":"login_report","status":"FAILURE","reason":"{\"devmsg\":\"LAN-ONLY enabled\",\"err_code\":83902489}"}}"#;
        let err = parse_detect_reply(refused).unwrap_err();
        match err {
            BindError::PrinterRefused { err_code, .. } => assert_eq!(err_code, Some(83902489)),
            other => panic!("unexpected error: {other}"),
        }
    }

    #[test]
    fn builds_login_json_and_cloud_paths() {
        let j = build_login_json("UTC-07:00", true, "us", None);
        let v: Value = serde_json::from_str(&j).unwrap();
        assert_eq!(v["login"]["command"], "login");
        assert_eq!(v["login"]["apix"], "https://api.bambulab.com/");
        assert_eq!(v["login"]["iot"], "https://api.bambulab.com/v1");
        assert_eq!(v["login"]["emqx"], "ssl://us.mqtt.bambulab.com:8883");
        assert_eq!(v["login"]["base_domain"], "bambulab.com");
        assert_eq!(v["login"]["timezone"], "UTC-07:00");
        assert_eq!(v["login"]["e-improved"], true);
        assert_eq!(v["login"]["tutk"], "US");

        assert_eq!(
            my_pincode_path("A3GK8R"),
            "/v1/user-service/my/pincode/A3GK8R"
        );
        assert_eq!(
            my_ticket_path("ANXWGM"),
            "/v1/user-service/my/ticket/ANXWGM"
        );
        assert_eq!(
            user_bind_list_path(&["31B1", "31B2"]),
            "/v1/iot-service/api/user/bind_list?dev_ids=31B1,31B2"
        );
    }
}
