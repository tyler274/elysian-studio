//! Cloud liveview and remote file-browser transport after
//! `POST /v1/iot-service/api/user/ttcode`.
//!
//! Includes a clean-room native Rust implementation of ThroughTek's TUTK
//! IOTC / DTLS 1.2 PSK / framed AV + RS-FEC protocol (no proprietary
//! `libBambuSource` or `libbambu_networking` dlopen).

pub mod crypto;
pub mod dtls;
pub mod fec;
pub mod iotc;
pub mod scramble;
pub mod session;

use std::net::{Ipv4Addr, SocketAddr, ToSocketAddrs, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use elysian_device::Frame;
use serde_json::Value;

use crate::camera::{CameraError, CameraFrameStats, JpegStream};
use crate::cloud_api::{md5_hex, CameraCreds, CameraProto, CloudApi};
use crate::oauth::percent_encode_query;
use crate::tunnel6000::{
    build_file_download_req, build_list_info_req, build_media_ability_req,
    build_mem_download_param, filter_entries_by_storage, parse_list_info_reply,
    parse_media_ability_reply, reply_has_mem_dl_param, wire_cmdtype, wire_result, wire_sequence,
    wrap_ctrl_json, wrap_ctrl_json_with_binary, DownloadOutcome, FileEntry, MediaAbility,
    CMD_FILE_DOWNLOAD, CMD_LIST_INFO, CMD_REQUEST_MEDIA_ABILITY, PRINTER_PREVIEW_MEM_PATH,
    PROJECT_FILE_MEM_PATH, RESULT_CONTINUE, RESULT_OK,
};

#[allow(unused_imports)]
pub use crypto::derive_psk;
#[allow(unused_imports)]
pub use iotc::{IotcConn, IotcPath, TutkPathMode};
#[allow(unused_imports)]
pub use scramble::{descramble_rx, reverse_trans_code_partial, trans_code_partial};
#[allow(unused_imports)]
pub use session::{
    build_av_login, build_ioctrl_body, build_ioctrl_packets, parse_tutk_server_ready,
    stream_tutk_frames, stream_tutk_frames_with_opts, stream_tutk_jpegs, wait_for_tutk_ready,
    FecReceiver, FrameQueue, SliceHeader, TutkCtrlReply, TutkFrame, TutkMode, TutkReadiness,
    TutkSession, TutkSessionParams, TutkVideoDecoder, IO_TYPE_CTRL, IO_TYPE_IPCAM_START,
    IO_TYPE_IPCAM_STOP,
};

/// TUTK `MEDIA_CODEC_VIDEO_H264` (`0x4E`).
pub const CODEC_H264: u16 = 0x4E;
/// TUTK `MEDIA_CODEC_VIDEO_MJPEG` (`0x4F`).
pub const CODEC_MJPEG: u16 = 0x4F;
/// TUTK `MEDIA_CODEC_VIDEO_HEVC` (`0x50`).
pub const CODEC_HEVC: u16 = 0x50;

/// Public Kalay IOTC masters (same names as `IOTC_Initialize`).
pub const IOTC_MASTERS_GLOBAL: &[&str] = &[
    "m1.iotcplatform.com",
    "m2.iotcplatform.com",
    "m4.iotcplatform.com",
    "m5.iotcplatform.com",
    "us.iotcplatform.com",
];

pub const IOTC_MASTERS_CN: &[&str] = &[
    "m1.kalay.net.cn",
    "m2.kalay.net.cn",
    "cn.iotcplatform.com",
    "m1.iotcplatform.com",
];

/// UDP ports TUTK clients probe on IOTC masters (device call-home is 10000–19999).
const IOTC_QUERY_PORTS: &[u16] = &[80, 443, 8000, 10000, 10001, 8080];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TutkRegion {
    Us,
    Cn,
    Eu,
    Asia,
}

/// Studio / `TUTK_SDK_Set_Region` mapping from ttcode `region=`.
pub fn tutk_region(region: &str) -> TutkRegion {
    match region.trim().to_ascii_lowercase().as_str() {
        "cn" | "china" | "zh" => TutkRegion::Cn,
        "eu" | "europe" => TutkRegion::Eu,
        "asia" | "as" | "jp" | "kr" => TutkRegion::Asia,
        _ => TutkRegion::Us,
    }
}

pub fn iotc_masters(region: &str) -> &'static [&'static str] {
    match tutk_region(region) {
        TutkRegion::Cn => IOTC_MASTERS_CN,
        _ => IOTC_MASTERS_GLOBAL,
    }
}

/// TUTK `FRAMEINFO_t` prefix on `avRecvFrameData2`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AvFrameInfo {
    pub codec_id: u16,
    pub flags: u8,
    pub cam_index: u8,
}

impl AvFrameInfo {
    pub fn parse(bytes: &[u8]) -> Option<Self> {
        if bytes.len() < 4 {
            return None;
        }
        Some(Self {
            codec_id: u16::from_le_bytes([bytes[0], bytes[1]]),
            flags: bytes[2],
            cam_index: bytes[3],
        })
    }

    pub fn is_mjpeg(self) -> bool {
        self.codec_id == CODEC_MJPEG
    }

    pub fn is_avc(self) -> bool {
        self.codec_id == CODEC_H264 || self.codec_id == CODEC_HEVC
    }
}

/// JPEG payload from a TUTK AV sample (P1/A1 MJPEG). H.264/HEVC is skipped.
pub fn jpeg_from_av_sample(payload: &[u8]) -> Option<&[u8]> {
    if payload.len() >= 2 && payload[0] == 0xFF && payload[1] == 0xD8 {
        return Some(payload);
    }
    if let Some(info) = AvFrameInfo::parse(payload) {
        if info.is_mjpeg() {
            let rest = payload.get(16..)?;
            if rest.len() >= 2 && rest[0] == 0xFF && rest[1] == 0xD8 {
                return Some(rest);
            }
        }
    }
    None
}

pub fn is_avc_sample(payload: &[u8]) -> bool {
    if jpeg_from_av_sample(payload).is_some() {
        return false;
    }
    AvFrameInfo::parse(payload).is_some_and(AvFrameInfo::is_avc)
        || payload
            .first()
            .is_some_and(|&b| b == 0x00 || b == 0x65 || b == 0x67)
}

fn ttcode_error(err: &impl std::fmt::Display) -> String {
    ttcode_error_with_firmware(err, None)
}

fn ttcode_error_with_firmware(err: &impl std::fmt::Display, _firmware: Option<&str>) -> String {
    let text = err.to_string();
    if crate::cloud_api::cloud_error_is_rate_limited(&text) {
        format!(
            "ttcode: {text} Studio/Handy mint the same endpoint; Cloudflare 1015 is IP rate-limit, not a printer setting."
        )
    } else if text.contains("HTTP 403") || text.to_ascii_lowercase().contains("forbidden") {
        format!(
            "ttcode: {text}. Cloud Agora mint is POST /ttcode (Handy works off Wi‑Fi). 403 code 8 is iot-service forbidding this client/token for camera, not a printer LAN toggle."
        )
    } else {
        format!("ttcode: {text}")
    }
}

/// `POST .../ttcode` then native TUTK JPEG stream (or LAN `:6000` fallback if
/// `lan_code` is provided and native TUTK fails on a legacy MJPEG printer).
pub fn stream_ttcode_jpegs(
    api: &mut CloudApi,
    serial: &str,
    lan_code: &str,
    on_jpeg: impl FnMut(&[u8]) -> bool,
) -> Result<(), CameraError> {
    if serial.is_empty() {
        return Err(CameraError::Message(
            "cloud camera needs a device serial".into(),
        ));
    }
    let creds = api
        .with_retry(|api| api.mint_camera_creds(serial))
        .map_err(|err| CameraError::Message(ttcode_error(&err)))?;
    for_each_jpeg(&creds, lan_code, on_jpeg)
}

/// Mint `get_camera_url` then yield RGBA frames via native TUTK (H.264 via
/// `openh264` or MJPEG) or Agora.
pub fn stream_ttcode_frames(
    api: &mut CloudApi,
    serial: &str,
    lan_code: &str,
    firmware: Option<&str>,
    on_frame: impl FnMut(Frame) -> bool,
) -> Result<(), CameraError> {
    stream_ttcode_frames_with_readiness(api, serial, lan_code, firmware, None, None, on_frame)
}

/// Mint `get_camera_url`, optionally wait for `liveview.prepare` / `tutk_server`
/// readiness via `readiness_hook`, then yield decoded RGBA frames.
pub fn stream_ttcode_frames_with_readiness(
    api: &mut CloudApi,
    serial: &str,
    lan_code: &str,
    firmware: Option<&str>,
    lan_hint: Option<Ipv4Addr>,
    readiness_hook: Option<&mut dyn FnMut() -> TutkReadiness>,
    mut on_frame: impl FnMut(Frame) -> bool,
) -> Result<(), CameraError> {
    let cancelled = Arc::new(AtomicBool::new(false));
    stream_ttcode_frames_with_opts(
        api,
        serial,
        lan_code,
        firmware,
        lan_hint,
        TutkPathMode::Auto,
        &cancelled,
        readiness_hook,
        |frame, _stats| on_frame(frame),
    )
}

/// Mint `get_camera_url` and yield decoded RGBA frames + live transport/FEC stats,
/// honoring `path_mode` (`Auto` / `CloudOnly` / `RelayOnly`) and cooperative `cancelled`.
#[allow(clippy::too_many_arguments)]
pub fn stream_ttcode_frames_with_opts(
    api: &mut CloudApi,
    serial: &str,
    _lan_code: &str,
    firmware: Option<&str>,
    lan_hint: Option<Ipv4Addr>,
    path_mode: TutkPathMode,
    cancelled: &Arc<AtomicBool>,
    readiness_hook: Option<&mut dyn FnMut() -> TutkReadiness>,
    on_frame: impl FnMut(Frame, CameraFrameStats) -> bool,
) -> Result<(), CameraError> {
    if cancelled.load(Ordering::Relaxed) {
        return Ok(());
    }
    if serial.is_empty() {
        return Err(CameraError::Message(
            "cloud camera needs a device serial".into(),
        ));
    }
    let mut creds = api
        .with_retry(|api| api.mint_camera_creds_with(serial, firmware))
        .map_err(|err| CameraError::Message(ttcode_error_with_firmware(&err, firmware)))?;
    if cancelled.load(Ordering::Relaxed) {
        return Ok(());
    }
    if creds.device.is_empty() {
        creds.device = serial.to_string();
    }
    tracing::debug!(
        target: "elysian_protocol::cloud",
        proto = ?creds.proto,
        path_mode = ?path_mode,
        device = %crate::cloud_api::redact_id(&creds.device),
        has_channel = !creds.channel.is_empty(),
        has_token = !creds.token.is_empty(),
        "minted camera session"
    );
    match creds.proto {
        CameraProto::Agora => {
            crate::agora::stream_agora_frames_with_opts(&creds, cancelled, on_frame)
        }
        CameraProto::Tutk => {
            if let Some(hook) = readiness_hook {
                let status =
                    wait_for_tutk_ready(Duration::from_secs(5), Duration::from_millis(100), hook);
                tracing::debug!(
                    target: "elysian_protocol::tutk",
                    readiness = ?status,
                    "TUTK readiness wait complete"
                );
            }
            if cancelled.load(Ordering::Relaxed) {
                return Ok(());
            }
            stream_tutk_frames_with_opts(&creds, lan_hint, path_mode, cancelled, on_frame)
        }
    }
}

/// Open a `bambu:///tutk` or `bambu:///agora` session and yield JPEG payloads.
pub fn for_each_jpeg(
    creds: &CameraCreds,
    lan_code: &str,
    mut on_jpeg: impl FnMut(&[u8]) -> bool,
) -> Result<(), CameraError> {
    match creds.proto {
        CameraProto::Agora => crate::agora::stream_agora_frames(creds, |_| true),
        CameraProto::Tutk => tutk_recv_jpegs(creds, lan_code, &mut on_jpeg),
    }
}

fn tutk_recv_jpegs(
    creds: &CameraCreds,
    lan_code: &str,
    on_jpeg: &mut dyn FnMut(&[u8]) -> bool,
) -> Result<(), CameraError> {
    if creds.uid.is_empty() {
        return Err(CameraError::Message("TUTK uid/ttcode is empty".into()));
    }
    if creds.authkey.is_empty() || creds.passwd.is_empty() {
        return Err(CameraError::Message(
            "TUTK authkey/passwd missing from ttcode".into(),
        ));
    }
    match stream_tutk_jpegs(creds, None, on_jpeg) {
        Ok(()) => Ok(()),
        Err(tutk_err) => {
            if !lan_code.is_empty() && !tutk_err.to_string().contains("H.264") {
                if let Ok(peer) = iotc_locate(&creds.uid, &creds.authkey, &creds.region) {
                    if let Ok(mut stream) = JpegStream::connect(&peer.ip.to_string(), lan_code) {
                        loop {
                            let jpeg = stream.next_jpeg()?;
                            if !on_jpeg(&jpeg) {
                                return Ok(());
                            }
                        }
                    }
                }
            }
            Err(tutk_err)
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IotcPeer {
    pub ip: Ipv4Addr,
    pub port: u16,
}

impl std::fmt::Display for IotcPeer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}:{}", self.ip, self.port)
    }
}

/// Query Kalay masters for the device behind `uid` (IOTC_Connect_ByUIDEx lookup).
pub fn iotc_locate(uid: &str, authkey: &str, region: &str) -> Result<IotcPeer, CameraError> {
    let uid = uid.trim();
    if uid.is_empty() {
        return Err(CameraError::Message("empty TUTK uid".into()));
    }
    let query = iotc_uid_query(uid, authkey);
    let socket = UdpSocket::bind("0.0.0.0:0")?;
    socket.set_read_timeout(Some(Duration::from_millis(400)))?;
    socket.set_write_timeout(Some(Duration::from_secs(2)))?;
    let mut sent = 0usize;
    let mut last_dns = String::new();
    for host in iotc_masters(region) {
        let addrs = match (*host, 80u16).to_socket_addrs() {
            Ok(addrs) => addrs.collect::<Vec<_>>(),
            Err(err) => {
                last_dns = format!("{host}: {err}");
                continue;
            }
        };
        if addrs.is_empty() {
            last_dns = format!("{host}: no address");
            continue;
        }
        last_dns = format!("{host} -> {}", addrs[0]);
        for addr in addrs {
            let ip = match addr {
                SocketAddr::V4(v) => SocketAddr::V4(v),
                SocketAddr::V6(_) => continue,
            };
            for &port in IOTC_QUERY_PORTS {
                let dest = SocketAddr::new(ip.ip(), port);
                if socket.send_to(&query, dest).is_ok() {
                    sent += 1;
                }
            }
        }
    }
    if sent == 0 {
        return Err(CameraError::Message(format!(
            "TUTK IOTC masters unreachable ({last_dns})"
        )));
    }
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut buf = [0u8; 512];
    while Instant::now() < deadline {
        match socket.recv_from(&mut buf) {
            Ok((n, _from)) => {
                if n == 0 {
                    continue;
                }
                if let Some(peer) = parse_iotc_locate_reply(&buf[..n]) {
                    return Ok(peer);
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => break,
            Err(err) if err.kind() == std::io::ErrorKind::TimedOut => break,
            Err(err) => return Err(err.into()),
        }
    }
    Err(CameraError::Message(format!(
        "TUTK IOTC uid {uid} not in master replies ({sent} probes, last {last_dns})"
    )))
}

/// UID (+ authkey) query copied by public Kalay clients onto IOTC masters.
pub fn iotc_uid_query(uid: &str, authkey: &str) -> Vec<u8> {
    let mut pkt = Vec::with_capacity(48);
    pkt.extend_from_slice(&[0x01, 0x00]);
    let uid_b = uid.as_bytes();
    let n = uid_b.len().min(20);
    pkt.extend_from_slice(&uid_b[..n]);
    pkt.resize(2 + 20, 0);
    let key_b = authkey.as_bytes();
    let n = key_b.len().min(8);
    pkt.extend_from_slice(&key_b[..n]);
    pkt.resize(2 + 20 + 8, 0);
    pkt
}

fn parse_iotc_locate_reply(buf: &[u8]) -> Option<IotcPeer> {
    if buf.len() < 8 {
        return None;
    }
    for window in buf.windows(6) {
        if window[0] == 0 && window[1] == 0 {
            continue;
        }
        let ip = Ipv4Addr::new(window[0], window[1], window[2], window[3]);
        if ip.is_unspecified() || ip.is_multicast() || ip.is_broadcast() || ip.is_loopback() {
            continue;
        }
        let port = u16::from_be_bytes([window[4], window[5]]);
        if port == 0 {
            continue;
        }
        return Some(IotcPeer { ip, port });
    }
    None
}

pub fn append_device_query(mut url: String, serial: &str) -> String {
    let serial = serial.trim();
    if serial.is_empty() {
        return url;
    }
    url.push_str("&device=");
    url.push_str(&percent_encode_query(serial));
    url
}

// ============================================================================
// Off-LAN Remote File Browser over TUTK IOCtrl 0x3001 (reusing :6000 CTRL JSON)
// ============================================================================

fn connect_tutk_ctrl_ready(
    creds: &CameraCreds,
    lan_hint: Option<Ipv4Addr>,
    deadline: Instant,
    cancelled: &Arc<AtomicBool>,
) -> Result<TutkSession, CameraError> {
    if creds.proto != CameraProto::Tutk {
        return Err(CameraError::Message(
            "remote file browser over TUTK requires TUTK camera credentials".into(),
        ));
    }
    let params = TutkSessionParams::from_creds(creds, lan_hint)?;
    let mut sess = TutkSession::connect(params, TutkMode::Ctrl, cancelled)?;
    while !sess.is_ready() && Instant::now() < deadline && !cancelled.load(Ordering::Relaxed) {
        let step = deadline
            .saturating_duration_since(Instant::now())
            .min(Duration::from_millis(100));
        if step.is_zero() {
            break;
        }
        let _ = sess.next_frame(step, cancelled)?;
    }
    if !sess.is_ready() {
        return Err(CameraError::Message(
            "TUTK ctrl session did not become ready before timeout".into(),
        ));
    }
    Ok(sess)
}

fn parse_tutk_ctrl_json(reply: &TutkCtrlReply) -> Option<Value> {
    if reply.json.contains("4294967295") {
        return None;
    }
    serde_json::from_str::<Value>(&reply.json).ok()
}

fn recv_tutk_ctrl_matching(
    sess: &mut TutkSession,
    want_cmdtype: u32,
    want_seq: u32,
    deadline: Instant,
    cancelled: &AtomicBool,
) -> Result<(Value, Vec<u8>), CameraError> {
    while Instant::now() < deadline && !cancelled.load(Ordering::Relaxed) {
        let remain = deadline.saturating_duration_since(Instant::now());
        if remain.is_zero() {
            break;
        }
        let Some(frame) = sess.next_frame(remain, cancelled)? else {
            continue;
        };
        let reply = match TutkCtrlReply::parse(&frame.data) {
            Ok(r) => r,
            Err(_) => continue,
        };
        let Some(v) = parse_tutk_ctrl_json(&reply) else {
            continue;
        };
        if wire_cmdtype(&v) == Some(want_cmdtype)
            && (want_seq == 0 || wire_sequence(&v) == Some(want_seq))
        {
            return Ok((v, reply.binary));
        }
    }
    Err(CameraError::Message(format!(
        "TUTK ctrl reply timed out waiting for cmdtype={want_cmdtype} seq={want_seq}"
    )))
}

#[derive(Default)]
struct TutkDownloadAccum {
    data: Vec<u8>,
}

enum DownloadStep {
    Continue,
    Complete(DownloadOutcome),
}

impl TutkDownloadAccum {
    fn feed(&mut self, reply: &Value, chunk: &[u8]) -> Result<DownloadStep, CameraError> {
        let rc = wire_result(reply);
        if reply_has_mem_dl_param(reply) {
            if let Ok(param_v) = serde_json::from_slice::<Value>(chunk) {
                let param_rc = param_v.get("result").and_then(Value::as_i64).unwrap_or(0);
                if param_rc != 0 {
                    return Err(CameraError::Message(format!(
                        "TUTK FILE_DOWNLOAD mem_dl_param rejected (result={param_rc})"
                    )));
                }
            }
        } else if !chunk.is_empty() {
            self.data.extend_from_slice(chunk);
        }

        if rc == RESULT_CONTINUE {
            return Ok(DownloadStep::Continue);
        }
        if rc == RESULT_OK {
            if let Some(expect_total) = reply.pointer("/reply/total").and_then(Value::as_u64) {
                if self.data.len() as u64 != expect_total {
                    return Err(CameraError::Message(format!(
                        "TUTK download size mismatch: got {} want {}",
                        self.data.len(),
                        expect_total
                    )));
                }
            }
            let got_md5 = md5_hex(&self.data);
            if let Some(expect_md5) = reply
                .pointer("/reply/file_md5")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                if !got_md5.eq_ignore_ascii_case(expect_md5) {
                    return Err(CameraError::Message(format!(
                        "TUTK download md5 mismatch: got {got_md5} want {expect_md5}"
                    )));
                }
            }
            let reply_json = reply.get("reply").cloned().unwrap_or_else(|| reply.clone());
            return Ok(DownloadStep::Complete(DownloadOutcome {
                data: std::mem::take(&mut self.data),
                md5_lower: got_md5,
                wire_result: rc,
                reply_json,
            }));
        }
        Err(CameraError::Message(format!(
            "TUTK FILE_DOWNLOAD refused by printer (result={rc})"
        )))
    }
}

/// Query printer storage capabilities (`REQUEST_MEDIA_ABILITY`, `cmdtype=7`)
/// over an off-LAN TUTK `IO_TYPE_CTRL` (`0x3001`) session.
pub fn tutk_request_media_ability(
    creds: &CameraCreds,
    lan_hint: Option<Ipv4Addr>,
    timeout: Duration,
) -> Result<MediaAbility, CameraError> {
    let deadline = Instant::now() + timeout;
    let cancelled = Arc::new(AtomicBool::new(false));
    let mut sess = connect_tutk_ctrl_ready(creds, lan_hint, deadline, &cancelled)?;
    let seq = 1u32;
    let payload = wrap_ctrl_json(&build_media_ability_req(seq, 3));
    sess.send_ctrl(&payload)?;
    let (reply, _) = recv_tutk_ctrl_matching(
        &mut sess,
        CMD_REQUEST_MEDIA_ABILITY,
        seq,
        deadline,
        &cancelled,
    )?;
    parse_media_ability_reply(&reply).map_err(|e| CameraError::Message(e.to_string()))
}

/// List printer models / timelapses / videos (`LIST_INFO`, `cmdtype=1`) over
/// an off-LAN TUTK `IO_TYPE_CTRL` (`0x3001`) session.
pub fn tutk_list_files(
    creds: &CameraCreds,
    lan_hint: Option<Ipv4Addr>,
    file_type: &str,
    storage: &str,
    timeout: Duration,
) -> Result<Vec<FileEntry>, CameraError> {
    let deadline = Instant::now() + timeout;
    let cancelled = Arc::new(AtomicBool::new(false));
    let mut sess = connect_tutk_ctrl_ready(creds, lan_hint, deadline, &cancelled)?;
    let seq = 1u32;
    let payload = wrap_ctrl_json(&build_list_info_req(seq, file_type, storage));
    sess.send_ctrl(&payload)?;
    let (reply, _) = recv_tutk_ctrl_matching(&mut sess, CMD_LIST_INFO, seq, deadline, &cancelled)?;
    let entries =
        parse_list_info_reply(&reply, storage).map_err(|e| CameraError::Message(e.to_string()))?;
    Ok(filter_entries_by_storage(entries, storage))
}

/// Download a printer file or `mem:/26` bed preview JPEG (`FILE_DOWNLOAD`, `cmdtype=4`)
/// over an off-LAN TUTK `IO_TYPE_CTRL` (`0x3001`) session.
pub fn tutk_download_file(
    creds: &CameraCreds,
    lan_hint: Option<Ipv4Addr>,
    path_or_name: &str,
    timeout: Duration,
) -> Result<DownloadOutcome, CameraError> {
    if path_or_name.is_empty() {
        return Err(CameraError::Message("TUTK download: empty path".into()));
    }
    let deadline = Instant::now() + timeout;
    let cancelled = Arc::new(AtomicBool::new(false));
    let mut sess = connect_tutk_ctrl_ready(creds, lan_hint, deadline, &cancelled)?;
    let seq = 1u32;
    let mem_param = if path_or_name == PRINTER_PREVIEW_MEM_PATH {
        Some(build_mem_download_param(seq, ""))
    } else {
        None
    };
    let req = build_file_download_req(seq, path_or_name, 0, None, mem_param.as_ref().map(Vec::len));
    let payload = match mem_param.as_deref() {
        Some(p) => wrap_ctrl_json_with_binary(&req, p),
        None => wrap_ctrl_json(&req),
    };
    sess.send_ctrl(&payload)?;

    let mut acc = TutkDownloadAccum::default();
    loop {
        let (reply, chunk) =
            recv_tutk_ctrl_matching(&mut sess, CMD_FILE_DOWNLOAD, seq, deadline, &cancelled)?;
        match acc.feed(&reply, &chunk)? {
            DownloadStep::Continue => continue,
            DownloadStep::Complete(outcome) => return Ok(outcome),
        }
    }
}

/// Download an active project-file asset (`Metadata/pick_<N>.png`, `Metadata/slice_info.config`,
/// `Metadata/plate_<N>.png`, etc.) via `mem:/16` (`get_project_file`) over remote TUTK `0x3001`.
pub fn tutk_download_project_file(
    creds: &CameraCreds,
    lan_hint: Option<Ipv4Addr>,
    file_rel_path: &str,
    timeout: Duration,
) -> Result<DownloadOutcome, CameraError> {
    if file_rel_path.is_empty() {
        return Err(CameraError::Message(
            "TUTK project file download: empty file_rel_path".into(),
        ));
    }
    let deadline = Instant::now() + timeout;
    let cancelled = Arc::new(AtomicBool::new(false));
    let mut sess = connect_tutk_ctrl_ready(creds, lan_hint, deadline, &cancelled)?;
    let seq = 1u32;
    let mem_param = build_mem_download_param(seq, file_rel_path);
    let req = build_file_download_req(seq, PROJECT_FILE_MEM_PATH, 0, None, Some(mem_param.len()));
    let payload = wrap_ctrl_json_with_binary(&req, &mem_param);
    sess.send_ctrl(&payload)?;

    let mut acc = TutkDownloadAccum::default();
    loop {
        let (reply, chunk) =
            recv_tutk_ctrl_matching(&mut sess, CMD_FILE_DOWNLOAD, seq, deadline, &cancelled)?;
        match acc.feed(&reply, &chunk)? {
            DownloadStep::Continue => continue,
            DownloadStep::Complete(outcome) => return Ok(outcome),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ttcode_403_is_auth_not_lan_toggle() {
        let msg = ttcode_error_with_firmware(
            &"cloud: cloud HTTP 403: The specified resource is forbidden.",
            Some("01.02.00.00"),
        );
        assert!(msg.contains("403"));
        assert!(msg.contains("iot-service"));
        assert!(!msg.contains("LAN Only"));
        assert!(!msg.contains("HTTP 405"));
        let missing = ttcode_error(&"cloud: cloud HTTP 403: The specified resource is forbidden.");
        assert!(missing.contains("iot-service"));
        assert!(!missing.contains("LAN Only"));
    }

    #[test]
    fn ttcode_429_is_cloudflare_not_printer() {
        let msg = ttcode_error(
            &"cloud: cloud HTTP 429 (Cloudflare rate limit 1015). Wait a minute before Play; extra /ttcode retries make this worse.",
        );
        assert!(msg.contains("1015"));
        assert!(msg.contains("IP rate-limit"));
        assert!(!msg.contains("LAN Only"));
    }

    #[test]
    fn region_cn_uses_kalay_cn_masters() {
        assert_eq!(tutk_region("CN"), TutkRegion::Cn);
        assert!(iotc_masters("cn")
            .iter()
            .any(|h| h.contains("kalay.net.cn")));
        assert!(iotc_masters("us").contains(&"m1.iotcplatform.com"));
    }

    #[test]
    fn uid_query_pads_twenty_and_eight() {
        let q = iotc_uid_query("01234567890ABCDEF012", "01234567");
        assert_eq!(q.len(), 30);
        assert_eq!(&q[0..2], &[0x01, 0x00]);
        assert_eq!(&q[2..22], b"01234567890ABCDEF012");
        assert_eq!(&q[22..30], b"01234567");
    }

    #[test]
    fn jpeg_sample_is_soi() {
        let jpeg = [0xFF, 0xD8, 0xFF, 0xD9];
        assert_eq!(jpeg_from_av_sample(&jpeg).unwrap(), &jpeg);
        assert!(!is_avc_sample(&jpeg));
    }

    #[test]
    fn mjpeg_frameinfo_prefix() {
        let mut buf = vec![0u8; 16];
        buf[0..2].copy_from_slice(&CODEC_MJPEG.to_le_bytes());
        buf.extend_from_slice(&[0xFF, 0xD8, 0x00]);
        assert_eq!(jpeg_from_av_sample(&buf).unwrap(), &[0xFF, 0xD8, 0x00][..]);
    }

    #[test]
    fn h264_frameinfo_is_avc() {
        let mut buf = vec![0u8; 16];
        buf[0..2].copy_from_slice(&CODEC_H264.to_le_bytes());
        buf.extend_from_slice(&[0x00, 0x00, 0x00, 0x01, 0x67]);
        assert!(is_avc_sample(&buf));
        assert!(jpeg_from_av_sample(&buf).is_none());
    }

    #[test]
    fn empty_uid_errors_before_udp() {
        let creds = CameraCreds {
            proto: CameraProto::Tutk,
            uid: String::new(),
            authkey: "k".into(),
            passwd: "p".into(),
            region: "us".into(),
            ..CameraCreds::default()
        };
        let err = for_each_jpeg(&creds, "", |_| true).unwrap_err();
        assert!(err.to_string().contains("uid"));
    }

    #[test]
    fn agora_is_not_jpeg_tutk() {
        let creds = CameraCreds {
            proto: CameraProto::Agora,
            authkey: "ak".into(),
            region: "us".into(),
            channel: "ch".into(),
            app_id: "app".into(),
            token: "tok".into(),
            ..CameraCreds::default()
        };
        let err = for_each_jpeg(&creds, "", |_| true).unwrap_err();
        assert!(err.to_string().contains("agora rtc"));
        assert!(err.to_string().contains("joinChannelEx"));
        let err = crate::agora::RtcSession::prepare(
            &crate::agora::AgoraJoin::from_creds(&creds).unwrap(),
        )
        .unwrap()
        .engine_steps();
        assert!(err.contains(&"joinChannelEx"));
        assert!(err.contains(&"registerVideoEncodedFrameObserver"));
    }

    #[test]
    fn locate_reply_picks_ipv4_port() {
        let mut buf = vec![0u8; 8];
        buf[0..4].copy_from_slice(&[192, 168, 1, 9]);
        buf[4..6].copy_from_slice(&32761u16.to_be_bytes());
        let peer = parse_iotc_locate_reply(&buf).unwrap();
        assert_eq!(peer.ip, Ipv4Addr::new(192, 168, 1, 9));
        assert_eq!(peer.port, 32761);
    }

    #[test]
    fn session_params_normalize_uid_and_region() {
        let creds = CameraCreds {
            proto: CameraProto::Tutk,
            uid: "01234567890abcdef012".into(),
            authkey: "abcd1234".into(),
            passwd: "pw".into(),
            region: "North America".into(),
            ..CameraCreds::default()
        };
        let p = TutkSessionParams::from_creds(&creds, None).unwrap();
        assert_eq!(p.uid, "01234567890ABCDEF012");
        assert_eq!(p.region, "us");
        assert_eq!(p.relay_id, "01234567890ABCDEF012");
    }

    #[test]
    fn tutk_download_accum_handles_mem_param_and_continue_chunks() {
        let body = b"\xff\xd8\xff\xe0HELLO_TUTK_JPEG\xff\xd9";
        let md5 = md5_hex(body);
        let mut acc = TutkDownloadAccum::default();

        let f1 = serde_json::json!({
            "cmdtype": CMD_FILE_DOWNLOAD,
            "sequence": 1,
            "result": RESULT_CONTINUE,
            "reply": {"mem_dl_param_size": 12, "total": body.len(), "size": 0}
        });
        assert!(matches!(
            acc.feed(&f1, br#"{"result":0}"#).unwrap(),
            DownloadStep::Continue
        ));

        let f2 = serde_json::json!({
            "cmdtype": CMD_FILE_DOWNLOAD,
            "sequence": 1,
            "result": RESULT_CONTINUE,
            "reply": {"offset": 0, "size": 10, "total": body.len()}
        });
        assert!(matches!(
            acc.feed(&f2, &body[..10]).unwrap(),
            DownloadStep::Continue
        ));

        let f3 = serde_json::json!({
            "cmdtype": CMD_FILE_DOWNLOAD,
            "sequence": 1,
            "result": RESULT_OK,
            "reply": {"offset": 10, "size": body.len() - 10, "total": body.len(), "file_md5": md5}
        });
        match acc.feed(&f3, &body[10..]).unwrap() {
            DownloadStep::Complete(out) => {
                assert_eq!(out.data, body);
                assert_eq!(out.md5_lower, md5);
            }
            DownloadStep::Continue => panic!("expected complete"),
        }
    }

    #[test]
    fn path_mode_cloud_and_relay_clear_lan_hint() {
        let creds = CameraCreds {
            proto: CameraProto::Tutk,
            uid: "01234567890ABCDEF012".into(),
            authkey: "abcd1234".into(),
            passwd: "pw".into(),
            region: "us".into(),
            ..CameraCreds::default()
        };
        let hint = Some(Ipv4Addr::new(192, 168, 1, 165));
        let auto = TutkSessionParams::from_creds(&creds, hint).unwrap();
        assert_eq!(auto.lan_hint, hint);
        assert_eq!(auto.path_mode, TutkPathMode::Auto);

        let cloud = TutkSessionParams::from_creds(&creds, hint)
            .unwrap()
            .with_path_mode(TutkPathMode::CloudOnly);
        assert_eq!(cloud.lan_hint, None);
        assert_eq!(cloud.path_mode, TutkPathMode::CloudOnly);

        let relay = TutkSessionParams::from_creds(&creds, hint)
            .unwrap()
            .with_path_mode(TutkPathMode::RelayOnly);
        assert_eq!(relay.lan_hint, None);
        assert_eq!(relay.path_mode, TutkPathMode::RelayOnly);
    }

    #[test]
    fn parse_tutk_server_ready_accepts_succeed_and_success() {
        assert_eq!(
            parse_tutk_server_ready(r#"{"liveview":{"command":"prepare","result":"succeed"}}"#),
            TutkReadiness::Ready
        );
        assert_eq!(
            parse_tutk_server_ready(r#"{"liveview":{"command":"prepare","result":"success"}}"#),
            TutkReadiness::Ready
        );
        assert_eq!(
            parse_tutk_server_ready(r#"{"print":{"ipcam":{"tutk_server":"enable"}}}"#),
            TutkReadiness::Ready
        );
        assert_eq!(
            parse_tutk_server_ready(r#"{"print":{"ipcam":{"tutk_server":"disable"}}}"#),
            TutkReadiness::Disabled
        );
    }

    #[test]
    #[ignore]
    fn live_cloud_camera_diag() {
        use crate::cloud::load_cloud_session;
        use crate::cloud_api::camera_serial_from_bind;
        use crate::credentials::default_config_dir;
        use std::sync::atomic::AtomicBool;
        use std::sync::Arc;

        let dir = default_config_dir();
        let session = load_cloud_session(&dir).expect("load cloud session");
        let mut api = CloudApi::new(
            &session.region,
            &session.access_token,
            &session.refresh_token,
        )
        .with_user_id(&session.user_id);
        let devs = api.with_retry(|a| a.list_devices()).expect("list_devices");
        let serial = camera_serial_from_bind(&session.serial, &devs);
        let fw = devs
            .iter()
            .find(|d| d.dev_id == serial)
            .map(|d| d.dev_ver.clone())
            .unwrap_or_default();
        let redacted = if serial.len() >= 4 {
            format!("{}***", &serial[..4])
        } else {
            "***".into()
        };
        eprintln!("Target printer: {redacted} fw={fw} devices={}", devs.len());

        let creds = api
            .with_retry(|a| {
                a.mint_camera_creds_with(
                    &serial,
                    if fw.is_empty() {
                        None
                    } else {
                        Some(fw.as_str())
                    },
                )
            })
            .expect("mint_camera_creds_with");
        eprintln!(
            "Default ttcode: proto={:?} region={} uid_len={} authkey_len={} passwd_len={}",
            creds.proto,
            creds.region,
            creds.uid.len(),
            creds.authkey.len(),
            creds.passwd.len(),
        );

        std::thread::sleep(Duration::from_millis(1200));

        for (label, mode) in [
            ("TEST 1: Auto (LAN+Cloud race)", TutkPathMode::Auto),
            (
                "TEST 2: Forced Pure Cloud (CloudOnly, no LAN :32761)",
                TutkPathMode::CloudOnly,
            ),
            (
                "TEST 3: Forced Pure Cloud Relay (RelayOnly, :3478 only)",
                TutkPathMode::RelayOnly,
            ),
        ] {
            eprintln!("\n=== {label} (5s continuous) ===");
            let t0 = Instant::now();
            let cancel = Arc::new(AtomicBool::new(false));
            let mut decoded = 0usize;
            let mut first_t = None;
            let mut last_res = (0u32, 0u32);
            let mut last_stats = CameraFrameStats::default();
            let res = stream_tutk_frames_with_opts(&creds, None, mode, &cancel, |frame, stats| {
                decoded += 1;
                last_res = (frame.width, frame.height);
                last_stats = stats;
                if first_t.is_none() {
                    first_t = Some(t0.elapsed().as_secs_f64());
                }
                t0.elapsed() < Duration::from_secs(6) && decoded < 150
            });
            let elapsed = t0.elapsed().as_secs_f64();
            let fps = first_t
                .map(|ft| decoded as f64 / (elapsed - ft).max(0.05))
                .unwrap_or(0.0);
            eprintln!(
                "  result={res:?} total={elapsed:.2}s first_frame={first_t:?}s decoded={decoded} res={}x{} transport={:?} fps={fps:.1} fec_rec={} fec_lost={} dropped={}",
                last_res.0,
                last_res.1,
                last_stats.transport,
                last_stats.fec_recovered,
                last_stats.fec_lost,
                last_stats.frames_dropped,
            );
            assert!(res.is_ok(), "{label} failed: {res:?}");
            assert!(
                decoded >= 30,
                "{label} delivered only {decoded} frames (need >= 30)"
            );
            if mode == TutkPathMode::RelayOnly {
                assert_eq!(
                    last_stats.transport,
                    Some(crate::camera::CameraTransport::TutkRelay),
                    "RelayOnly must traverse :3478 relay"
                );
            }
            if mode == TutkPathMode::CloudOnly {
                assert!(
                    matches!(
                        last_stats.transport,
                        Some(
                            crate::camera::CameraTransport::TutkP2p
                                | crate::camera::CameraTransport::TutkRelay
                        )
                    ),
                    "CloudOnly must not use LAN broadcast"
                );
            }
            std::thread::sleep(Duration::from_millis(600));
        }
    }
}
