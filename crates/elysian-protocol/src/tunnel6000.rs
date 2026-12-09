//! LAN TCP `:6000` TLS `BambuTunnelLocal` client (file browser CTRL & `ft_*` transfers).
//!
//! Wire format matches stock `BambuTunnelLocal` and ClusterM/open-bamboo-networking
//! `src/tunnel_local.cpp`, `src/tunnel_upload.cpp`, and `tools/bambu6000_client.py`:
//! - 16-byte LE frame header: `payload_len (u32) | magic (u32) | seq (u32) | reserved (u32)`
//! - Subchannel `0x01` (`0x0101013f`): 16-byte NUL-padded ASCII login (`username[8] || access_code[8]`)
//! - Subchannel `0x02` (`0x0102013f`): `mtype=12291` (`0x3003`) setup, then `mtype=12289` (`0x3001`) CTRL RPC
//! - Binary payloads follow JSON after `\n\n` (or `\r\n\r\n` on some replies).

use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::Duration;

use rustls::{ClientConnection, StreamOwned};
use serde_json::{json, Value};
use thiserror::Error;

use crate::cloud_api::{md5_hex, SLICER_CLIENT_VERSION};
use crate::credentials::{default_config_dir, load_device_cert};
use crate::tls::{lan_client_config, lan_pinned_client_config, server_name, TlsError};

pub const LAN_TUNNEL_PORT: u16 = 6000;

/// Client -> printer subchannel 0x01 login frame magic.
pub const MAGIC_LOGIN_CLIENT: u32 = 0x0101_013f;
/// Printer -> client subchannel 0x01 login ack magic.
pub const MAGIC_LOGIN_SERVER: u32 = 0x0001_013f;
/// Client -> printer subchannel 0x02 CTRL setup / RPC magic.
pub const MAGIC_CTRL_CLIENT: u32 = 0x0102_013f;
/// Printer -> client subchannel 0x02 CTRL reply / data stream magic.
pub const MAGIC_CTRL_SERVER: u32 = 0x0002_013f;
/// Printer -> client reject magic (e.g. wrong 0x3000 MJPEG auth sent on :6000).
pub const MAGIC_LIVEVIEW_REJECT: u32 = 0x0003_013f;

/// Outer `mtype` for `StartStreamEx` CTRL channel setup (`0x3003`).
pub const MTYPE_CTRL_SETUP: u32 = 12291;
/// Outer/inner `mtype` for CTRL JSON RPC (`0x3001`).
pub const MTYPE_CTRL_JSON: u32 = 12289;

/// CTRL `cmdtype` values from Studio `PrinterFileSystem.h`.
pub const CMD_LIST_INFO: u32 = 0x0001;
pub const CMD_SUB_FILE: u32 = 0x0002;
pub const CMD_FILE_DEL: u32 = 0x0003;
pub const CMD_FILE_DOWNLOAD: u32 = 0x0004;
pub const CMD_FILE_UPLOAD: u32 = 0x0005;
pub const CMD_REQUEST_MEDIA_ABILITY: u32 = 0x0007;
pub const CMD_LIST_CHANGE_NOTIFY: u32 = 0x0100;
pub const CMD_LIST_RESYNC_NOTIFY: u32 = 0x0101;
pub const CMD_TASK_CANCEL: u32 = 0x1000;

/// CTRL reply `result` codes.
pub const RESULT_OK: i32 = 0;
pub const RESULT_CONTINUE: i32 = 1;
pub const RESULT_ERROR_JSON: i32 = 2;
pub const RESULT_FILE_READ_WRITE_ERR: i32 = 14;
pub const RESULT_FILE_CHECK_ERR: i32 = 15;
pub const RESULT_STORAGE_UNAVAILABLE: i32 = 17;
pub const RESULT_FILE_EXIST: i32 = 19;

/// Upper bound on firmware-requested upload chunk size (64 MiB).
pub const MAX_CHUNK_SIZE_KB: u32 = 64 * 1024;
/// Raw `SUB_FILE` frame limit enforced by firmware (256 KiB).
pub const MAX_RAW_SUB_FILE_PAYLOAD: usize = 256 * 1024;
/// H2C/H2D `/userdata/model/history/` eMMC ring capacity (uploads evict oldest).
pub const H2C_EMMC_HISTORY_RING_CAP: usize = 8;
/// MQTT `print.fun` bit 31: printer supports `:6000` eMMC upload + `brtc://emmc/`.
pub const FUN_BIT_BRTC_EMMC: u32 = 31;
/// MQTT `print.fun2` bit 17: printer allows `:6000` reads of `/userdata/model/...`.
pub const FUN2_BIT_INTERNAL_MODEL_READ: u32 = 17;
/// In-memory Printer Preview JPEG path for `FILE_DOWNLOAD` (idle camera snapshot; `cfg` bit 42).
pub const PRINTER_PREVIEW_MEM_PATH: &str = "mem:/26";
/// In-memory active project-file asset path for `FILE_DOWNLOAD` (`get_project_file`, Skip Objects & plate metadata).
pub const PROJECT_FILE_MEM_PATH: &str = "mem:/16";
/// Maximum objects on a single plate supported by Bambu Skip Objects (`PartSkipDialog.cpp:904`).
pub const SKIP_OBJECTS_MAX_COUNT: usize = 64;
/// CTRL reply `FILE_SIZE_ERR` (`PrinterFileSystem.h:59`).
pub const RESULT_FILE_SIZE_ERR: i32 = 12;

#[derive(Debug, Error)]
pub enum Tunnel6000Error {
    #[error("tunnel6000: {0}")]
    Message(String),
    #[error("tunnel6000: printer refused command (cmdtype={cmdtype}, result={result})")]
    WireError { cmdtype: u32, result: i32 },
    #[error("tunnel6000: internal model reads under /userdata/model/ are unsupported by this firmware (fun2 bit 17=0)")]
    InternalModelReadUnsupported,
    #[error("tunnel6000: transfer cancelled")]
    Cancelled,
    #[error("tunnel6000: download integrity mismatch ({0})")]
    Integrity(String),
    #[error(transparent)]
    Tls(#[from] TlsError),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
}

/// 16-byte little-endian `:6000` frame header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameHeader {
    pub payload_len: u32,
    pub magic: u32,
    pub seq: u32,
    pub reserved: u32,
}

/// Build the 16-byte LE `:6000` frame header.
pub fn build_frame_header(payload_len: u32, magic: u32, seq: u32) -> [u8; 16] {
    let mut hdr = [0u8; 16];
    hdr[0..4].copy_from_slice(&payload_len.to_le_bytes());
    hdr[4..8].copy_from_slice(&magic.to_le_bytes());
    hdr[8..12].copy_from_slice(&seq.to_le_bytes());
    hdr[12..16].copy_from_slice(&0u32.to_le_bytes());
    hdr
}

/// Parse a 16-byte LE `:6000` frame header.
pub fn parse_frame_header(data: &[u8]) -> Option<FrameHeader> {
    if data.len() < 16 {
        return None;
    }
    Some(FrameHeader {
        payload_len: u32::from_le_bytes([data[0], data[1], data[2], data[3]]),
        magic: u32::from_le_bytes([data[4], data[5], data[6], data[7]]),
        seq: u32::from_le_bytes([data[8], data[9], data[10], data[11]]),
        reserved: u32::from_le_bytes([data[12], data[13], data[14], data[15]]),
    })
}

/// Build the 16-byte subchannel `0x01` login payload (`username[8] || access_code[8]`, NUL-padded).
pub fn build_login_payload(username: &str, access_code: &str) -> [u8; 16] {
    let mut out = [0u8; 16];
    let u = username.as_bytes();
    let ulen = u.len().min(8);
    out[..ulen].copy_from_slice(&u[..ulen]);
    let c = access_code.as_bytes();
    let clen = c.len().min(8);
    out[8..8 + clen].copy_from_slice(&c[..clen]);
    out
}

/// Build the subchannel `0x02` `StartStreamEx` (`mtype=12291`) setup JSON payload.
///
/// Includes the trailing `\n\n` observed in stock `libBambuSource.so` `.rodata` `0x3efd10`:
/// `{"sequence":0,"mtype":%d,"req":{"t_av":%d,"mtype":%d,"peer_t":%d,"pid":"%s","ver":"%s"}}\n\n`.
pub fn build_ctrl_setup_json(pid: &str, client_ver: &str, t_av: u32) -> String {
    let ver = if client_ver.is_empty() {
        SLICER_CLIENT_VERSION
    } else {
        client_ver
    };
    let mut s = json!({
        "sequence": 0,
        "mtype": MTYPE_CTRL_SETUP,
        "req": {
            "t_av": t_av,
            "mtype": MTYPE_CTRL_JSON,
            "peer_t": 3,
            "pid": pid,
            "ver": ver,
        }
    })
    .to_string();
    s.push_str("\n\n");
    s
}

/// Ensure a CTRL JSON object carries `"mtype": 12289` and serialize it to UTF-8 bytes.
pub fn wrap_ctrl_json(obj: &Value) -> Vec<u8> {
    let mut wrapped = obj.clone();
    if let Some(map) = wrapped.as_object_mut() {
        map.entry("mtype".to_string())
            .or_insert_with(|| json!(MTYPE_CTRL_JSON));
    }
    serde_json::to_vec(&wrapped).unwrap_or_default()
}

/// Serialize a CTRL JSON object followed by `\n\n` and raw binary payload.
pub fn wrap_ctrl_json_with_binary(obj: &Value, bin: &[u8]) -> Vec<u8> {
    let mut out = wrap_ctrl_json(obj);
    if !bin.is_empty() {
        out.extend_from_slice(b"\n\n");
        out.extend_from_slice(bin);
    }
    out
}

/// Consume all complete framed messages from `data`, returning `(frames, bytes_consumed)`.
pub fn consume_frames(data: &[u8]) -> (Vec<(FrameHeader, Vec<u8>)>, usize) {
    let mut out = Vec::new();
    let mut i = 0usize;
    while i + 16 <= data.len() {
        let Some(hdr) = parse_frame_header(&data[i..]) else {
            break;
        };
        let frame_len = match 16usize.checked_add(hdr.payload_len as usize) {
            Some(n) => n,
            None => break,
        };
        if i + frame_len > data.len() {
            break;
        }
        let body = data[i + 16..i + frame_len].to_vec();
        out.push((hdr, body));
        i += frame_len;
    }
    (out, i)
}

/// Split a frame body into `(json_prefix, binary_tail)`.
///
/// Only skips explicit `\n\n` or `\r\n\r\n` separators after the closing `}` so
/// leading spaces/newlines inside binary file chunks are never corrupted.
pub fn split_json_prefix(data: &[u8]) -> Option<(&[u8], &[u8])> {
    if data.first() != Some(&b'{') {
        return None;
    }
    let mut depth = 0i32;
    let mut in_str = false;
    let mut esc = false;
    let mut end_idx = None;
    for (i, &b) in data.iter().enumerate() {
        if in_str {
            if esc {
                esc = false;
            } else if b == b'\\' {
                esc = true;
            } else if b == b'"' {
                in_str = false;
            }
            continue;
        }
        match b {
            b'"' => in_str = true,
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    end_idx = Some(i + 1);
                    break;
                }
            }
            _ => {}
        }
    }
    let jend = end_idx?;
    let mut bin_start = jend;
    if data.get(jend..jend + 2) == Some(b"\n\n") {
        bin_start = jend + 2;
    } else if data.get(jend..jend + 4) == Some(b"\r\n\r\n") {
        bin_start = jend + 4;
    }
    Some((&data[..jend], &data[bin_start..]))
}

/// Check bit `bit_idx` in a variable-length hex capability bitmask (such as MQTT `print.fun` or `print.fun2`).
pub fn hex_capability_bit(hex_str: &str, bit_idx: u32) -> bool {
    let trimmed = hex_str
        .trim()
        .trim_start_matches("0x")
        .trim_start_matches("0X");
    if trimmed.is_empty() {
        return false;
    }
    let nibble_from_right = (bit_idx / 4) as usize;
    let bit_in_nibble = bit_idx % 4;
    let bytes = trimmed.as_bytes();
    if nibble_from_right >= bytes.len() {
        return false;
    }
    let ch = bytes[bytes.len() - 1 - nibble_from_right];
    let val = match ch {
        b'0'..=b'9' => ch - b'0',
        b'a'..=b'f' => ch - b'a' + 10,
        b'A'..=b'F' => ch - b'A' + 10,
        _ => return false,
    };
    (val & (1 << bit_in_nibble)) != 0
}

/// True when MQTT `print.fun` bit 31 is set (supports `:6000` eMMC upload + `brtc://emmc/`).
pub fn fun_supports_brtc_emmc(fun_hex: &str) -> bool {
    hex_capability_bit(fun_hex, FUN_BIT_BRTC_EMMC)
}

/// True when MQTT `print.fun2` bit 17 is set (supports `:6000` `SUB_FILE` / `FILE_DOWNLOAD` on `/userdata/model/`).
pub fn fun2_supports_internal_model_read(fun2_hex: &str) -> bool {
    hex_capability_bit(fun2_hex, FUN2_BIT_INTERNAL_MODEL_READ)
}

/// True when a path targets the printer's internal model tree (`/userdata/model/...`).
pub fn is_internal_model_path(path: &str) -> bool {
    let base = path.split('#').next().unwrap_or(path);
    base.starts_with("/userdata/model/")
}

/// Normalize storage aliases (`internal` -> `emmc`, `usb` -> `udisk`, `sd` -> `sdcard`).
pub(crate) fn normalize_storage_label(storage: &str) -> String {
    match storage.trim().to_ascii_lowercase().as_str() {
        "internal" => "emmc".to_string(),
        "usb" => "udisk".to_string(),
        "sd" => "sdcard".to_string(),
        other => other.to_string(),
    }
}

/// Infer a file entry's actual storage medium from its absolute printer path.
///
/// H2C / NP firmware often returns `/userdata/model/...` eMMC entries even when
/// `LIST_INFO` was queried with `storage: "udisk"`. Inspecting the path prefix
/// prevents eMMC files from being mislabeled as USB/SD entries.
pub fn infer_storage_from_path(path: &str, fallback: &str) -> String {
    let base = path.split('#').next().unwrap_or(path).trim();
    if base.starts_with("/userdata/") || base.starts_with("/data/") {
        return "emmc".to_string();
    }
    if base.starts_with("/mnt/udisk/")
        || base.starts_with("/udisk/")
        || base.starts_with("/media/usb")
    {
        return "udisk".to_string();
    }
    if base.starts_with("/mnt/sdcard/") || base.starts_with("/sdcard/") {
        return "sdcard".to_string();
    }
    normalize_storage_label(fallback)
}

/// Filter `FileEntry` records to the requested storage when a specific storage
/// (neither empty nor `"all"`) was asked for.
pub fn filter_entries_by_storage(
    entries: Vec<FileEntry>,
    requested_storage: &str,
) -> Vec<FileEntry> {
    let want = normalize_storage_label(requested_storage);
    if want.is_empty() || want == "all" {
        return entries;
    }
    entries
        .into_iter()
        .filter(|e| {
            let actual = infer_storage_from_path(&e.path, &e.storage);
            actual.is_empty() || actual.eq_ignore_ascii_case(&want)
        })
        .collect()
}

/// Build the `brtc://emmc/<name>` URL for MQTT `project_file` after a `:6000` `emmc` upload.
pub fn brtc_emmc_url(remote_name: &str) -> String {
    format!("brtc://emmc/{}", remote_name.trim_start_matches('/'))
}

/// Build the `brtc://<storage>/<name>` URL for MQTT `project_file`.
pub fn brtc_storage_url(storage: &str, remote_name: &str) -> String {
    let storage = if storage.is_empty() { "emmc" } else { storage };
    format!("brtc://{storage}/{}", remote_name.trim_start_matches('/'))
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MediaAbility {
    pub api_version: u32,
    pub storage: Vec<String>,
    pub upload_storage: Vec<String>,
    pub allow_internal_model_download: Option<bool>,
}

impl MediaAbility {
    /// Preferred writable storage targets (`upload_storage`, falling back to `storage`).
    pub fn writable_storages(&self) -> &[String] {
        if !self.upload_storage.is_empty() {
            &self.upload_storage
        } else {
            &self.storage
        }
    }

    pub fn has_storage(&self, target: &str) -> bool {
        self.storage.iter().any(|s| s.eq_ignore_ascii_case(target))
            || self
                .upload_storage
                .iter()
                .any(|s| s.eq_ignore_ascii_case(target))
    }

    pub fn has_emmc(&self) -> bool {
        self.has_storage("emmc")
    }

    pub fn has_udisk(&self) -> bool {
        self.has_storage("udisk")
    }

    pub fn has_sdcard(&self) -> bool {
        self.has_storage("sdcard")
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FileEntry {
    pub name: String,
    pub path: String,
    pub size: u64,
    pub time: i64,
    pub date: String,
    pub storage: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubFileEntry {
    pub path: String,
    pub mimetype: String,
    pub thumbnail: String,
    pub zip: bool,
    pub data: Vec<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UploadInitReply {
    pub result: i32,
    pub chunk_size_kb: u32,
    pub offset: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UploadOutcome {
    pub bytes: u64,
    pub md5_lower: String,
    pub remote_name: String,
    pub storage: String,
    pub brtc_url: String,
    pub wire_result: i32,
}

#[derive(Debug, Clone, PartialEq)]
pub struct DownloadOutcome {
    pub data: Vec<u8>,
    pub md5_lower: String,
    pub wire_result: i32,
    pub reply_json: Value,
}

// ---------------------------------------------------------------------------
// CTRL JSON request builders & response parsers
// ---------------------------------------------------------------------------

pub fn build_media_ability_req(seq: u32, api_version: u32) -> Value {
    let ver = if api_version == 0 { 3 } else { api_version };
    json!({
        "cmdtype": CMD_REQUEST_MEDIA_ABILITY,
        "sequence": seq,
        "req": {
            "peer": "studio",
            "peer_t": 3,
            "api_version": ver,
        }
    })
}

pub fn parse_media_ability_reply(root: &Value) -> Result<MediaAbility, Tunnel6000Error> {
    let result = wire_result(root);
    if result != RESULT_OK {
        return Err(Tunnel6000Error::WireError {
            cmdtype: CMD_REQUEST_MEDIA_ABILITY,
            result,
        });
    }
    let reply = root
        .get("reply")
        .and_then(Value::as_object)
        .ok_or_else(|| Tunnel6000Error::Message("media_ability reply missing object".into()))?;
    let api_version = reply
        .get("api_version")
        .and_then(Value::as_u64)
        .unwrap_or(2) as u32;

    let read_arr = |obj: &serde_json::Map<String, Value>, key: &str| -> Vec<String> {
        obj.get(key)
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default()
    };

    let mut storage = read_arr(reply, "storage");
    if storage.is_empty() {
        storage = read_arr(reply, "storage_list");
    }
    if storage.is_empty() {
        storage = read_arr(reply, "storages");
    }
    let mut upload_storage = read_arr(reply, "upload_storage");

    if storage.is_empty() && upload_storage.is_empty() {
        if let Some(ab) = reply.get("ability").and_then(Value::as_object) {
            storage = read_arr(ab, "storage");
            upload_storage = read_arr(ab, "upload_storage");
        }
    }

    let allow_internal_model_download = reply
        .get("allow_internal_model_download")
        .and_then(Value::as_bool);

    Ok(MediaAbility {
        api_version,
        storage,
        upload_storage,
        allow_internal_model_download,
    })
}

pub fn build_list_info_req(seq: u32, file_type: &str, storage: &str) -> Value {
    let mut req = serde_json::Map::new();
    req.insert("type".into(), json!(file_type));
    req.insert("api_version".into(), json!(2));
    req.insert("notify".into(), json!("DETAIL"));
    // On H2C/X2D/P2S firmware, omitting `storage` lists external media (`/media/usb0/...`),
    // whereas passing `"udisk"`/`"sdcard"` paradoxically returns internal `/userdata/model/...`.
    // Passing `"internal"` lists internal eMMC for both models and timelapses.
    match storage.trim().to_ascii_lowercase().as_str() {
        "" | "all" | "external" | "udisk" | "usb" | "sdcard" | "sd" => {}
        "emmc" | "internal" => {
            req.insert("storage".into(), json!("internal"));
        }
        other => {
            req.insert("storage".into(), json!(other));
        }
    }
    json!({
        "cmdtype": CMD_LIST_INFO,
        "sequence": seq,
        "req": Value::Object(req),
    })
}

pub fn parse_list_info_reply(root: &Value, storage: &str) -> Result<Vec<FileEntry>, Tunnel6000Error> {
    let result = wire_result(root);
    if result != RESULT_OK && result != RESULT_CONTINUE {
        return Err(Tunnel6000Error::WireError {
            cmdtype: CMD_LIST_INFO,
            result,
        });
    }
    let Some(items) = root.pointer("/reply/file_lists").and_then(Value::as_array) else {
        return Ok(Vec::new());
    };
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let name = obj
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let path = obj
            .get("path")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let size = obj.get("size").and_then(Value::as_u64).unwrap_or(0);
        let time = obj.get("time").and_then(Value::as_i64).unwrap_or(0);
        let date = obj
            .get("date")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let inferred_storage = infer_storage_from_path(&path, storage);
        out.push(FileEntry {
            name,
            path,
            size,
            time,
            date,
            storage: inferred_storage,
        });
    }
    Ok(out)
}

pub fn build_sub_file_req(seq: u32, paths: &[&str], storage: &str, zip: bool) -> Value {
    let mut req = serde_json::Map::new();
    req.insert("paths".into(), json!(paths));
    req.insert("api_version".into(), json!(2));
    req.insert("peer".into(), json!("studio"));
    if zip {
        req.insert("zip".into(), json!(true));
    }
    if !storage.is_empty() {
        req.insert("storage".into(), json!(storage));
    }
    json!({
        "cmdtype": CMD_SUB_FILE,
        "sequence": seq,
        "req": Value::Object(req),
    })
}

pub fn build_file_del_req(seq: u32, paths: &[&str], storage: &str) -> Value {
    let mut req = serde_json::Map::new();
    req.insert("paths".into(), json!(paths));
    if !storage.is_empty() {
        req.insert("storage".into(), json!(storage));
    }
    json!({
        "cmdtype": CMD_FILE_DEL,
        "sequence": seq,
        "req": Value::Object(req),
    })
}

pub fn build_file_del_by_name_req(seq: u32, names: &[&str], storage: &str) -> Value {
    let mut req = serde_json::Map::new();
    req.insert("delete".into(), json!(names));
    if !storage.is_empty() {
        req.insert("storage".into(), json!(storage));
    }
    json!({
        "cmdtype": CMD_FILE_DEL,
        "sequence": seq,
        "req": Value::Object(req),
    })
}

/// Build `FILE_DOWNLOAD` (`cmdtype=4`) request matching `PrinterFileSystem::DownloadNextFile`.
///
/// Paths starting with `/` or `mem:` (including `mem:/26`) use `"path"`, bare names use `"file"`.
pub fn build_file_download_req(
    seq: u32,
    path_or_name: &str,
    offset: u64,
    target_path: Option<&str>,
    mem_dl_param_size: Option<usize>,
) -> Value {
    let mut req = serde_json::Map::new();
    if path_or_name.starts_with('/') || path_or_name.starts_with("mem:") {
        req.insert("path".into(), json!(path_or_name));
    } else {
        req.insert("file".into(), json!(path_or_name));
    }
    req.insert("offset".into(), json!(offset));
    if let Some(tp) = target_path.filter(|s| !s.is_empty()) {
        req.insert("target_path".into(), json!(tp));
    }
    if let Some(sz) = mem_dl_param_size.filter(|&n| n > 0) {
        req.insert("mem_dl_param_size".into(), json!(sz));
    }
    json!({
        "cmdtype": CMD_FILE_DOWNLOAD,
        "sequence": seq,
        "req": Value::Object(req),
    })
}

/// Stock `mem_dl_param` JSON blob attached after `\n\n` on `mem:/26` downloads.
pub fn build_mem_download_param(seq: u32, file_rel_path: &str) -> Vec<u8> {
    json!({
        "command": "get_project_file",
        "file_rel_path": file_rel_path,
        "peer_host": "studio",
        "sequence_id": seq,
        "version": 1,
    })
    .to_string()
    .into_bytes()
}

pub fn build_file_upload_init_req(
    seq: u32,
    storage: &str,
    remote_name: &str,
    total: u64,
) -> Value {
    let mut req = serde_json::Map::new();
    req.insert("type".into(), json!("model"));
    req.insert("path".into(), json!(remote_name));
    req.insert("total".into(), json!(total));
    if !storage.is_empty() {
        req.insert("storage".into(), json!(storage));
    }
    json!({
        "cmdtype": CMD_FILE_UPLOAD,
        "sequence": seq,
        "req": Value::Object(req),
    })
}

pub fn parse_upload_init_reply(root: &Value) -> Result<UploadInitReply, Tunnel6000Error> {
    let result = wire_result(root);
    if result != RESULT_CONTINUE && result != RESULT_FILE_EXIST {
        return Err(Tunnel6000Error::WireError {
            cmdtype: CMD_FILE_UPLOAD,
            result,
        });
    }
    let reply = root
        .get("reply")
        .and_then(Value::as_object)
        .ok_or_else(|| Tunnel6000Error::Message("upload init reply missing reply object".into()))?;
    let raw_kb = reply.get("chunk_size").and_then(Value::as_i64).unwrap_or(0);
    if raw_kb <= 0 || raw_kb > i64::from(MAX_CHUNK_SIZE_KB) {
        return Err(Tunnel6000Error::Message(format!(
            "invalid upload chunk_size {raw_kb} KiB"
        )));
    }
    let raw_offset = reply.get("offset").and_then(Value::as_i64).unwrap_or(0);
    if raw_offset < 0 {
        return Err(Tunnel6000Error::Message(format!(
            "negative upload resume offset {raw_offset}"
        )));
    }
    Ok(UploadInitReply {
        result,
        chunk_size_kb: raw_kb as u32,
        offset: raw_offset as u64,
    })
}

/// Build one `FILE_UPLOAD` (`cmdtype=5`) chunk header JSON.
///
/// Mirrors stock `libbambu_networking` (`frag_id` at top-level sibling of `cmdtype`/`req`,
/// with `offset`, `size`, and final-chunk lowercase `file_md5` inside `req`).
pub fn build_file_upload_chunk_req(
    seq: u32,
    frag_id: u32,
    offset: u64,
    size: usize,
    file_md5_lower: Option<&str>,
) -> Value {
    let mut req = serde_json::Map::new();
    req.insert("offset".into(), json!(offset));
    req.insert("size".into(), json!(size));
    if let Some(md5) = file_md5_lower.filter(|s| !s.is_empty()) {
        req.insert("file_md5".into(), json!(md5));
    }
    json!({
        "cmdtype": CMD_FILE_UPLOAD,
        "sequence": seq,
        "frag_id": frag_id,
        "req": Value::Object(req),
    })
}

pub fn build_task_cancel_req(seq: u32, task_seqs: &[u32]) -> Value {
    json!({
        "cmdtype": CMD_TASK_CANCEL,
        "sequence": seq,
        "req": {
            "tasks": task_seqs,
        }
    })
}

pub(crate) fn wire_result(v: &Value) -> i32 {
    v.get("result").and_then(Value::as_i64).unwrap_or(-1) as i32
}

pub(crate) fn wire_cmdtype(v: &Value) -> Option<u32> {
    v.get("cmdtype").and_then(Value::as_u64).map(|n| n as u32)
}

pub(crate) fn wire_sequence(v: &Value) -> Option<u32> {
    v.get("sequence").and_then(Value::as_u64).map(|n| n as u32)
}

pub(crate) fn reply_has_mem_dl_param(v: &Value) -> bool {
    v.pointer("/reply/mem_dl_param_size")
        .and_then(Value::as_u64)
        .unwrap_or(0)
        > 0
}

pub(crate) fn download_progress_pct(v: &Value) -> Option<u8> {
    let reply = v.get("reply")?.as_object()?;
    let total = reply.get("total").and_then(Value::as_f64)?;
    if total <= 0.0 {
        return None;
    }
    let offset = reply.get("offset").and_then(Value::as_f64).unwrap_or(0.0);
    let size = reply.get("size").and_then(Value::as_f64).unwrap_or(0.0);
    let pct = ((offset + size) * 100.0 / total).clamp(0.0, 100.0);
    Some(pct.round() as u8)
}

// ---------------------------------------------------------------------------
// Stateful `:6000` session (generic over Read + Write for offline testing)
// ---------------------------------------------------------------------------

pub struct Tunnel6000Client<S: Read + Write> {
    stream: S,
    frame_seq: u32,
    cmd_seq: u32,
    rx_buf: Vec<u8>,
}

pub type TlsTunnel6000Client = Tunnel6000Client<StreamOwned<ClientConnection, TcpStream>>;

impl TlsTunnel6000Client {
    /// Connect over implicit TLS to `<host>:6000` with `t_av=1` (matching `libBambuSource.so` file browser & `mem:/16`).
    pub fn connect(
        host: &str,
        access_code: &str,
        serial: Option<&str>,
    ) -> Result<Self, Tunnel6000Error> {
        Self::connect_with_t_av(
            host,
            LAN_TUNNEL_PORT,
            access_code,
            serial,
            Duration::from_secs(15),
            1,
        )
    }

    /// Connect over implicit TLS to `<host>:6000` with `t_av=0` (matching stock `ft_*` `libbambu_networking.so` for `mem:/26` & uploads).
    pub fn connect_ft(
        host: &str,
        access_code: &str,
        serial: Option<&str>,
    ) -> Result<Self, Tunnel6000Error> {
        Self::connect_with_t_av(
            host,
            LAN_TUNNEL_PORT,
            access_code,
            serial,
            Duration::from_secs(15),
            0,
        )
    }

    pub fn connect_with_timeout(
        host: &str,
        port: u16,
        access_code: &str,
        serial: Option<&str>,
        timeout: Duration,
    ) -> Result<Self, Tunnel6000Error> {
        Self::connect_with_t_av(host, port, access_code, serial, timeout, 1)
    }

    pub fn connect_with_t_av(
        host: &str,
        port: u16,
        access_code: &str,
        serial: Option<&str>,
        timeout: Duration,
        t_av: u32,
    ) -> Result<Self, Tunnel6000Error> {
        let serial_clean = serial.map(str::trim).filter(|s| !s.is_empty());
        let config = if let Some(ser) = serial_clean {
            let pinned = load_device_cert(default_config_dir(), ser).ok().flatten();
            lan_pinned_client_config(ser, pinned.as_deref())?
        } else {
            lan_client_config()?
        };
        let sni_host = serial_clean.unwrap_or(host);
        let name = server_name(sni_host)?;
        let tcp = TcpStream::connect((host, port))?;
        tcp.set_read_timeout(Some(timeout))?;
        tcp.set_write_timeout(Some(timeout))?;
        let conn = ClientConnection::new(config, name)
            .map_err(|err| Tunnel6000Error::Tls(TlsError::Message(err.to_string())))?;
        let stream = StreamOwned::new(conn, tcp);
        let seed = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| (d.as_nanos() as u32) | 1)
            .unwrap_or(1);
        let mut client = Self::from_stream(stream, seed);
        client.handshake("bblp", access_code, SLICER_CLIENT_VERSION, t_av)?;
        Ok(client)
    }

    /// Adjust underlying socket read/write timeouts (e.g. longer timeout for multi-MB uploads).
    pub fn set_timeout(&mut self, timeout: Duration) -> Result<(), Tunnel6000Error> {
        self.stream.sock.set_read_timeout(Some(timeout))?;
        self.stream.sock.set_write_timeout(Some(timeout))?;
        Ok(())
    }
}

impl<S: Read + Write> Tunnel6000Client<S> {
    pub fn from_stream(stream: S, frame_seq_seed: u32) -> Self {
        Self {
            stream,
            frame_seq: frame_seq_seed.max(1),
            cmd_seq: 1,
            rx_buf: Vec::new(),
        }
    }

    pub fn pid(&self) -> String {
        format!("{:08x}", self.frame_seq)
    }

    fn next_frame_seq(&mut self) -> u32 {
        let s = self.frame_seq;
        self.frame_seq = self.frame_seq.wrapping_add(1);
        s
    }

    fn next_cmd_seq(&mut self) -> u32 {
        let s = self.cmd_seq;
        self.cmd_seq = self.cmd_seq.wrapping_add(1).max(1);
        s
    }

    fn send_frame(&mut self, magic: u32, payload: &[u8]) -> Result<(), Tunnel6000Error> {
        let seq = self.next_frame_seq();
        let hdr = build_frame_header(payload.len() as u32, magic, seq);
        self.stream.write_all(&hdr)?;
        if !payload.is_empty() {
            self.stream.write_all(payload)?;
        }
        self.stream.flush()?;
        Ok(())
    }

    fn read_frame(&mut self) -> Result<(FrameHeader, Vec<u8>), Tunnel6000Error> {
        loop {
            if self.rx_buf.len() >= 16 {
                if let Some(hdr) = parse_frame_header(&self.rx_buf) {
                    let frame_len = 16usize + hdr.payload_len as usize;
                    if self.rx_buf.len() >= frame_len {
                        let body = self.rx_buf[16..frame_len].to_vec();
                        self.rx_buf.drain(..frame_len);
                        return Ok((hdr, body));
                    }
                }
            }
            let mut tmp = [0u8; 65536];
            let n = match self.stream.read(&mut tmp) {
                Ok(n) => n,
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(err)
                    if err.kind() == std::io::ErrorKind::WouldBlock
                        || err.kind() == std::io::ErrorKind::TimedOut =>
                {
                    return Err(Tunnel6000Error::Message(
                        "timed out waiting for :6000 reply from printer".into(),
                    ));
                }
                Err(err) => return Err(err.into()),
            };
            if n == 0 {
                return Err(Tunnel6000Error::Message("peer closed :6000 connection".into()));
            }
            self.rx_buf.extend_from_slice(&tmp[..n]);
        }
    }

    /// Perform subchannel `0x01` login and subchannel `0x02` `StartStreamEx` (`mtype=12291`) setup.
    pub fn handshake(
        &mut self,
        username: &str,
        access_code: &str,
        client_ver: &str,
        t_av: u32,
    ) -> Result<(), Tunnel6000Error> {
        let pid = self.pid();
        let login = build_login_payload(username, access_code);
        self.send_frame(MAGIC_LOGIN_CLIENT, &login)?;
        let (login_hdr, _) = self.read_frame()?;
        if login_hdr.magic == MAGIC_LIVEVIEW_REJECT {
            return Err(Tunnel6000Error::Message(
                "printer rejected :6000 login (0x0003013f — check access code / LAN liveview)"
                    .into(),
            ));
        }
        if login_hdr.magic != MAGIC_LOGIN_SERVER {
            return Err(Tunnel6000Error::Message(format!(
                "unexpected login ack magic 0x{:08x}",
                login_hdr.magic
            )));
        }

        let setup = build_ctrl_setup_json(&pid, client_ver, t_av);
        self.send_frame(MAGIC_CTRL_CLIENT, setup.as_bytes())?;
        for _ in 0..16 {
            let (hdr, body) = self.read_frame()?;
            if hdr.magic != MAGIC_CTRL_SERVER || body.is_empty() {
                continue;
            }
            let (json_bytes, _) = split_json_prefix(&body).unwrap_or((&body, &[]));
            if let Ok(v) = serde_json::from_slice::<Value>(json_bytes) {
                if v.get("mtype").and_then(Value::as_u64) == Some(u64::from(MTYPE_CTRL_SETUP)) {
                    let rc = wire_result(&v);
                    if rc == RESULT_OK {
                        return Ok(());
                    }
                    return Err(Tunnel6000Error::WireError {
                        cmdtype: MTYPE_CTRL_SETUP,
                        result: rc,
                    });
                }
            }
        }
        Err(Tunnel6000Error::Message(
            "missing CTRL setup (mtype=12291) acknowledgement".into(),
        ))
    }

    /// Read frames until one matches `(want_cmdtype, want_seq)`, skipping stale/async notifications.
    fn recv_matching_ctrl(
        &mut self,
        want_cmdtype: u32,
        want_seq: u32,
    ) -> Result<(Value, Vec<u8>), Tunnel6000Error> {
        for _ in 0..64 {
            let (hdr, body) = self.read_frame()?;
            if hdr.magic != MAGIC_CTRL_SERVER {
                continue;
            }
            let (json_bytes, bin_tail) = match split_json_prefix(&body) {
                Some((j, b)) => (j, b.to_vec()),
                None => (body.as_slice(), Vec::new()),
            };
            let Ok(v) = serde_json::from_slice::<Value>(json_bytes) else {
                continue;
            };
            if wire_cmdtype(&v) == Some(want_cmdtype)
                && (want_seq == 0 || wire_sequence(&v) == Some(want_seq))
            {
                return Ok((v, bin_tail));
            }
            tracing::debug!(
                target: "elysian_protocol::tunnel6000",
                got_cmd = ?wire_cmdtype(&v),
                got_seq = ?wire_sequence(&v),
                want_cmdtype,
                want_seq,
                "skipping unrelated CTRL frame"
            );
        }
        Err(Tunnel6000Error::Message(format!(
            "too many unrelated frames waiting for cmdtype={want_cmdtype} seq={want_seq}"
        )))
    }

    /// `REQUEST_MEDIA_ABILITY` (`cmdtype=7`) — detect `emmc` / `udisk` / `sdcard`.
    pub fn media_ability(&mut self) -> Result<MediaAbility, Tunnel6000Error> {
        let seq = self.next_cmd_seq();
        let req = build_media_ability_req(seq, 3);
        let payload = wrap_ctrl_json(&req);
        self.send_frame(MAGIC_CTRL_CLIENT, &payload)?;
        let (reply, _) = self.recv_matching_ctrl(CMD_REQUEST_MEDIA_ABILITY, seq)?;
        parse_media_ability_reply(&reply)
    }

    /// `LIST_INFO` (`cmdtype=1`) for `type` (`"model"` / `"timelapse"` / `"video"`) and `storage`
    /// (`""`, `"emmc"`, `"internal"`, `"udisk"`, `"sdcard"`).
    pub fn list_info(
        &mut self,
        file_type: &str,
        storage: &str,
    ) -> Result<Vec<FileEntry>, Tunnel6000Error> {
        let seq = self.next_cmd_seq();
        let req = build_list_info_req(seq, file_type, storage);
        let payload = wrap_ctrl_json(&req);
        self.send_frame(MAGIC_CTRL_CLIENT, &payload)?;
        let (reply, _) = self.recv_matching_ctrl(CMD_LIST_INFO, seq)?;
        let entries = parse_list_info_reply(&reply, storage)?;
        Ok(filter_entries_by_storage(entries, storage))
    }

    pub fn list_models(&mut self, storage: &str) -> Result<Vec<FileEntry>, Tunnel6000Error> {
        self.list_info("model", storage)
    }

    pub fn list_timelapses(&mut self, storage: &str) -> Result<Vec<FileEntry>, Tunnel6000Error> {
        self.list_info("timelapse", storage)
    }

    /// `SUB_FILE` (`cmdtype=2`) for archive members / thumbnails.
    ///
    /// Respects H2C `fun2` bit 17=0: if `fun2_hex` is supplied with bit 17 clear and any path
    /// targets `/userdata/model/...`, returns `InternalModelReadUnsupported` instead of hitting
    /// the firmware's `result=2` rejection.
    pub fn sub_file(
        &mut self,
        paths: &[&str],
        storage: &str,
        zip: bool,
        fun2_hex: Option<&str>,
    ) -> Result<Vec<SubFileEntry>, Tunnel6000Error> {
        if paths.is_empty() {
            return Err(Tunnel6000Error::Message("sub_file: empty paths".into()));
        }
        if let Some(hex) = fun2_hex {
            if !fun2_supports_internal_model_read(hex)
                && paths.iter().any(|p| is_internal_model_path(p))
            {
                return Err(Tunnel6000Error::InternalModelReadUnsupported);
            }
        }
        let seq = self.next_cmd_seq();
        let req = build_sub_file_req(seq, paths, storage, zip);
        let payload = wrap_ctrl_json(&req);
        self.send_frame(MAGIC_CTRL_CLIENT, &payload)?;

        let mut entries: Vec<SubFileEntry> = Vec::new();
        let mut zip_buf: Vec<u8> = Vec::new();
        let mut zip_path = String::new();

        loop {
            let (reply, bin) = self.recv_matching_ctrl(CMD_SUB_FILE, seq)?;
            let rc = wire_result(&reply);
            let r_obj = reply.get("reply");
            let r_path = r_obj
                .and_then(|o| o.get("path"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let r_mime = r_obj
                .and_then(|o| o.get("mimetype"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let r_thumb = r_obj
                .and_then(|o| o.get("thumbnail"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let r_zip = r_obj
                .and_then(|o| o.get("zip"))
                .and_then(Value::as_bool)
                .unwrap_or(zip);

            if r_zip {
                if !r_path.is_empty() {
                    zip_path = r_path;
                }
                if !bin.is_empty() {
                    zip_buf.extend_from_slice(&bin);
                }
            } else if !bin.is_empty() {
                entries.push(SubFileEntry {
                    path: r_path,
                    mimetype: r_mime,
                    thumbnail: r_thumb,
                    zip: false,
                    data: bin,
                });
            }

            if rc == RESULT_CONTINUE {
                continue;
            }
            if rc == RESULT_OK {
                if r_zip && !zip_buf.is_empty() {
                    entries.push(SubFileEntry {
                        path: zip_path,
                        mimetype: "application/zip".into(),
                        thumbnail: String::new(),
                        zip: true,
                        data: zip_buf,
                    });
                }
                return Ok(entries);
            }
            if !entries.is_empty() && !r_zip {
                // Raw mode stops at the first missing member; earlier members already arrived.
                return Ok(entries);
            }
            if rc == RESULT_ERROR_JSON && paths.iter().any(|p| is_internal_model_path(p)) {
                return Err(Tunnel6000Error::InternalModelReadUnsupported);
            }
            return Err(Tunnel6000Error::WireError {
                cmdtype: CMD_SUB_FILE,
                result: rc,
            });
        }
    }

    /// `FILE_DEL` (`cmdtype=3`) by absolute printer paths.
    pub fn file_delete(&mut self, paths: &[&str], storage: &str) -> Result<(), Tunnel6000Error> {
        if paths.is_empty() {
            return Ok(());
        }
        let seq = self.next_cmd_seq();
        let req = build_file_del_req(seq, paths, storage);
        let payload = wrap_ctrl_json(&req);
        self.send_frame(MAGIC_CTRL_CLIENT, &payload)?;
        let (reply, _) = self.recv_matching_ctrl(CMD_FILE_DEL, seq)?;
        let rc = wire_result(&reply);
        if rc == RESULT_OK || rc == RESULT_CONTINUE || rc == RESULT_FILE_EXIST {
            return Ok(());
        }
        Err(Tunnel6000Error::WireError {
            cmdtype: CMD_FILE_DEL,
            result: rc,
        })
    }

    /// `FILE_DEL` (`cmdtype=3`) by bare filename under a storage label.
    pub fn file_delete_by_name(
        &mut self,
        names: &[&str],
        storage: &str,
    ) -> Result<(), Tunnel6000Error> {
        if names.is_empty() {
            return Ok(());
        }
        let seq = self.next_cmd_seq();
        let req = build_file_del_by_name_req(seq, names, storage);
        let payload = wrap_ctrl_json(&req);
        self.send_frame(MAGIC_CTRL_CLIENT, &payload)?;
        let (reply, _) = self.recv_matching_ctrl(CMD_FILE_DEL, seq)?;
        let rc = wire_result(&reply);
        if rc == RESULT_OK || rc == RESULT_CONTINUE || rc == RESULT_FILE_EXIST {
            return Ok(());
        }
        Err(Tunnel6000Error::WireError {
            cmdtype: CMD_FILE_DEL,
            result: rc,
        })
    }

    /// `FILE_DOWNLOAD` (`cmdtype=4`) — supports both disk paths and `mem:/26` Printer Preview JPEG.
    ///
    /// Automatically attaches the stock `mem_dl_param` JSON blob (`mem_dl_param_size` + `\n\n` +
    /// `get_project_file` JSON) when `path_or_name == "mem:/26"`, as required by H2C/X2D firmware.
    pub fn file_download(
        &mut self,
        path_or_name: &str,
        progress: Option<&mut dyn FnMut(u8)>,
        cancelled: Option<&dyn Fn() -> bool>,
    ) -> Result<DownloadOutcome, Tunnel6000Error> {
        self.file_download_with_mem_param(path_or_name, None, progress, cancelled)
    }

    /// `FILE_DOWNLOAD` (`cmdtype=4`) with an optional explicit `mem_dl_param` binary/JSON blob.
    /// If `mem_param` is `None` and `path_or_name == "mem:/26"`, builds the stock `get_project_file`
    /// parameter blob automatically.
    pub fn file_download_with_mem_param(
        &mut self,
        path_or_name: &str,
        mem_param: Option<&[u8]>,
        mut progress: Option<&mut dyn FnMut(u8)>,
        cancelled: Option<&dyn Fn() -> bool>,
    ) -> Result<DownloadOutcome, Tunnel6000Error> {
        if path_or_name.is_empty() {
            return Err(Tunnel6000Error::Message("download: empty path".into()));
        }
        let seq = self.next_cmd_seq();
        let auto_param;
        let effective_param: Option<&[u8]> = if let Some(p) = mem_param.filter(|b| !b.is_empty()) {
            Some(p)
        } else if path_or_name == PRINTER_PREVIEW_MEM_PATH {
            auto_param = build_mem_download_param(seq, "");
            Some(auto_param.as_slice())
        } else {
            None
        };
        let req = build_file_download_req(
            seq,
            path_or_name,
            0,
            None,
            effective_param.map(<[u8]>::len),
        );
        let payload = match effective_param {
            Some(param) => wrap_ctrl_json_with_binary(&req, param),
            None => wrap_ctrl_json(&req),
        };
        self.send_frame(MAGIC_CTRL_CLIENT, &payload)?;

        let mut data = Vec::new();
        loop {
            if let Some(cancel) = cancelled {
                if cancel() {
                    let _ = self.task_cancel(&[seq]);
                    return Err(Tunnel6000Error::Cancelled);
                }
            }
            let (reply, chunk) = match self.recv_matching_ctrl(CMD_FILE_DOWNLOAD, seq) {
                Ok(r) => r,
                Err(err) => {
                    let _ = self.task_cancel(&[seq]);
                    return Err(err);
                }
            };
            let rc = wire_result(&reply);
            if reply_has_mem_dl_param(&reply) {
                if let Ok(param_v) = serde_json::from_slice::<Value>(&chunk) {
                    let param_rc = param_v.get("result").and_then(Value::as_i64).unwrap_or(0);
                    if param_rc != 0 {
                        return Err(Tunnel6000Error::WireError {
                            cmdtype: CMD_FILE_DOWNLOAD,
                            result: param_rc as i32,
                        });
                    }
                    if param_v.get("size").and_then(Value::as_u64) == Some(0) {
                        return Err(Tunnel6000Error::WireError {
                            cmdtype: CMD_FILE_DOWNLOAD,
                            result: RESULT_FILE_SIZE_ERR,
                        });
                    }
                }
            } else if !chunk.is_empty() {
                data.extend_from_slice(&chunk);
            }
            if let Some(cb) = progress.as_deref_mut() {
                if let Some(pct) = download_progress_pct(&reply) {
                    cb(pct);
                }
            }
            if rc == RESULT_CONTINUE {
                continue;
            }
            if rc == RESULT_OK {
                if let Some(expect_total) = reply.pointer("/reply/total").and_then(Value::as_u64) {
                    if data.len() as u64 != expect_total {
                        return Err(Tunnel6000Error::Integrity(format!(
                            "size mismatch: got {} want {}",
                            data.len(),
                            expect_total
                        )));
                    }
                }
                let got_md5 = md5_hex(&data);
                if let Some(expect_md5) = reply
                    .pointer("/reply/file_md5")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    if !got_md5.eq_ignore_ascii_case(expect_md5) {
                        return Err(Tunnel6000Error::Integrity(format!(
                            "md5 mismatch: got {got_md5} want {expect_md5}"
                        )));
                    }
                }
                if let Some(cb) = progress.as_deref_mut() {
                    cb(100);
                }
                let reply_json = reply.get("reply").cloned().unwrap_or(reply);
                return Ok(DownloadOutcome {
                    data,
                    md5_lower: got_md5,
                    wire_result: rc,
                    reply_json,
                });
            }
            if rc == RESULT_ERROR_JSON && is_internal_model_path(path_or_name) {
                return Err(Tunnel6000Error::InternalModelReadUnsupported);
            }
            return Err(Tunnel6000Error::WireError {
                cmdtype: CMD_FILE_DOWNLOAD,
                result: rc,
            });
        }
    }

    /// Download the in-memory Printer Preview JPEG (`mem:/26`).
    pub fn download_printer_preview(&mut self) -> Result<Vec<u8>, Tunnel6000Error> {
        Ok(self.file_download(PRINTER_PREVIEW_MEM_PATH, None, None)?.data)
    }

    /// Download an active project-file member (`Metadata/pick_<N>.png`, `Metadata/slice_info.config`,
    /// `Metadata/model_settings.config`, `Metadata/plate_<N>.png`, etc.) via `mem:/16` (`get_project_file`),
    /// matching BambuStudio `PrinterFileSystem::GetPickImage` (`PrinterFileSystem.cpp:293-318`).
    pub fn download_project_file(
        &mut self,
        file_rel_path: &str,
        seq_override: Option<u32>,
    ) -> Result<DownloadOutcome, Tunnel6000Error> {
        let param_seq = seq_override.unwrap_or(self.cmd_seq);
        let param = build_mem_download_param(param_seq, file_rel_path);
        self.file_download_with_mem_param(PROJECT_FILE_MEM_PATH, Some(&param), None, None)
    }

    /// Fetch the full Skip-Objects bundle for `plate_idx` (`Metadata/pick_<N>.png`,
    /// `Metadata/model_settings.config`, `Metadata/slice_info.config`) matching
    /// BambuStudio `PartSkipDialog::DownloadPartsFile` (`PartSkipDialog.cpp:430-436`).
    pub fn download_skip_objects_bundle(
        &mut self,
        plate_idx: u32,
    ) -> Result<SkipObjectsBundle, Tunnel6000Error> {
        let plate = plate_idx.max(1);
        let pick_rel = format!("Metadata/pick_{plate}.png");
        let model_settings_rel = "Metadata/model_settings.config";
        let slice_info_rel = "Metadata/slice_info.config";

        let pick_png = self.download_project_file(&pick_rel, Some(1))?.data;
        let model_settings_xml = self
            .download_project_file(model_settings_rel, Some(2))
            .map(|o| String::from_utf8_lossy(&o.data).into_owned())
            .unwrap_or_default();
        let slice_info_xml = String::from_utf8_lossy(
            &self.download_project_file(slice_info_rel, Some(3))?.data,
        )
        .into_owned();
        let parsed = parse_skip_objects_slice_info(&slice_info_xml, plate);
        Ok(SkipObjectsBundle {
            plate_index: plate,
            pick_png,
            model_settings_xml,
            slice_info_xml,
            parsed,
        })
    }

    /// `TASK_CANCEL` (`cmdtype=0x1000`) for one or more in-flight CTRL sequences.
    pub fn task_cancel(&mut self, task_seqs: &[u32]) -> Result<(), Tunnel6000Error> {
        if task_seqs.is_empty() {
            return Ok(());
        }
        let seq = self.next_cmd_seq();
        let req = build_task_cancel_req(seq, task_seqs);
        let payload = wrap_ctrl_json(&req);
        self.send_frame(MAGIC_CTRL_CLIENT, &payload)
    }

    /// Pipelined chunked `FILE_UPLOAD` (`cmdtype=5`) to `"emmc"` or `"udisk"`.
    ///
    /// Follows the critical P2S/H2C pipeline contract:
    /// 1. Send init JSON (`type="model"`, `storage`, `path`, `total`) and read init reply (`result=1` or `19`).
    /// 2. Stream ALL chunks back-to-back without per-chunk recv/poll (avoids `-9203`), attaching
    ///    lowercase whole-file `file_md5` on the final chunk only.
    /// 3. Read the single terminal `result=0`/`19` reply.
    /// 4. Produces `brtc://<storage>/<remote_name>` (e.g. `brtc://emmc/<name>`) for MQTT `project_file`.
    pub fn file_upload(
        &mut self,
        data: &[u8],
        storage: &str,
        remote_name: &str,
        mut progress: Option<&mut dyn FnMut(u8)>,
        cancelled: Option<&dyn Fn() -> bool>,
    ) -> Result<UploadOutcome, Tunnel6000Error> {
        if storage.is_empty() || remote_name.is_empty() {
            return Err(Tunnel6000Error::Message(
                "upload: storage and remote_name are required".into(),
            ));
        }
        let seq = self.next_cmd_seq();
        let total = data.len() as u64;
        let init_req = build_file_upload_init_req(seq, storage, remote_name, total);
        let init_payload = wrap_ctrl_json(&init_req);
        self.send_frame(MAGIC_CTRL_CLIENT, &init_payload)?;

        let (init_reply_json, _) = self.recv_matching_ctrl(CMD_FILE_UPLOAD, seq)?;
        let init = parse_upload_init_reply(&init_reply_json)?;

        let chunk_size = (init.chunk_size_kb as usize) * 1024;
        let mut offset = (init.offset as usize).min(data.len());
        let file_md5 = md5_hex(data);
        let mut frag_id = 0u32;
        let mut last_pct: Option<u8> = None;

        if data.is_empty() {
            let chunk_req = build_file_upload_chunk_req(seq, 0, 0, 0, Some(&file_md5));
            let payload = wrap_ctrl_json(&chunk_req);
            self.send_frame(MAGIC_CTRL_CLIENT, &payload)?;
        } else {
            while offset < data.len() {
                if let Some(cancel) = cancelled {
                    if cancel() {
                        let _ = self.task_cancel(&[seq]);
                        return Err(Tunnel6000Error::Cancelled);
                    }
                }
                let end = (offset + chunk_size).min(data.len());
                let chunk = &data[offset..end];
                let is_last = end >= data.len();
                let chunk_req = build_file_upload_chunk_req(
                    seq,
                    frag_id,
                    offset as u64,
                    chunk.len(),
                    is_last.then_some(file_md5.as_str()),
                );
                let frame_payload = wrap_ctrl_json_with_binary(&chunk_req, chunk);
                self.send_frame(MAGIC_CTRL_CLIENT, &frame_payload)?;

                offset = end;
                frag_id = frag_id.wrapping_add(1);

                if let Some(cb) = progress.as_deref_mut() {
                    let pct = ((offset as u64 * 100) / total).min(100) as u8;
                    if last_pct != Some(pct) {
                        last_pct = Some(pct);
                        cb(pct);
                    }
                }
            }
        }

        // Phase 3: wait for terminal completion reply (skip any interim RESULT_CONTINUE frames).
        for _ in 0..32 {
            let (final_reply, _) = self.recv_matching_ctrl(CMD_FILE_UPLOAD, seq)?;
            let rc = wire_result(&final_reply);
            if rc == RESULT_CONTINUE {
                continue;
            }
            if rc == RESULT_OK || rc == RESULT_FILE_EXIST {
                if let Some(cb) = progress.as_deref_mut() {
                    if last_pct != Some(100) {
                        cb(100);
                    }
                }
                return Ok(UploadOutcome {
                    bytes: total,
                    md5_lower: file_md5,
                    remote_name: remote_name.to_string(),
                    storage: storage.to_string(),
                    brtc_url: brtc_storage_url(storage, remote_name),
                    wire_result: rc,
                });
            }
            return Err(Tunnel6000Error::WireError {
                cmdtype: CMD_FILE_UPLOAD,
                result: rc,
            });
        }
        Err(Tunnel6000Error::Message(
            "upload: missing terminal completion reply".into(),
        ))
    }
}

// ---------------------------------------------------------------------------
// Skip Objects (`mem:/16` `get_project_file` + `slice_info.config` + `pick_<N>.png`)
// ---------------------------------------------------------------------------

/// One printable object parsed from `Metadata/slice_info.config` (`ModelSettingHelper`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkipObjectMeta {
    pub identify_id: u32,
    pub name: String,
}

/// Plate-level Skip Objects metadata parsed from `Metadata/slice_info.config`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PlateSkipInfo {
    pub plate_index: u32,
    pub label_object_enabled: bool,
    pub objects: Vec<SkipObjectMeta>,
}

impl PlateSkipInfo {
    /// True when the plate supports skipping (`label_object_enabled` and `<= 64` objects,
    /// matching BambuStudio `PartSkipDialog::UpdateApplyButtonStatus`).
    pub fn can_skip(&self) -> bool {
        self.label_object_enabled
            && !self.objects.is_empty()
            && self.objects.len() <= SKIP_OBJECTS_MAX_COUNT
    }
}

/// Bundle returned by `download_skip_objects_bundle` (`mem:/16` `get_project_file`).
#[derive(Debug, Clone)]
pub struct SkipObjectsBundle {
    pub plate_index: u32,
    pub pick_png: Vec<u8>,
    pub model_settings_xml: String,
    pub slice_info_xml: String,
    pub parsed: PlateSkipInfo,
}

/// Decode a 24-bit object `identify_id` from a `Metadata/pick_<N>.png` pixel `(R, G, B)`.
///
/// Mirrors BambuStudio `SkipPartCanvas::SkipIdHelper::reverse()` (`SkipPartCanvas.hpp:32-57`,
/// `SkipPartCanvas.cpp:102-104,461-464`): `value = R | (G << 8) | (B << 16)`.
pub fn decode_pick_image_rgb(r: u8, g: u8, b: u8) -> u32 {
    u32::from(r) | (u32::from(g) << 8) | (u32::from(b) << 16)
}

/// Look up the object `identify_id` at `(x, y)` in a decoded RGBA8 `pick_<N>.png` buffer.
/// Returns `0` for background or out-of-bounds pixels.
pub fn pick_image_id_at(rgba: &[u8], width: u32, height: u32, x: u32, y: u32) -> u32 {
    if x >= width || y >= height {
        return 0;
    }
    let idx = ((y as usize) * (width as usize) + (x as usize)) * 4;
    if idx + 3 >= rgba.len() {
        return 0;
    }
    if rgba[idx + 3] == 0 {
        return 0;
    }
    decode_pick_image_rgb(rgba[idx], rgba[idx + 1], rgba[idx + 2])
}

/// Scan a decoded RGBA8 `pick_<N>.png` image and return each non-zero object ID's pixel
/// bounding box `(min_x, min_y, max_x, max_y)`.
pub fn extract_pick_image_bounds(
    rgba: &[u8],
    width: u32,
    height: u32,
) -> std::collections::BTreeMap<u32, (u32, u32, u32, u32)> {
    let mut bounds: std::collections::BTreeMap<u32, (u32, u32, u32, u32)> =
        std::collections::BTreeMap::new();
    let total_px = (width as usize).saturating_mul(height as usize);
    if rgba.len() < total_px.saturating_mul(4) {
        return bounds;
    }
    for y in 0..height {
        for x in 0..width {
            let id = pick_image_id_at(rgba, width, height, x, y);
            if id == 0 {
                continue;
            }
            bounds
                .entry(id)
                .and_modify(|(min_x, min_y, max_x, max_y)| {
                    *min_x = (*min_x).min(x);
                    *min_y = (*min_y).min(y);
                    *max_x = (*max_x).max(x);
                    *max_y = (*max_y).max(y);
                })
                .or_insert((x, y, x, y));
        }
    }
    bounds
}

/// Parse `Metadata/slice_info.config` XML for a specific 1-based `plate_idx`, matching
/// BambuStudio `ModelSettingHelper` (`SkipPartCanvas.cpp:689-738`).
pub fn parse_skip_objects_slice_info(xml: &str, plate_idx: u32) -> PlateSkipInfo {
    let mut plates: Vec<PlateSkipInfo> = Vec::new();
    let mut current: Option<PlateSkipInfo> = None;

    let bytes = xml.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let Some(rel_lt) = xml[i..].find('<') else {
            break;
        };
        let start = i + rel_lt + 1;
        let Some(rel_gt) = xml[start..].find('>') else {
            break;
        };
        let end = start + rel_gt;
        i = end + 1;

        let raw_tag = xml[start..end].trim();
        if raw_tag.is_empty() || raw_tag.starts_with('?') || raw_tag.starts_with('!') {
            continue;
        }
        if let Some(closing) = raw_tag.strip_prefix('/') {
            if closing.trim().eq_ignore_ascii_case("plate") {
                if let Some(plate) = current.take() {
                    plates.push(plate);
                }
            }
            continue;
        }
        let self_closing = raw_tag.ends_with('/');
        let tag_body = raw_tag.trim_end_matches('/').trim();
        let mut split_at = tag_body.len();
        for (idx, ch) in tag_body.char_indices() {
            if ch.is_ascii_whitespace() {
                split_at = idx;
                break;
            }
        }
        let name = &tag_body[..split_at];
        let attrs_str = tag_body[split_at..].trim();

        if name.eq_ignore_ascii_case("plate") {
            let p = PlateSkipInfo::default();
            if self_closing {
                plates.push(p);
            } else {
                current = Some(p);
            }
        } else if name.eq_ignore_ascii_case("metadata") {
            if let Some(plate) = current.as_mut() {
                let attrs = parse_xml_attrs(attrs_str);
                let key = attrs.get("key").map(String::as_str).unwrap_or("");
                let val = attrs.get("value").map(String::as_str).unwrap_or("");
                if key == "index" {
                    if let Ok(n) = val.trim().parse::<u32>() {
                        plate.plate_index = n;
                    }
                } else if key == "label_object_enabled" {
                    plate.label_object_enabled = val.trim().eq_ignore_ascii_case("true");
                }
            }
        } else if name.eq_ignore_ascii_case("object") {
            if let Some(plate) = current.as_mut() {
                let attrs = parse_xml_attrs(attrs_str);
                if let Some(id_str) = attrs.get("identify_id") {
                    if let Ok(id) = id_str.trim().parse::<u32>() {
                        let obj_name = attrs
                            .get("name")
                            .cloned()
                            .filter(|s| !s.is_empty())
                            .unwrap_or_else(|| format!("Object #{id}"));
                        plate.objects.push(SkipObjectMeta {
                            identify_id: id,
                            name: obj_name,
                        });
                    }
                }
            }
        }
    }
    if let Some(plate) = current {
        plates.push(plate);
    }

    if let Some(exact) = plates.iter().find(|p| p.plate_index == plate_idx) {
        return exact.clone();
    }
    if plates.len() == 1 {
        let mut p = plates.remove(0);
        if p.plate_index == 0 {
            p.plate_index = plate_idx.max(1);
        }
        return p;
    }
    PlateSkipInfo {
        plate_index: plate_idx.max(1),
        label_object_enabled: false,
        objects: Vec::new(),
    }
}

fn parse_xml_attrs(input: &str) -> std::collections::BTreeMap<String, String> {
    let mut map = std::collections::BTreeMap::new();
    let mut chars = input.char_indices().peekable();
    while let Some(&(pos, ch)) = chars.peek() {
        if ch.is_ascii_whitespace() {
            chars.next();
            continue;
        }
        let key_start = pos;
        let mut key_end = key_start;
        while let Some(&(p, c)) = chars.peek() {
            if c == '=' || c.is_ascii_whitespace() {
                key_end = p;
                break;
            }
            chars.next();
            key_end = p + c.len_utf8();
        }
        let key = input[key_start..key_end].trim();
        while let Some(&(_, c)) = chars.peek() {
            if c.is_ascii_whitespace() {
                chars.next();
            } else {
                break;
            }
        }
        if !matches!(chars.peek(), Some(&(_, '='))) {
            continue;
        }
        chars.next();
        while let Some(&(_, c)) = chars.peek() {
            if c.is_ascii_whitespace() {
                chars.next();
            } else {
                break;
            }
        }
        let Some(&(qpos, quote)) = chars.peek() else {
            break;
        };
        if quote != '"' && quote != '\'' {
            continue;
        }
        chars.next();
        let val_start = qpos + quote.len_utf8();
        let mut val_end = val_start;
        while let Some(&(p, c)) = chars.peek() {
            chars.next();
            if c == quote {
                val_end = p;
                break;
            }
            val_end = p + c.len_utf8();
        }
        if !key.is_empty() {
            map.insert(key.to_string(), unescape_xml_entities(&input[val_start..val_end]));
        }
    }
    map
}

fn unescape_xml_entities(s: &str) -> String {
    if !s.contains('&') {
        return s.to_string();
    }
    s.replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    struct MockStream {
        rx: VecDeque<u8>,
        tx: Vec<u8>,
    }

    impl MockStream {
        fn new() -> Self {
            Self {
                rx: VecDeque::new(),
                tx: Vec::new(),
            }
        }

        fn push_server_frame(&mut self, magic: u32, seq: u32, payload: &[u8]) {
            let hdr = build_frame_header(payload.len() as u32, magic, seq);
            self.rx.extend(&hdr);
            self.rx.extend(payload);
        }

        fn push_ctrl_reply(&mut self, obj: &Value, bin: Option<&[u8]>) {
            let mut body = serde_json::to_vec(obj).unwrap();
            if let Some(b) = bin {
                body.extend_from_slice(b"\n\n");
                body.extend_from_slice(b);
            }
            self.push_server_frame(MAGIC_CTRL_SERVER, 1, &body);
        }
    }

    impl Read for MockStream {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let n = buf.len().min(self.rx.len());
            for slot in &mut buf[..n] {
                *slot = self.rx.pop_front().unwrap();
            }
            Ok(n)
        }
    }

    impl Write for MockStream {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.tx.extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn frame_header_roundtrip() {
        let hdr = build_frame_header(256, MAGIC_CTRL_CLIENT, 42);
        let parsed = parse_frame_header(&hdr).unwrap();
        assert_eq!(parsed.payload_len, 256);
        assert_eq!(parsed.magic, MAGIC_CTRL_CLIENT);
        assert_eq!(parsed.seq, 42);
        assert_eq!(parsed.reserved, 0);
        assert!(parse_frame_header(&hdr[..15]).is_none());
    }

    #[test]
    fn login_payload_pads_nul_bytes() {
        let p = build_login_payload("bblp", "12345678");
        assert_eq!(&p[0..8], b"bblp\0\0\0\0");
        assert_eq!(&p[8..16], b"12345678");
    }

    #[test]
    fn split_json_preserves_binary_leading_whitespace() {
        let raw = b"{\"cmdtype\":4,\"result\":0}\n\n \n\xff\xd8\xff\xe0";
        let (j, b) = split_json_prefix(raw).unwrap();
        assert_eq!(j, b"{\"cmdtype\":4,\"result\":0}");
        // Leading space and newline in binary data MUST NOT be stripped.
        assert_eq!(b, b" \n\xff\xd8\xff\xe0");

        let crlf = b"{\"a\":\"}\\\"\"}\r\n\r\nDATA";
        let (j2, b2) = split_json_prefix(crlf).unwrap();
        assert_eq!(j2, b"{\"a\":\"}\\\"\"}");
        assert_eq!(b2, b"DATA");
    }

    #[test]
    fn capability_bitmask_matches_h2c_and_x2d_captures() {
        // H2C fun2 = 0x2011FF -> bit 17 is 0; X2D fun2 = 0xB7B77 -> bit 17 is 1.
        assert!(!fun2_supports_internal_model_read("2011FF"));
        assert!(fun2_supports_internal_model_read("B7B77"));
        assert!(fun2_supports_internal_model_read("10000B7B77"));
        // fun bit 31 = 0x80000000
        assert!(fun_supports_brtc_emmc("80000000"));
        assert!(!fun_supports_brtc_emmc("7FFFFFFF"));
        assert_eq!(brtc_emmc_url("cube.gcode.3mf"), "brtc://emmc/cube.gcode.3mf");
        assert_eq!(brtc_emmc_url("/cube.gcode.3mf"), "brtc://emmc/cube.gcode.3mf");
    }

    #[test]
    fn handshake_and_media_ability_over_mock_stream() {
        let mut mock = MockStream::new();
        mock.push_server_frame(MAGIC_LOGIN_SERVER, 1, &[0, 0, 0, 0]);
        mock.push_ctrl_reply(
            &json!({"mtype": MTYPE_CTRL_SETUP, "sequence": 0, "result": 0, "reply": {}}),
            None,
        );
        mock.push_ctrl_reply(
            &json!({
                "cmdtype": CMD_REQUEST_MEDIA_ABILITY,
                "mtype": MTYPE_CTRL_JSON,
                "sequence": 1,
                "result": 0,
                "reply": {
                    "api_version": 3,
                    "storage": ["emmc", "udisk"],
                    "upload_storage": ["emmc", "udisk"]
                }
            }),
            None,
        );

        let mut client = Tunnel6000Client::from_stream(mock, 0x100);
        client
            .handshake("bblp", "87654321", "02.08.02.61", 1)
            .unwrap();
        let ab = client.media_ability().unwrap();
        assert_eq!(ab.api_version, 3);
        assert!(ab.has_emmc());
        assert!(ab.has_udisk());
        assert!(!ab.has_sdcard());
        assert_eq!(ab.allow_internal_model_download, None);

        let (sent_frames, consumed) = consume_frames(&client.stream.tx);
        assert_eq!(consumed, client.stream.tx.len());
        assert_eq!(sent_frames.len(), 3);
        assert_eq!(sent_frames[0].0.magic, MAGIC_LOGIN_CLIENT);
        assert_eq!(sent_frames[0].1.len(), 16);
        assert_eq!(sent_frames[1].0.magic, MAGIC_CTRL_CLIENT);
        let setup_v: Value = serde_json::from_slice(&sent_frames[1].1).unwrap();
        assert_eq!(setup_v["mtype"], MTYPE_CTRL_SETUP);
        assert_eq!(setup_v["req"]["mtype"], MTYPE_CTRL_JSON);
        let ab_v: Value = serde_json::from_slice(&sent_frames[2].1).unwrap();
        assert_eq!(ab_v["mtype"], MTYPE_CTRL_JSON);
        assert_eq!(ab_v["cmdtype"], CMD_REQUEST_MEDIA_ABILITY);
    }

    #[test]
    fn list_info_sub_file_h2c_gate_and_delete() {
        let mut mock = MockStream::new();
        // LIST_INFO reply (seq=1)
        mock.push_ctrl_reply(
            &json!({
                "cmdtype": CMD_LIST_INFO,
                "mtype": MTYPE_CTRL_JSON,
                "sequence": 1,
                "result": 0,
                "reply": {
                    "file_lists": [{
                        "name": "benchy.gcode.3mf",
                        "path": "/media/usb0/cache/benchy.gcode.3mf",
                        "size": 12345,
                        "time": 1777418842,
                        "date": "2026-04-21 17:11:27"
                    }]
                }
            }),
            None,
        );
        // SUB_FILE reply (seq=2)
        mock.push_ctrl_reply(
            &json!({
                "cmdtype": CMD_SUB_FILE,
                "mtype": MTYPE_CTRL_JSON,
                "sequence": 2,
                "result": 0,
                "reply": {
                    "path": "/media/usb0/cache/benchy.gcode.3mf#Metadata/plate_1.png",
                    "mimetype": "",
                    "size": 8,
                    "zip": false
                }
            }),
            Some(b"\x89PNG\r\n\x1a\n"),
        );
        // FILE_DEL reply (seq=3)
        mock.push_ctrl_reply(
            &json!({
                "cmdtype": CMD_FILE_DEL,
                "mtype": MTYPE_CTRL_JSON,
                "sequence": 3,
                "result": 0
            }),
            None,
        );

        let mut client = Tunnel6000Client::from_stream(mock, 1);
        let files = client.list_models("").unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].name, "benchy.gcode.3mf");
        assert_eq!(files[0].size, 12345);

        // H2C fun2=2011FF blocks /userdata/model/ SUB_FILE locally before sending.
        let blocked = client.sub_file(
            &["/userdata/model/history/a.gcode.3mf#Metadata/plate_1.png"],
            "emmc",
            false,
            Some("2011FF"),
        );
        assert!(matches!(
            blocked,
            Err(Tunnel6000Error::InternalModelReadUnsupported)
        ));

        // USB SUB_FILE works even when fun2=2011FF.
        let thumbs = client
            .sub_file(
                &["/media/usb0/cache/benchy.gcode.3mf#Metadata/plate_1.png"],
                "",
                false,
                Some("2011FF"),
            )
            .unwrap();
        assert_eq!(thumbs.len(), 1);
        assert_eq!(thumbs[0].data, b"\x89PNG\r\n\x1a\n");

        client
            .file_delete(&["/media/usb0/cache/benchy.gcode.3mf"], "")
            .unwrap();
    }

    #[test]
    fn download_mem26_skips_param_frame_and_verifies_md5() {
        let jpeg = b"\xff\xd8\xff\xe0FAKEJPEGDATA\xff\xd9";
        let expected_md5 = md5_hex(jpeg);
        let mut mock = MockStream::new();
        // Frame 1: mem_dl_param_size metadata frame (MUST be skipped)
        mock.push_ctrl_reply(
            &json!({
                "cmdtype": CMD_FILE_DOWNLOAD,
                "mtype": MTYPE_CTRL_JSON,
                "sequence": 1,
                "result": RESULT_CONTINUE,
                "reply": {
                    "mem_dl_param_size": 12,
                    "total": jpeg.len(),
                    "size": 0
                }
            }),
            Some(br#"{"result":0}"#),
        );
        // Frame 2: first half of JPEG
        mock.push_ctrl_reply(
            &json!({
                "cmdtype": CMD_FILE_DOWNLOAD,
                "mtype": MTYPE_CTRL_JSON,
                "sequence": 1,
                "result": RESULT_CONTINUE,
                "reply": {
                    "offset": 0,
                    "size": 8,
                    "total": jpeg.len()
                }
            }),
            Some(&jpeg[..8]),
        );
        // Frame 3: second half + file_md5
        mock.push_ctrl_reply(
            &json!({
                "cmdtype": CMD_FILE_DOWNLOAD,
                "mtype": MTYPE_CTRL_JSON,
                "sequence": 1,
                "result": RESULT_OK,
                "reply": {
                    "offset": 8,
                    "size": jpeg.len() - 8,
                    "total": jpeg.len(),
                    "file_md5": expected_md5
                }
            }),
            Some(&jpeg[8..]),
        );

        let mut client = Tunnel6000Client::from_stream(mock, 1);
        let out = client.download_printer_preview().unwrap();
        assert_eq!(out, jpeg);

        // Verify the outgoing mem:/26 request attached mem_dl_param_size + "\n\n" + param JSON
        let (sent, consumed) = consume_frames(&client.stream.tx);
        assert_eq!(consumed, client.stream.tx.len());
        assert_eq!(sent.len(), 1);
        let (req_json, req_param) = split_json_prefix(&sent[0].1).unwrap();
        let req_v: Value = serde_json::from_slice(req_json).unwrap();
        assert_eq!(req_v["cmdtype"], CMD_FILE_DOWNLOAD);
        assert_eq!(req_v["req"]["path"], PRINTER_PREVIEW_MEM_PATH);
        assert_eq!(
            req_v["req"]["mem_dl_param_size"].as_u64(),
            Some(req_param.len() as u64)
        );
        let param_v: Value = serde_json::from_slice(req_param).unwrap();
        assert_eq!(param_v["command"], "get_project_file");
        assert_eq!(param_v["peer_host"], "studio");
        assert_eq!(param_v["sequence_id"], 1);
        assert_eq!(param_v["version"], 1);
    }

    #[test]
    fn pipelined_upload_sends_all_chunks_with_final_md5_and_brtc_url() {
        let data = vec![0x5Au8; 3000];
        let expected_md5 = md5_hex(&data);
        let mut mock = MockStream::new();
        // Stale unrelated frame before init reply (must be skipped)
        mock.push_ctrl_reply(
            &json!({"cmdtype": CMD_LIST_CHANGE_NOTIFY, "sequence": 99, "result": 0}),
            None,
        );
        // Init reply: 1 KiB chunks, FILE_EXIST (19) -> overwrite allowed
        mock.push_ctrl_reply(
            &json!({
                "cmdtype": CMD_FILE_UPLOAD,
                "mtype": MTYPE_CTRL_JSON,
                "sequence": 1,
                "result": RESULT_FILE_EXIST,
                "reply": {"chunk_size": 1, "offset": 0}
            }),
            None,
        );
        // Single terminal reply after all 3 chunks
        mock.push_ctrl_reply(
            &json!({
                "cmdtype": CMD_FILE_UPLOAD,
                "mtype": MTYPE_CTRL_JSON,
                "sequence": 1,
                "result": RESULT_OK
            }),
            None,
        );

        let mut pcts = Vec::new();
        let mut cb = |p: u8| pcts.push(p);
        let mut client = Tunnel6000Client::from_stream(mock, 1);
        let out = client
            .file_upload(&data, "emmc", "benchy.gcode.3mf", Some(&mut cb), None)
            .unwrap();
        assert_eq!(out.bytes, 3000);
        assert_eq!(out.md5_lower, expected_md5);
        assert_eq!(out.brtc_url, "brtc://emmc/benchy.gcode.3mf");
        assert_eq!(pcts.last().copied(), Some(100));

        // Verify wire frames: 1 init + 3 data chunks (1024 + 1024 + 952)
        let (sent, consumed) = consume_frames(&client.stream.tx);
        assert_eq!(consumed, client.stream.tx.len());
        assert_eq!(sent.len(), 4);

        let (j0, b0) = split_json_prefix(&sent[1].1).unwrap();
        let v0: Value = serde_json::from_slice(j0).unwrap();
        assert_eq!(v0["frag_id"], 0);
        assert_eq!(v0["req"]["offset"], 0);
        assert_eq!(v0["req"]["size"], 1024);
        assert!(v0["req"].get("file_md5").is_none());
        assert_eq!(b0.len(), 1024);

        let (j2, b2) = split_json_prefix(&sent[3].1).unwrap();
        let v2: Value = serde_json::from_slice(j2).unwrap();
        assert_eq!(v2["frag_id"], 2);
        assert_eq!(v2["req"]["offset"], 2048);
        assert_eq!(v2["req"]["size"], 952);
        assert_eq!(v2["req"]["file_md5"], expected_md5);
        assert_eq!(b2.len(), 952);
    }

    #[test]
    fn download_req_distinguishes_path_mem_and_file() {
        let r1 = build_file_download_req(1, "mem:/26", 0, None, None);
        assert_eq!(r1["req"]["path"], "mem:/26");
        assert!(r1["req"].get("file").is_none());

        let r2 = build_file_download_req(2, "/media/usb0/a.3mf", 0, None, None);
        assert_eq!(r2["req"]["path"], "/media/usb0/a.3mf");

        let r3 = build_file_download_req(3, "a.3mf", 0, None, None);
        assert_eq!(r3["req"]["file"], "a.3mf");
        assert!(r3["req"].get("path").is_none());
    }

    #[test]
    fn infers_and_filters_storage_from_file_paths() {
        assert_eq!(
            infer_storage_from_path("/userdata/model/history/cube.gcode.3mf", "udisk"),
            "emmc"
        );
        assert_eq!(
            infer_storage_from_path("/mnt/udisk/cache/a.3mf", "emmc"),
            "udisk"
        );
        assert_eq!(
            infer_storage_from_path("/media/usb0/timelapse/b.mp4", "emmc"),
            "udisk"
        );
        assert_eq!(
            infer_storage_from_path("/mnt/sdcard/c.3mf", ""),
            "sdcard"
        );
        assert_eq!(
            infer_storage_from_path("relative.3mf", "internal"),
            "emmc"
        );

        let reply = json!({
            "cmdtype": CMD_LIST_INFO,
            "result": 0,
            "reply": {
                "file_lists": [
                    {"name": "a.gcode.3mf", "path": "/userdata/model/history/a.gcode.3mf", "size": 100},
                    {"name": "b.gcode.3mf", "path": "/mnt/udisk/cache/b.gcode.3mf", "size": 200}
                ]
            }
        });
        let entries = parse_list_info_reply(&reply, "udisk").unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].storage, "emmc");
        assert_eq!(entries[1].storage, "udisk");

        let only_udisk = filter_entries_by_storage(entries.clone(), "udisk");
        assert_eq!(only_udisk.len(), 1);
        assert_eq!(only_udisk[0].name, "b.gcode.3mf");

        let only_emmc = filter_entries_by_storage(entries.clone(), "emmc");
        assert_eq!(only_emmc.len(), 1);
        assert_eq!(only_emmc[0].name, "a.gcode.3mf");

        let all = filter_entries_by_storage(entries, "");
        assert_eq!(all.len(), 2);
    }

    #[test]
    fn ctrl_setup_has_trailing_double_newline_and_t_av_modes() {
        let s1 = build_ctrl_setup_json("31B800000000001", "02.08.02.61", 1);
        assert!(s1.ends_with("\n\n"));
        assert!(s1.contains("\"t_av\":1"));

        let s0 = build_ctrl_setup_json("", "02.08.02.61", 0);
        assert!(s0.ends_with("\n\n"));
        assert!(s0.contains("\"t_av\":0"));
    }

    #[test]
    fn skip_objects_mem16_req_xml_parser_and_pick_image_rgb_decoding() {
        let param_bytes = build_mem_download_param(1, "Metadata/pick_1.png");
        let param_val: Value = serde_json::from_slice(&param_bytes).unwrap();
        assert_eq!(param_val["command"], "get_project_file");
        assert_eq!(param_val["file_rel_path"], "Metadata/pick_1.png");
        assert_eq!(param_val["peer_host"], "studio");

        let req = build_file_download_req(
            7,
            PROJECT_FILE_MEM_PATH,
            0,
            None,
            Some(param_bytes.len()),
        );
        assert_eq!(req["req"]["path"], "mem:/16");
        assert_eq!(req["req"]["mem_dl_param_size"], param_bytes.len());

        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<config>
  <plate>
    <metadata key="index" value="1"/>
    <metadata key="label_object_enabled" value="true"/>
    <object identify_id="1" name="Gear &amp; Housing"/>
    <object identify_id="258" name="Carrier &quot;B&quot;"/>
    <object identify_id="3" name="Cap"/>
  </plate>
  <plate>
    <metadata key="index" value="2"/>
    <metadata key="label_object_enabled" value="false"/>
    <object identify_id="9" name="Other Plate"/>
  </plate>
</config>"#;
        let p1 = parse_skip_objects_slice_info(xml, 1);
        assert!(p1.label_object_enabled);
        assert!(p1.can_skip());
        assert_eq!(p1.objects.len(), 3);
        assert_eq!(p1.objects[0].identify_id, 1);
        assert_eq!(p1.objects[0].name, "Gear & Housing");
        assert_eq!(p1.objects[1].identify_id, 258);
        assert_eq!(p1.objects[1].name, "Carrier \"B\"");
        assert_eq!(p1.objects[2].identify_id, 3);

        let p2 = parse_skip_objects_slice_info(xml, 2);
        assert!(!p2.label_object_enabled);
        assert!(!p2.can_skip());
        assert_eq!(p2.objects.len(), 1);
        assert_eq!(p2.objects[0].identify_id, 9);

        // RGB -> identify_id: R | (G << 8) | (B << 16)
        assert_eq!(decode_pick_image_rgb(0x02, 0x01, 0x00), 258);

        // 2x2 RGBA test image
        let rgba = vec![
            0, 0, 0, 255, // (0,0) background
            1, 0, 0, 255, // (1,0) id=1
            2, 1, 0, 255, // (0,1) id=258
            1, 0, 0, 255, // (1,1) id=1
        ];
        assert_eq!(pick_image_id_at(&rgba, 2, 2, 0, 0), 0);
        assert_eq!(pick_image_id_at(&rgba, 2, 2, 1, 0), 1);
        assert_eq!(pick_image_id_at(&rgba, 2, 2, 0, 1), 258);
        let bounds = extract_pick_image_bounds(&rgba, 2, 2);
        assert_eq!(bounds.get(&1), Some(&(1, 0, 1, 1)));
        assert_eq!(bounds.get(&258), Some(&(0, 1, 0, 1)));
    }
}
