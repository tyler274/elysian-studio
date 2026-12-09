//! TUTK AV transport layer: framed 0x0c packets with RS-FEC recovery, legacy
//! slice fallback, H.264/MJPEG frame reassembly, IOCtrl `0x3001` remote file
//! browser framing, and `liveview.prepare` / `tutk_server` readiness helpers.
//!
//! Clean-room port of OBN `TutkSession.cpp`.

use std::collections::BTreeMap;
use std::net::Ipv4Addr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use elysian_device::Frame;
use openh264::formats::YUVSource;
use rand::RngCore;

use crate::camera::{
    jpeg_to_frame, new_h264_decoder, CameraError, CameraFrameStats, CameraTransport,
};
use crate::cloud_api::CameraCreds;

use super::fec;
use super::iotc::{iotc_open_path_with_mode, IotcConn, IotcPath, RecvAppData, TutkPathMode, UID_LEN};

pub const AV_ACCOUNT: &str = "admin";
pub const AV_VERSION: u16 = 0x000b;

pub const TYPE_FRAMED: u8 = 0x0c;
pub const TYPE_HEARTBEAT: u8 = 0x09;
pub const TYPE_PROBE: u8 = 0x0a;
pub const TYPE_PROBE_ACK: u8 = 0x0b;

pub const IO_TYPE_IPCAM_START: u32 = 0x01ff;
pub const IO_TYPE_IPCAM_STOP: u32 = 0x02ff;
/// PrinterFileSystem / `ft_*` JSON RPC carried as an IOCtrl (`Studio CTRL_TYPE`).
pub const IO_TYPE_CTRL: u32 = 0x3001;

pub const SLICE_HEADER_LEN: usize = 20;
pub const MAX_IOCTRL_SLICE_DATA: usize = 1024;
#[allow(dead_code)]
pub const MAX_CTRL_LEN: usize = 32 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TutkMode {
    /// Sends `IPCAM_START` after AV login; delivers H.264 Annex-B or JPEG frames.
    Video,
    /// No `IPCAM_START`; `send_ctrl` sends IOCtrl `0x3001` JSON RPCs and replies
    /// arrive as stream frames (`<json>[\n\n<binary>]`). Requires framed transport.
    Ctrl,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TutkSessionParams {
    /// 20-character device UID (uppercase).
    pub uid: String,
    /// DTLS PSK source and AV login password.
    pub passwd: String,
    /// 8-character key for LAN discovery and rendezvous.
    pub authkey: String,
    /// Master/relay region (`"cn"`, `"eu"`, or `"us"`).
    pub region: String,
    /// Relay subdomain (defaults to `uid`).
    pub relay_id: String,
    /// Optional known LAN IPv4 of the printer to target directly during discovery.
    pub lan_hint: Option<Ipv4Addr>,
    /// Transport path selection (`Auto` = LAN+Cloud race, `CloudOnly` = skip LAN `:32761`,
    /// `RelayOnly` = force `:3478` relay).
    pub path_mode: TutkPathMode,
}

impl TutkSessionParams {
    pub fn from_creds(creds: &CameraCreds, lan_hint: Option<Ipv4Addr>) -> Result<Self, CameraError> {
        let uid = creds.uid.trim().to_ascii_uppercase();
        if uid.len() != UID_LEN {
            return Err(CameraError::Message(format!(
                "TUTK uid must be {UID_LEN} chars, got '{}'",
                creds.uid
            )));
        }
        if creds.passwd.is_empty() {
            return Err(CameraError::Message(
                "TUTK passwd missing from ttcode".into(),
            ));
        }
        let region = match creds.region.trim().to_ascii_lowercase().as_str() {
            "cn" | "china" | "zh" => "cn",
            "eu" | "europe" => "eu",
            _ => "us",
        }
        .to_string();
        let relay_id = if creds.channel.trim().is_empty() {
            uid.clone()
        } else {
            creds.channel.trim().to_string()
        };
        Ok(Self {
            uid,
            passwd: creds.passwd.clone(),
            authkey: creds.authkey.clone(),
            region,
            relay_id,
            lan_hint,
            path_mode: TutkPathMode::Auto,
        })
    }

    pub fn with_path_mode(mut self, mode: TutkPathMode) -> Self {
        self.path_mode = mode;
        if mode != TutkPathMode::Auto {
            self.lan_hint = None;
        }
        self
    }
}

/// One reassembled payload delivered by [`TutkSession`] (H.264 Annex-B, JPEG, or Ctrl reply).
#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct TutkFrame {
    pub data: Vec<u8>,
    pub pts_us: i64,
    pub keyframe: bool,
}

/// Parsed IOCtrl `0x3001` file-browser reply (`<json>[\n\n<binary>]`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TutkCtrlReply {
    pub json: String,
    pub binary: Vec<u8>,
}

impl TutkCtrlReply {
    pub fn parse(raw: &[u8]) -> Result<Self, CameraError> {
        if let Some(pos) = raw.windows(2).position(|w| w == b"\n\n") {
            let json = String::from_utf8_lossy(&raw[..pos]).into_owned();
            let binary = raw[pos + 2..].to_vec();
            Ok(Self { json, binary })
        } else {
            let json = String::from_utf8_lossy(raw)
                .trim_end_matches('\0')
                .to_string();
            Ok(Self {
                json,
                binary: Vec::new(),
            })
        }
    }
}

/// Readiness of the printer's TUTK server after a cloud `/ttcode` mint triggers
/// `liveview.prepare`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
pub enum TutkReadiness {
    Ready,
    Disabled,
    Pending,
    Unknown,
}

/// Inspect a printer MQTT `report` JSON payload for `liveview.prepare` completion
/// or `print.ipcam.tutk_server` state (`"enable"` / `"disable"`).
#[allow(dead_code)]
pub fn parse_tutk_server_ready(report_json: &str) -> TutkReadiness {
    let Ok(val) = serde_json::from_str::<serde_json::Value>(report_json) else {
        return TutkReadiness::Unknown;
    };
    if let Some(lv) = val.get("liveview") {
        let cmd = lv.get("command").and_then(|v| v.as_str()).unwrap_or("");
        if cmd == "prepare" {
            let result = lv
                .get("result")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            let err_code = lv.get("err_code").and_then(|v| v.as_i64()).unwrap_or(0);
            if matches!(result.as_str(), "success" | "succeed")
                || (result.is_empty() && err_code == 0 && lv.get("reason").is_none())
            {
                return TutkReadiness::Ready;
            }
            if result == "failed" || err_code != 0 {
                return TutkReadiness::Disabled;
            }
            return TutkReadiness::Pending;
        }
    }
    if let Some(status) = val
        .get("print")
        .and_then(|p| p.get("ipcam"))
        .and_then(|i| i.get("tutk_server"))
        .and_then(|v| v.as_str())
    {
        return match status.trim().to_ascii_lowercase().as_str() {
            "enable" | "enabled" | "on" | "1" => TutkReadiness::Ready,
            "disable" | "disabled" | "off" | "0" => TutkReadiness::Disabled,
            _ => TutkReadiness::Unknown,
        };
    }
    TutkReadiness::Unknown
}

/// Poll a caller-supplied readiness check until the printer reports
/// `liveview.prepare` success / `ipcam.tutk_server == "enable"` or `timeout` expires.
pub fn wait_for_tutk_ready<F>(
    timeout: Duration,
    poll_interval: Duration,
    mut check: F,
) -> TutkReadiness
where
    F: FnMut() -> TutkReadiness,
{
    let deadline = Instant::now() + timeout;
    let sleep_step = poll_interval.max(Duration::from_millis(5));
    let mut last = check();
    if last == TutkReadiness::Ready {
        return TutkReadiness::Ready;
    }
    while Instant::now() < deadline {
        let remain = deadline.saturating_duration_since(Instant::now());
        std::thread::sleep(sleep_step.min(remain));
        last = check();
        if last == TutkReadiness::Ready {
            return TutkReadiness::Ready;
        }
    }
    last
}

// ---------------------------------------------------------------------------
// Wire packet builders (pure functions, unit-tested)
// ---------------------------------------------------------------------------

#[inline]
fn put_le16(p: &mut [u8], v: u16) {
    p[..2].copy_from_slice(&v.to_le_bytes());
}

#[inline]
fn put_le32(p: &mut [u8], v: u32) {
    p[..4].copy_from_slice(&v.to_le_bytes());
}

#[inline]
fn get_le16(p: &[u8]) -> u16 {
    u16::from_le_bytes([p[0], p[1]])
}

#[inline]
fn get_le32(p: &[u8]) -> u32 {
    u32::from_le_bytes([p[0], p[1], p[2], p[3]])
}

fn put_av_header(pkt: &mut [u8], pkt_type: u8, flag: u8, out_seq: &mut u16) {
    pkt[0] = pkt_type;
    pkt[1] = flag;
    put_le16(&mut pkt[2..4], AV_VERSION);
    put_le16(&mut pkt[4..6], *out_seq);
    *out_seq = out_seq.wrapping_add(1);
}

/// Build the 570-byte AV login packet (`step` = `0x00` then `0x20`).
pub fn build_av_login(
    step: u8,
    nonce: u32,
    framed: bool,
    passwd: &str,
    uid_upper: &str,
) -> Vec<u8> {
    let mut pkt = vec![0u8; 570];
    let (hdr, pl) = pkt.split_at_mut(24);
    put_le16(&mut hdr[2..4], AV_VERSION);
    put_le16(&mut hdr[16..18], 546);
    put_le32(&mut hdr[20..24], nonce);

    pl[..AV_ACCOUNT.len()].copy_from_slice(AV_ACCOUNT.as_bytes());
    let pw = passwd.as_bytes();
    let pn = pw.len().min(256);
    pl[257..257 + pn].copy_from_slice(&pw[..pn]);

    if framed {
        hdr[1] = step;
        hdr[18] = u8::from(step == 0x00);
        put_le32(&mut pl[514..518], 1);
        put_le32(&mut pl[518..522], 4);
        put_le32(&mut pl[522..526], 0x001f_07fb);
        put_le32(&mut pl[536..540], 3);
        put_le32(&mut pl[542..546], 1);
    } else {
        hdr[0] = step;
        let ub = uid_upper.as_bytes();
        let un = ub.len().min(UID_LEN);
        pl[518..518 + un].copy_from_slice(&ub[..un]);
        put_le32(&mut pl[542..546], 2);
    }
    pkt
}

/// Build a single-slice IOCtrl body (24 + `data.len()` bytes).
#[allow(dead_code)]
pub fn build_ioctrl_body(io_type: u32, data: &[u8], index: u16) -> Vec<u8> {
    let mut out = vec![0u8; 24 + data.len()];
    out[1] = 0x70;
    put_le16(&mut out[2..4], index);
    put_le32(&mut out[4..8], 1); // slice count = 1, slice index = 0
    put_le32(&mut out[8..12], (4 + data.len()) as u32);
    put_le32(&mut out[12..16], index as u32);
    put_le32(&mut out[20..24], io_type);
    out[24..].copy_from_slice(data);
    out
}

/// Build one or more IOCtrl AV packets (framed `0x0c` or legacy `0x00`),
/// automatically splitting payloads larger than 1020 bytes across 1024-byte
/// control slices per `research/06.07-tutk.md` §6.7.4.
pub fn build_ioctrl_packets(
    framed: bool,
    io_type: u32,
    data: &[u8],
    out_seq: &mut u16,
    ctrl_slice_seq: &mut u16,
    req_index: u32,
) -> Vec<Vec<u8>> {
    let mut full = Vec::with_capacity(4 + data.len());
    full.extend_from_slice(&io_type.to_le_bytes());
    full.extend_from_slice(data);

    let slice_count = full.len().div_ceil(MAX_IOCTRL_SLICE_DATA).max(1);
    let hdr_len = if framed { 16 } else { 8 };
    let mut packets = Vec::with_capacity(slice_count);

    for (slice_idx, chunk) in full.chunks(MAX_IOCTRL_SLICE_DATA).enumerate() {
        let mut pkt = vec![0u8; hdr_len + 20 + chunk.len()];
        put_av_header(
            &mut pkt,
            if framed { TYPE_FRAMED } else { 0x00 },
            if framed { 0x00 } else { 0x70 },
            out_seq,
        );
        let body = &mut pkt[hdr_len..];
        body[0] = 0x00;
        body[1] = 0x70;
        let sseq = if framed {
            let s = *ctrl_slice_seq;
            *ctrl_slice_seq = ctrl_slice_seq.wrapping_add(1);
            s
        } else {
            0
        };
        put_le16(&mut body[2..4], sseq);
        put_le16(&mut body[4..6], slice_count as u16);
        put_le16(&mut body[6..8], slice_idx as u16);
        put_le32(&mut body[8..12], chunk.len() as u32);
        put_le32(&mut body[12..16], if framed { req_index } else { 0 });
        body[20..20 + chunk.len()].copy_from_slice(chunk);
        packets.push(pkt);
    }
    packets
}

pub fn starts_with_start_code(p: &[u8]) -> bool {
    (p.len() >= 3 && p[0] == 0 && p[1] == 0 && p[2] == 1)
        || (p.len() >= 4 && p[0] == 0 && p[1] == 0 && p[2] == 0 && p[3] == 1)
}

pub fn is_jpeg(p: &[u8]) -> bool {
    p.len() >= 2 && p[0] == 0xff && p[1] == 0xd8
}

pub fn h264_is_keyframe(p: &[u8]) -> bool {
    let off = if p.len() >= 4 && p[2] == 0 { 4 } else { 3 };
    if p.len() <= off {
        return false;
    }
    let nal = p[off] & 0x1f;
    nal == 5 || nal == 7
}

// ---------------------------------------------------------------------------
// Legacy slice assembler
// ---------------------------------------------------------------------------

#[derive(Default)]
struct LegacyAssembler {
    frame_no: u32,
    active: bool,
    total: u16,
    slices: BTreeMap<u16, Vec<u8>>,
}

impl LegacyAssembler {
    fn add(&mut self, fno: u32, idx: u16, cnt: u16, data: &[u8]) -> bool {
        if !self.active || fno != self.frame_no {
            self.frame_no = fno;
            self.active = true;
            self.total = cnt.max(1);
            self.slices.clear();
        }
        self.slices.insert(idx, data.to_vec());
        self.slices.len() >= self.total as usize
    }

    fn take(&mut self) -> Vec<u8> {
        let mut out = Vec::new();
        for s in self.slices.values() {
            out.extend_from_slice(s);
        }
        self.slices.clear();
        self.active = false;
        self.total = 0;
        out
    }
}

// ---------------------------------------------------------------------------
// Framed AV transport: SliceHeader, FecReceiver, FrameQueue, LinkState
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SliceHeader {
    pub kind: u8,
    pub count: u16,
    pub index: u16,
    pub info_len: u16,
    pub len: u16,
    pub frame_no: u32,
}

pub fn parse_slice_header(p: &[u8]) -> Option<SliceHeader> {
    if p.len() < SLICE_HEADER_LEN {
        return None;
    }
    let last = p[1] == 1;
    let kind = p[0];
    let count = get_le16(&p[4..6]);
    if count == 0 {
        return None;
    }
    let index = if last { count - 1 } else { get_le16(&p[6..8]) };
    let info_len = if last { get_le16(&p[6..8]) } else { 0 };
    let len = get_le16(&p[8..10]);
    let frame_no = get_le32(&p[12..16]);
    if index >= count || SLICE_HEADER_LEN + len as usize > p.len() {
        return None;
    }
    Some(SliceHeader {
        kind,
        count,
        index,
        info_len,
        len,
        frame_no,
    })
}

struct FecGroup {
    k: u8,
    m: u8,
    blocks: Vec<Vec<u8>>,
    data_have: usize,
    parity_have: usize,
    max_data: i32,
    len: usize,
    closed: bool,
}

pub struct FecReceiver {
    pub recovered: usize,
    pub lost: usize,
    groups: BTreeMap<u16, FecGroup>,
    newest: u16,
    have_newest: bool,
}

impl Default for FecReceiver {
    fn default() -> Self {
        Self {
            recovered: 0,
            lost: 0,
            groups: BTreeMap::new(),
            newest: 0,
            have_newest: false,
        }
    }
}

impl FecReceiver {
    const KEEP_GROUPS: i16 = 8;

    pub fn add<F>(&mut self, group: u16, idx: u8, k: u8, m: u8, body: &[u8], mut on_slice: F)
    where
        F: FnMut(&[u8]),
    {
        if k == 0 || (idx as usize) >= (k as usize) + (m as usize) || body.is_empty() {
            return;
        }
        if self.have_newest {
            let d = group.wrapping_sub(self.newest) as i16;
            if d < -Self::KEEP_GROUPS {
                return;
            }
            if d > 0 {
                self.advance(group);
            }
        } else {
            self.have_newest = true;
            self.newest = group;
        }

        let g = self.groups.entry(group).or_insert_with(|| FecGroup {
            k,
            m,
            blocks: vec![Vec::new(); (k as usize) + (m as usize)],
            data_have: 0,
            parity_have: 0,
            max_data: -1,
            len: 0,
            closed: false,
        });
        if g.closed || g.k != k || g.m != m || !g.blocks[idx as usize].is_empty() {
            return;
        }

        if idx < k {
            g.blocks[idx as usize] = body.to_vec();
            g.data_have += 1;
            g.max_data = g.max_data.max(idx as i32);
            on_slice(body);
        } else {
            if body.len() < SLICE_HEADER_LEN {
                return;
            }
            let len = get_le16(&body[8..10]) as usize;
            if len == 0 || SLICE_HEADER_LEN + len > body.len() || (g.len != 0 && g.len != len) {
                return;
            }
            g.len = len;
            g.blocks[idx as usize] = body[SLICE_HEADER_LEN..SLICE_HEADER_LEN + len].to_vec();
            g.parity_have += 1;
        }

        if g.data_have == g.k as usize {
            g.closed = true;
        } else if g.len != 0 && g.data_have + g.parity_have >= g.k as usize {
            let mut missing = vec![false; g.k as usize];
            let mut blocks = g.blocks.clone();
            for i in 0..g.k as usize {
                missing[i] = blocks[i].is_empty();
                if !missing[i] {
                    blocks[i].resize(g.len, 0);
                }
            }
            g.closed = true;
            let k_usize = g.k as usize;
            let coded_len = g.len;
            let data_have = g.data_have;
            if !fec::recover(&mut blocks, k_usize, coded_len) {
                self.lost += k_usize - data_have;
                return;
            }
            for i in 0..k_usize {
                if !missing[i] {
                    continue;
                }
                let Some(h) = parse_slice_header(&blocks[i]) else {
                    self.lost += 1;
                    continue;
                };
                self.recovered += 1;
                on_slice(&blocks[i][..SLICE_HEADER_LEN + h.len as usize]);
            }
        } else if idx as usize == (k as usize) + (m as usize) - 1 {
            g.closed = true;
            self.lost += (g.k as usize) - g.data_have;
        }
    }

    pub fn has_holes(&self) -> bool {
        self.groups
            .values()
            .any(|g| !g.closed && (g.data_have as i32) < g.max_data + 1)
    }

    fn advance(&mut self, group: u16) {
        self.newest = group;
        let newest = self.newest;
        let mut to_remove = Vec::new();
        for (&gid, g) in &mut self.groups {
            let age = newest.wrapping_sub(gid) as i16;
            if age > 0 && !g.closed {
                g.closed = true;
                self.lost += (g.k as usize) - g.data_have;
            }
            if age > Self::KEEP_GROUPS || age < -Self::KEEP_GROUPS {
                to_remove.push(gid);
            }
        }
        for gid in to_remove {
            self.groups.remove(&gid);
        }
    }
}

struct PendingFrame {
    count: u16,
    info_len: u16,
    kind: u8,
    first: Instant,
    slices: BTreeMap<u16, Vec<u8>>,
}

pub struct FrameQueue {
    pub dropped: usize,
    pub any_frame: bool,
    pending: BTreeMap<u32, PendingFrame>,
    next: u32,
    have_next: bool,
    need_key: bool,
}

impl Default for FrameQueue {
    fn default() -> Self {
        Self {
            dropped: 0,
            any_frame: false,
            pending: BTreeMap::new(),
            next: 0,
            have_next: false,
            need_key: true,
        }
    }
}

impl FrameQueue {
    pub fn add(&mut self, h: SliceHeader, payload: &[u8]) {
        if self.have_next && (h.frame_no.wrapping_sub(self.next) as i32) < 0 {
            return;
        }
        let f = self.pending.entry(h.frame_no).or_insert_with(|| PendingFrame {
            count: h.count,
            info_len: 0,
            kind: h.kind,
            first: Instant::now(),
            slices: BTreeMap::new(),
        });
        if h.count != f.count {
            return;
        }
        if h.info_len != 0 {
            f.info_len = h.info_len;
        }
        f.kind = h.kind;
        f.slices.insert(h.index, payload[..h.len as usize].to_vec());
    }

    pub fn flush<F>(&mut self, holes: bool, mut emit: F)
    where
        F: FnMut(&[u8], bool),
    {
        while let Some(&fno) = self.pending.keys().next() {
            let gap = self.have_next && fno != self.next;
            let (complete, expired) = {
                let f = &self.pending[&fno];
                (
                    f.slices.len() == f.count as usize,
                    f.first.elapsed() > Duration::from_millis(500),
                )
            };
            if complete && !gap {
                let f = self.pending.remove(&fno).unwrap();
                self.deliver(f, &mut emit);
                self.next = fno.wrapping_add(1);
                self.have_next = true;
                continue;
            }
            let later_started = gap || self.pending.len() > 1;
            if !later_started || (holes && !expired) {
                break;
            }
            self.need_key = true;
            if gap {
                self.dropped += fno.wrapping_sub(self.next) as usize;
                self.next = fno;
                continue;
            }
            self.dropped += 1;
            self.next = fno.wrapping_add(1);
            self.have_next = true;
            self.pending.remove(&fno);
        }
    }

    fn deliver<F>(&mut self, f: PendingFrame, emit: &mut F)
    where
        F: FnMut(&[u8], bool),
    {
        if f.kind == 4 {
            return; // audio
        }
        let mut data = Vec::new();
        for s in f.slices.values() {
            data.extend_from_slice(s);
        }
        let mut len = data.len();
        let mut key = f.kind == 5 || is_jpeg(&data);
        if f.info_len != 0 && len > f.info_len as usize {
            len -= f.info_len as usize;
            if len + 2 < data.len() && data[len + 2] == 1 {
                key = true;
            }
        }
        if !key && starts_with_start_code(&data[..len]) {
            key = h264_is_keyframe(&data[..len]);
        }
        if self.need_key && !key && !self.any_frame {
            self.dropped += 1;
            return;
        }
        self.need_key = false;
        emit(&data[..len], key);
    }
}

struct LinkState {
    rx_newest: u16,
    rx_any: bool,
    hb_reported: u16,
    hb_count: u16,
    hb_first: bool,
    probe_first: bool,
    rx_since_ack: u16,
    rtt_ms: u16,
    last_hb: Instant,
    last_probe: Instant,
    epoch_start: Instant,
}

impl LinkState {
    fn new() -> Self {
        let now = Instant::now();
        Self {
            rx_newest: 0xffff,
            rx_any: false,
            hb_reported: 0xffff,
            hb_count: 0,
            hb_first: true,
            probe_first: true,
            rx_since_ack: 0,
            rtt_ms: 50,
            last_hb: now,
            last_probe: now,
            epoch_start: now,
        }
    }

    fn now_ms16(&self) -> u16 {
        self.epoch_start.elapsed().as_millis() as u16
    }

    fn note_stream_packet(&mut self, counter: u16) {
        if !self.rx_any || (counter.wrapping_sub(self.rx_newest) as i16) > 0 {
            self.rx_newest = counter;
        }
        self.rx_any = true;
    }
}

// ---------------------------------------------------------------------------
// Active TUTK session runner (Video & Ctrl modes)
// ---------------------------------------------------------------------------

pub struct TutkSession {
    conn: IotcConn,
    params: TutkSessionParams,
    mode: TutkMode,
    framed: bool,
    out_seq: u16,
    ctrl_slice_seq: u16,
    ioctrl_req_idx: u32,
    login_nonce: u32,
    link: LinkState,
    started: Instant,
    ready: bool,
    fecs: FecReceiver,
    frames_q: FrameQueue,
    legacy: LegacyAssembler,
    ack_count: u16,
    start_triggers: usize,
    frames_delivered: usize,
    pending_frames: std::collections::VecDeque<TutkFrame>,
}

fn sleep_cancellable(dur: Duration, cancelled: &AtomicBool) -> bool {
    let deadline = Instant::now() + dur;
    while Instant::now() < deadline {
        if cancelled.load(Ordering::Relaxed) {
            return false;
        }
        let step = deadline
            .saturating_duration_since(Instant::now())
            .min(Duration::from_millis(25));
        if !step.is_zero() {
            std::thread::sleep(step);
        }
    }
    !cancelled.load(Ordering::Relaxed)
}

#[allow(dead_code)]
impl TutkSession {
    /// Connect to the printer (honoring `params.path_mode`),
    /// complete DTLS 1.2 PSK, perform AV login, and start video (in `Video` mode).
    pub fn connect(
        params: TutkSessionParams,
        mode: TutkMode,
        cancelled: &Arc<AtomicBool>,
    ) -> Result<Self, CameraError> {
        let mut last_err = CameraError::Message("TUTK connect cancelled".into());

        for attempt in 1..=3 {
            if cancelled.load(Ordering::Relaxed) {
                return Err(CameraError::Message("TUTK connect cancelled".into()));
            }
            let mut conn = match iotc_open_path_with_mode(
                &params.uid,
                &params.relay_id,
                &params.region,
                &params.authkey,
                params.lan_hint,
                params.path_mode,
                cancelled,
            ) {
                Ok(c) => c,
                Err(err) => {
                    last_err = err;
                    if !sleep_cancellable(Duration::from_millis(400), cancelled) {
                        return Err(CameraError::Message("TUTK connect cancelled".into()));
                    }
                    continue;
                }
            };
            tracing::info!(
                target: "elysian_protocol::tutk",
                path = ?conn.path(),
                path_mode = ?params.path_mode,
                attempt,
                "TUTK IOTC path established"
            );

            if let Err(err) = conn.dtls_handshake_cancellable(&params.passwd, AV_ACCOUNT, cancelled)
            {
                last_err = err;
                conn.close();
                if !sleep_cancellable(Duration::from_millis(400), cancelled) {
                    return Err(CameraError::Message("TUTK connect cancelled".into()));
                }
                continue;
            }

            let mut session = Self {
                conn,
                params: params.clone(),
                mode,
                framed: true,
                out_seq: 1,
                ctrl_slice_seq: 0,
                ioctrl_req_idx: 0,
                login_nonce: rand::rngs::OsRng.next_u32(),
                link: LinkState::new(),
                started: Instant::now(),
                ready: false,
                fecs: FecReceiver::default(),
                frames_q: FrameQueue {
                    any_frame: mode == TutkMode::Ctrl,
                    ..FrameQueue::default()
                },
                legacy: LegacyAssembler::default(),
                ack_count: 1,
                start_triggers: 0,
                frames_delivered: 0,
                pending_frames: std::collections::VecDeque::new(),
            };

            session.send_login()?;

            if let Ok(RecvAppData::Data(resp)) =
                session.conn.recv_app_data(Duration::from_millis(800))
            {
                if resp.len() >= 40 && resp[0] == 0x00 && resp[1] == 0x21 {
                    if session.framed && get_le32(&resp[36..40]) == 0 {
                        if mode == TutkMode::Ctrl {
                            return Err(CameraError::Message(
                                "TUTK printer does not support framed transport (required for 0x3001 ctrl)".into(),
                            ));
                        }
                        session.framed = false;
                        session.send_login()?;
                    } else if mode == TutkMode::Ctrl {
                        session.ready = true;
                    }
                }
            }

            if session.framed {
                let _ = session.send_probe();
                let _ = session.send_start();
                let _ = session.send_heartbeat();
                let now = Instant::now();
                session.link.last_hb = now;
                session.link.last_probe = now;
            } else {
                let _ = session.send_start();
            }
            return Ok(session);
        }

        Err(last_err)
    }

    pub fn path(&self) -> IotcPath {
        self.conn.path()
    }

    pub fn transport(&self) -> CameraTransport {
        match self.conn.path() {
            IotcPath::Lan => CameraTransport::TutkLan,
            IotcPath::P2p => CameraTransport::TutkP2p,
            IotcPath::Relay => CameraTransport::TutkRelay,
        }
    }

    pub fn stats(&self) -> CameraFrameStats {
        CameraFrameStats {
            transport: Some(self.transport()),
            fec_recovered: self.fecs.recovered,
            fec_lost: self.fecs.lost,
            frames_dropped: self.frames_q.dropped,
        }
    }

    pub fn is_framed(&self) -> bool {
        self.framed
    }

    pub fn is_ready(&self) -> bool {
        self.ready
    }

    fn send_login(&mut self) -> Result<(), CameraError> {
        let n0 = if self.framed {
            self.login_nonce
        } else {
            let s = self.out_seq as u32;
            self.out_seq = self.out_seq.wrapping_add(1);
            s
        };
        let n1 = if self.framed {
            self.login_nonce.wrapping_add(1)
        } else {
            let s = self.out_seq as u32;
            self.out_seq = self.out_seq.wrapping_add(1);
            s
        };
        let a = build_av_login(0x00, n0, self.framed, &self.params.passwd, &self.params.uid);
        let b = build_av_login(0x20, n1, self.framed, &self.params.passwd, &self.params.uid);
        self.conn.send_app_data(&a)?;
        self.conn.send_app_data(&b)?;
        Ok(())
    }

    pub fn send_ioctrl(&mut self, io_type: u32, data: &[u8]) -> Result<(), CameraError> {
        let req_idx = self.ioctrl_req_idx;
        if self.framed {
            self.ioctrl_req_idx = self.ioctrl_req_idx.wrapping_add(1);
        }
        let pkts = build_ioctrl_packets(
            self.framed,
            io_type,
            data,
            &mut self.out_seq,
            &mut self.ctrl_slice_seq,
            req_idx,
        );
        for pkt in pkts {
            self.conn.send_app_data(&pkt)?;
        }
        Ok(())
    }

    fn send_channel_ioctrl(&mut self, io_type: u32, channel: u32) -> Result<(), CameraError> {
        let mut data = [0u8; 8];
        put_le32(&mut data[0..4], channel);
        self.send_ioctrl(io_type, &data)
    }

    fn send_start(&mut self) -> Result<(), CameraError> {
        if self.mode == TutkMode::Ctrl {
            return Ok(());
        }
        self.send_channel_ioctrl(IO_TYPE_IPCAM_START, 0)?;
        if !self.framed {
            self.send_channel_ioctrl(IO_TYPE_IPCAM_START, 1)?;
        }
        Ok(())
    }

    pub fn send_stop(&mut self) {
        if self.mode == TutkMode::Ctrl {
            return;
        }
        let _ = self.send_channel_ioctrl(IO_TYPE_IPCAM_STOP, 0);
        if !self.framed {
            let _ = self.send_channel_ioctrl(IO_TYPE_IPCAM_STOP, 1);
        }
    }

    /// Send a `PrinterFileSystem` JSON RPC command over IOCtrl `0x3001` (optionally
    /// with `\n\n` + binary payload appended).
    pub fn send_ctrl(&mut self, payload: &[u8]) -> Result<(), CameraError> {
        if payload.is_empty() || payload.len() > MAX_CTRL_LEN {
            return Err(CameraError::Message(format!(
                "TUTK ctrl payload size {} out of bounds (1..={MAX_CTRL_LEN})",
                payload.len()
            )));
        }
        self.send_ioctrl(IO_TYPE_CTRL, payload)
    }

    fn send_transport_ack(&mut self, pkt_seq: u16) {
        let mut ack = [0u8; 20];
        put_av_header(&mut ack, TYPE_PROBE_ACK, 0, &mut self.out_seq);
        put_le16(&mut ack[8..10], pkt_seq);
        put_le16(&mut ack[10..12], 1);
        put_le16(&mut ack[12..14], self.ack_count);
        self.ack_count = self.ack_count.wrapping_add(1);
        let _ = self.conn.send_app_data(&ack);
    }

    fn send_heartbeat(&mut self) -> Result<(), CameraError> {
        let mut pkt = [0u8; 24];
        put_av_header(&mut pkt, TYPE_HEARTBEAT, 0, &mut self.out_seq);
        if self.link.hb_first {
            pkt[8..14].fill(0xff);
            self.link.hb_first = false;
        } else {
            let newest = if self.link.rx_any {
                self.link.rx_newest
            } else {
                0xffff
            };
            put_le16(&mut pkt[8..10], self.link.hb_reported);
            put_le16(&mut pkt[10..12], newest);
            put_le32(&mut pkt[12..16], 1);
            self.link.hb_reported = newest;
        }
        put_le16(&mut pkt[18..20], self.link.hb_count);
        self.link.hb_count = self.link.hb_count.wrapping_add(1);
        put_le16(&mut pkt[20..22], self.link.now_ms16());
        self.conn.send_app_data(&pkt)
    }

    fn send_probe(&mut self) -> Result<(), CameraError> {
        let mut pkt = [0u8; 16];
        put_av_header(&mut pkt, TYPE_PROBE, 0x08, &mut self.out_seq);
        put_le16(&mut pkt[8..10], self.link.now_ms16());
        put_le16(&mut pkt[10..12], self.link.rtt_ms);
        put_le32(&mut pkt[12..16], if self.link.probe_first { 0x30 } else { 1 });
        self.link.probe_first = false;
        self.conn.send_app_data(&pkt)
    }

    fn send_probe_ack(&mut self, echo_ts: u16) {
        let mut pkt = [0u8; 20];
        pkt[0] = TYPE_PROBE_ACK;
        put_le16(&mut pkt[2..4], AV_VERSION);
        pkt[6] = 0x1f;
        put_le16(&mut pkt[8..10], echo_ts);
        put_le16(&mut pkt[10..12], self.link.rx_since_ack);
        put_le16(&mut pkt[12..14], self.link.rx_since_ack);
        self.link.rx_since_ack = 0;
        let _ = self.conn.send_app_data(&pkt);
    }

    fn tick_link(&mut self) {
        let now = Instant::now();
        if now.saturating_duration_since(self.link.last_hb) >= Duration::from_millis(100) {
            self.link.last_hb = now;
            let _ = self.send_heartbeat();
        }
        if now.saturating_duration_since(self.link.last_probe) >= Duration::from_millis(200) {
            self.link.last_probe = now;
            let _ = self.send_probe();
        }
    }

    /// Receive the next complete reassembled frame (H.264 Annex-B, JPEG, or Ctrl reply).
    pub fn next_frame(
        &mut self,
        timeout: Duration,
        cancelled: &AtomicBool,
    ) -> Result<Option<TutkFrame>, CameraError> {
        if let Some(f) = self.pending_frames.pop_front() {
            return Ok(Some(f));
        }

        let deadline = Instant::now() + timeout;
        let mut last_retry = Instant::now();
        let mut retries = 0usize;

        while Instant::now() < deadline && !cancelled.load(Ordering::Relaxed) {
            let now = Instant::now();
            if self.mode == TutkMode::Video
                && self.frames_delivered == 0
                && now.saturating_duration_since(last_retry) >= Duration::from_millis(1500)
            {
                retries += 1;
                if retries > 5 {
                    return Err(CameraError::Message(
                        "TUTK: no video after 5 AV login/start attempts".into(),
                    ));
                }
                last_retry = now;
                let _ = self.send_login();
                let _ = self.send_start();
            } else if self.mode == TutkMode::Ctrl
                && !self.ready
                && now.saturating_duration_since(last_retry) >= Duration::from_millis(1500)
            {
                retries += 1;
                if retries > 5 {
                    return Err(CameraError::Message(
                        "TUTK: ctrl login not accepted after 5 attempts".into(),
                    ));
                }
                last_retry = now;
                let _ = self.send_login();
            }

            if self.framed {
                self.tick_link();
            }

            let step = deadline
                .saturating_duration_since(Instant::now())
                .min(Duration::from_millis(20));
            match self.conn.recv_app_data(step)? {
                RecvAppData::Timeout => continue,
                RecvAppData::Disconnected => {
                    return Err(CameraError::Message(
                        "TUTK peer disconnected by relay".into(),
                    ));
                }
                RecvAppData::Data(pkt) => {
                    self.handle_packet(&pkt);
                    if let Some(f) = self.pending_frames.pop_front() {
                        return Ok(Some(f));
                    }
                }
            }
        }
        Ok(None)
    }

    /// Wait for the `Ctrl` AV login to be ready, send a JSON RPC via IOCtrl `0x3001`,
    /// and wait for the next non-unsolicited reply frame.
    pub fn ctrl_roundtrip(
        &mut self,
        request_json: &[u8],
        timeout: Duration,
        cancelled: &AtomicBool,
    ) -> Result<TutkCtrlReply, CameraError> {
        let deadline = Instant::now() + timeout;
        while !self.ready && Instant::now() < deadline && !cancelled.load(Ordering::Relaxed) {
            let _ = self.next_frame(Duration::from_millis(100), cancelled)?;
        }
        if !self.ready {
            return Err(CameraError::Message(
                "TUTK ctrl session did not become ready".into(),
            ));
        }
        self.send_ctrl(request_json)?;
        while Instant::now() < deadline && !cancelled.load(Ordering::Relaxed) {
            let remain = deadline.saturating_duration_since(Instant::now());
            if let Some(frame) = self.next_frame(remain, cancelled)? {
                let reply = TutkCtrlReply::parse(&frame.data)?;
                // Skip printer's one-shot unsolicited notification
                // {"cmdtype":4294967295,"result":2,"sequence":4294967295}
                if reply.json.contains("4294967295") {
                    continue;
                }
                return Ok(reply);
            }
        }
        Err(CameraError::Message("TUTK ctrl reply timed out".into()))
    }

    fn handle_packet(&mut self, pkt: &[u8]) {
        if pkt.len() < 8 || get_le16(&pkt[2..4]) != AV_VERSION {
            return;
        }
        if !self.framed {
            self.handle_legacy(pkt);
            return;
        }
        self.link.rx_since_ack = self.link.rx_since_ack.wrapping_add(1);
        match pkt[0] {
            0x00 => {
                if pkt[1] == 0x21 && self.mode == TutkMode::Ctrl {
                    self.ready = true;
                }
            }
            TYPE_FRAMED => {
                self.handle_framed(pkt);
            }
            TYPE_PROBE => {
                if pkt.len() >= 16 {
                    self.send_probe_ack(get_le16(&pkt[8..10]));
                }
            }
            TYPE_PROBE_ACK => {
                if pkt.len() >= 10 {
                    let rtt = self.link.now_ms16().wrapping_sub(get_le16(&pkt[8..10]));
                    if rtt < 5000 {
                        self.link.rtt_ms =
                            ((self.link.rtt_ms as u32 * 7 + rtt as u32) / 8) as u16;
                    }
                }
            }
            _ => {}
        }
    }

    fn handle_framed(&mut self, pkt: &[u8]) {
        let mut off = 8usize;
        if pkt[1] & 0x08 != 0 {
            if pkt.len() < 16 {
                return;
            }
            self.send_probe_ack(get_le16(&pkt[8..10]));
            off = 16;
        }
        if pkt.len() < off + 8 {
            return;
        }
        let group = get_le16(&pkt[off..off + 2]);
        let idx = pkt[off + 2];
        let k = pkt[off + 3];
        let m = get_le32(&pkt[off + 4..off + 8]);
        let body = &pkt[off + 8..];

        if k == 0 || m > 255u32.saturating_sub(k as u32) {
            return;
        }
        self.link.note_stream_packet(get_le16(&pkt[4..6]));

        let frames_q = &mut self.frames_q;
        self.fecs.add(group, idx, k, m as u8, body, |slice| {
            if let Some(h) = parse_slice_header(slice) {
                frames_q.add(h, &slice[SLICE_HEADER_LEN..]);
            }
        });

        let holes = self.fecs.has_holes();
        let started = self.started;
        let pending_frames = &mut self.pending_frames;
        let delivered = &mut self.frames_delivered;
        self.frames_q.flush(holes, |data, key| {
            *delivered += 1;
            pending_frames.push_back(TutkFrame {
                data: data.to_vec(),
                pts_us: started.elapsed().as_micros() as i64,
                keyframe: key,
            });
        });
    }

    fn handle_legacy(&mut self, pkt: &[u8]) {
        let ptype = pkt[0];
        let flag = pkt[1];
        let pkt_seq = get_le16(&pkt[4..6]);

        if ptype == 0x00 {
            match flag {
                0x21 => {
                    let _ = self.send_start();
                }
                0x10 if pkt.len() >= 24 => {
                    let mut reply = [0u8; 24];
                    reply.copy_from_slice(&pkt[..24]);
                    reply[1] = 0x11;
                    reply[9] = 0x11;
                    reply[16] = 0;
                    reply[17] = 0;
                    let _ = self.conn.send_app_data(&reply);
                    if self.start_triggers < 3 {
                        self.start_triggers += 1;
                        let _ = self.send_start();
                    }
                }
                0x70 if pkt.len() >= 24 => {
                    let mut reply = [0u8; 24];
                    reply.copy_from_slice(&pkt[..24]);
                    reply[1] = 0x71;
                    reply[16] = 0;
                    reply[17] = 0;
                    let _ = self.conn.send_app_data(&reply);
                }
                0x12 if pkt.len() >= 24 => {
                    let mut reply = [0u8; 44];
                    reply[..24].copy_from_slice(&pkt[..24]);
                    reply[1] = 0x13;
                    reply[16] = 20;
                    if pkt.len() >= 44 {
                        reply[24..44].copy_from_slice(&pkt[24..44]);
                    }
                    let _ = self.conn.send_app_data(&reply);
                }
                _ => {}
            }
            return;
        }

        if ptype != 0x01 && !(0x03..=0x08).contains(&ptype) {
            return;
        }
        if flag & 0x08 != 0 {
            self.send_transport_ack(pkt_seq);
        }
        let kind = if ptype == 0x01 { flag } else { ptype };
        if kind == 0x04 {
            return;
        }

        let extra = if flag & 0x08 != 0 { 8 } else { 0 };
        let hdr = 8 + extra;
        let data_off = 28 + extra;
        if pkt.len() <= data_off {
            return;
        }
        let slice_idx = get_le16(&pkt[hdr + 2..hdr + 4]);
        let slice_cnt = get_le16(&pkt[hdr + 4..hdr + 6]);
        let mut slice_len = get_le16(&pkt[hdr + 8..hdr + 10]) as usize;
        let frame_no = get_le32(&pkt[hdr + 12..hdr + 16]);
        if slice_len == 0 || data_off + slice_len > pkt.len() {
            slice_len = pkt.len() - data_off;
        }

        if !self
            .legacy
            .add(frame_no, slice_idx, slice_cnt, &pkt[data_off..data_off + slice_len])
        {
            return;
        }
        let frame = self.legacy.take();
        let (payload, mut key) = if is_jpeg(&frame) {
            (&frame[..], true)
        } else if frame.len() > 16
            && (starts_with_start_code(&frame[16..]) || is_jpeg(&frame[16..]))
        {
            (&frame[16..], frame[2] == 1)
        } else {
            (&frame[..], false)
        };
        if !key {
            key = is_jpeg(payload)
                || (starts_with_start_code(payload) && h264_is_keyframe(payload));
        }
        self.frames_delivered += 1;
        self.pending_frames.push_back(TutkFrame {
            data: payload.to_vec(),
            pts_us: self.started.elapsed().as_micros() as i64,
            keyframe: key,
        });
    }
}

impl Drop for TutkSession {
    fn drop(&mut self) {
        self.send_stop();
        self.conn.close();
    }
}

/// Stateful video decoder for TUTK frames (handles both H.264 Annex-B via
/// `openh264` and MJPEG via `jpeg_to_frame`).
pub struct TutkVideoDecoder {
    h264: openh264::decoder::Decoder,
}

impl TutkVideoDecoder {
    pub fn new() -> Result<Self, CameraError> {
        let h264 = new_h264_decoder()?;
        Ok(Self { h264 })
    }

    /// Decode one reassembled TUTK video frame into an RGBA `Frame`.
    /// Returns `Ok(None)` when an H.264 packet (e.g. standalone SPS/PPS) produces
    /// no picture yet.
    pub fn decode(&mut self, payload: &[u8]) -> Result<Option<Frame>, CameraError> {
        if is_jpeg(payload) {
            return jpeg_to_frame(payload).map(Some);
        }
        match self.h264.decode(payload) {
            Ok(Some(yuv)) => {
                let (w, h) = yuv.dimensions();
                let mut rgba = vec![0u8; yuv.rgba8_len()];
                yuv.write_rgba8(&mut rgba);
                Ok(Some(Frame {
                    width: w as u32,
                    height: h as u32,
                    rgba,
                }))
            }
            Ok(None) => Ok(None),
            Err(_) => {
                // Retry NAL-by-NAL in case the access unit contained trailing/auxiliary NALUs.
                let mut last_frame = None;
                for nal in split_annexb_nals(payload) {
                    if let Ok(Some(yuv)) = self.h264.decode(nal) {
                        let (w, h) = yuv.dimensions();
                        let mut rgba = vec![0u8; yuv.rgba8_len()];
                        yuv.write_rgba8(&mut rgba);
                        last_frame = Some(Frame {
                            width: w as u32,
                            height: h as u32,
                            rgba,
                        });
                    }
                }
                // If an IDR keyframe still errored (e.g. decoder wedged after severe loss or
                // resolution switch), reinitialize OpenH264 cleanly and retry once.
                if last_frame.is_none() && h264_is_keyframe(payload) {
                    if let Ok(mut fresh) = new_h264_decoder() {
                        if let Ok(Some(yuv)) = fresh.decode(payload) {
                            let (w, h) = yuv.dimensions();
                            let mut rgba = vec![0u8; yuv.rgba8_len()];
                            yuv.write_rgba8(&mut rgba);
                            last_frame = Some(Frame {
                                width: w as u32,
                                height: h as u32,
                                rgba,
                            });
                        }
                        self.h264 = fresh;
                    }
                }
                Ok(last_frame)
            }
        }
    }
}

/// Split an Annex-B byte stream into individual start-code-prefixed NALUs.
pub(crate) fn split_annexb_nals(data: &[u8]) -> Vec<&[u8]> {
    let mut starts = Vec::new();
    let mut i = 0usize;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 {
            if i + 4 <= data.len() && data[i + 2] == 0 && data[i + 3] == 1 {
                starts.push(i);
                i += 4;
                continue;
            } else if data[i + 2] == 1 {
                starts.push(i);
                i += 3;
                continue;
            }
        }
        i += 1;
    }
    if starts.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(starts.len());
    for idx in 0..starts.len() {
        let start = starts[idx];
        let end = starts.get(idx + 1).copied().unwrap_or(data.len());
        if end > start {
            out.push(&data[start..end]);
        }
    }
    out
}

/// Stream decoded RGBA frames from a minted TUTK `CameraCreds` over our native
/// clean-room TUTK client.
#[allow(dead_code)]
pub fn stream_tutk_frames(
    creds: &CameraCreds,
    lan_hint: Option<Ipv4Addr>,
    mut on_frame: impl FnMut(Frame) -> bool,
) -> Result<(), CameraError> {
    let cancelled = Arc::new(AtomicBool::new(false));
    stream_tutk_frames_with_opts(
        creds,
        lan_hint,
        TutkPathMode::Auto,
        &cancelled,
        |frame, _stats| on_frame(frame),
    )
}

/// Stream decoded RGBA frames + live transport/FEC stats from a minted TUTK `CameraCreds`,
/// honoring `path_mode` (`Auto` / `CloudOnly` / `RelayOnly`) and cooperative `cancelled`.
///
/// Decouples UDP/DTLS/FEC packet reception and transport ACKs onto a dedicated `tutk-rx`
/// thread so H.264 decoding, YUV→RGBA conversion, and UI delivery never stall the socket
/// or overflow the kernel UDP receive buffer.
pub fn stream_tutk_frames_with_opts(
    creds: &CameraCreds,
    lan_hint: Option<Ipv4Addr>,
    path_mode: TutkPathMode,
    cancelled: &Arc<AtomicBool>,
    mut on_frame: impl FnMut(Frame, CameraFrameStats) -> bool,
) -> Result<(), CameraError> {
    let params = TutkSessionParams::from_creds(creds, lan_hint)?.with_path_mode(path_mode);
    let mut session = TutkSession::connect(params, TutkMode::Video, cancelled)?;
    let mut decoder = TutkVideoDecoder::new()?;

    let rx_stop = Arc::new(AtomicBool::new(false));
    let rx_stop_thread = Arc::clone(&rx_stop);
    let rx_cancelled = Arc::clone(cancelled);
    let (tx, rx) = std::sync::mpsc::sync_channel::<(TutkFrame, CameraFrameStats)>(120);

    let rx_handle = std::thread::Builder::new()
        .name("tutk-rx".into())
        .spawn(move || -> Result<(), CameraError> {
            let mut consecutive_timeouts = 0usize;
            while !rx_stop_thread.load(Ordering::Relaxed)
                && !rx_cancelled.load(Ordering::Relaxed)
            {
                match session.next_frame(Duration::from_millis(500), &rx_stop_thread)? {
                    Some(raw) => {
                        consecutive_timeouts = 0;
                        let stats = session.stats();
                        match tx.try_send((raw, stats)) {
                            Ok(()) => {}
                            Err(std::sync::mpsc::TrySendError::Full(_)) => {
                                // Consumer is saturated; keep draining the UDP socket and sending
                                // ACKs so the kernel receive buffer does not drop FEC slices.
                            }
                            Err(std::sync::mpsc::TrySendError::Disconnected(_)) => {
                                return Ok(());
                            }
                        }
                    }
                    None => {
                        if rx_stop_thread.load(Ordering::Relaxed)
                            || rx_cancelled.load(Ordering::Relaxed)
                        {
                            return Ok(());
                        }
                        consecutive_timeouts += 1;
                        if consecutive_timeouts >= 30 {
                            return Err(CameraError::Message(
                                "TUTK video stream stalled (no frames for 15 s)".into(),
                            ));
                        }
                    }
                }
            }
            Ok(())
        })
        .map_err(|err| CameraError::Message(format!("spawn tutk-rx thread: {err}")))?;

    let mut decode_err: Option<CameraError> = None;
    loop {
        if cancelled.load(Ordering::Relaxed) {
            break;
        }
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok((raw, stats)) => match decoder.decode(&raw.data) {
                Ok(Some(frame)) => {
                    if !on_frame(frame, stats) {
                        break;
                    }
                }
                Ok(None) => {}
                Err(err) => {
                    decode_err = Some(err);
                    break;
                }
            },
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }

    // Signal clean teardown and join so `TutkSession::drop` sends STOP + IOTC goodbye
    // before we return to the caller.
    rx_stop.store(true, Ordering::Release);
    drop(rx);
    let rx_res = rx_handle
        .join()
        .unwrap_or_else(|_| Err(CameraError::Message("tutk-rx thread panicked".into())));

    if let Some(err) = decode_err {
        return Err(err);
    }
    if cancelled.load(Ordering::Relaxed) {
        return Ok(());
    }
    rx_res
}

/// Stream raw JPEG payloads over a native TUTK session (for MJPEG TUTK printers).
pub fn stream_tutk_jpegs(
    creds: &CameraCreds,
    lan_hint: Option<Ipv4Addr>,
    on_jpeg: &mut dyn FnMut(&[u8]) -> bool,
) -> Result<(), CameraError> {
    let params = TutkSessionParams::from_creds(creds, lan_hint)?;
    let cancelled = Arc::new(AtomicBool::new(false));
    let mut session = TutkSession::connect(params, TutkMode::Video, &cancelled)?;

    let mut seen_h264 = false;
    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline {
        let remain = deadline.saturating_duration_since(Instant::now());
        if let Some(raw) = session.next_frame(remain.min(Duration::from_secs(5)), &cancelled)? {
            if is_jpeg(&raw.data) {
                if !on_jpeg(&raw.data) {
                    return Ok(());
                }
            } else if starts_with_start_code(&raw.data) {
                seen_h264 = true;
                break;
            }
        }
    }
    if seen_h264 {
        Err(CameraError::Message(
            "TUTK stream is H.264 Annex-B (use stream_ttcode_frames for RGBA decoding)".into(),
        ))
    } else {
        Err(CameraError::Message(
            "TUTK stream produced no JPEG frames".into(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn av_login_framed_and_legacy_layouts() {
        let framed = build_av_login(0x00, 0x1122_3344, true, "my_pass", "01234567890ABCDEF012");
        assert_eq!(framed.len(), 570);
        assert_eq!(framed[0], 0x00);
        assert_eq!(framed[1], 0x00);
        assert_eq!(get_le16(&framed[2..4]), AV_VERSION);
        assert_eq!(get_le16(&framed[16..18]), 546);
        assert_eq!(framed[18], 1);
        assert_eq!(get_le32(&framed[20..24]), 0x1122_3344);
        assert_eq!(&framed[24..29], b"admin");
        assert_eq!(&framed[24 + 257..24 + 257 + 7], b"my_pass");
        assert_eq!(get_le32(&framed[24 + 514..24 + 518]), 1);
        assert_eq!(get_le32(&framed[24 + 518..24 + 522]), 4);
        assert_eq!(get_le32(&framed[24 + 522..24 + 526]), 0x001f_07fb);
        assert_eq!(get_le32(&framed[24 + 536..24 + 540]), 3);
        assert_eq!(get_le32(&framed[24 + 542..24 + 546]), 1);

        let legacy = build_av_login(0x20, 99, false, "pw", "01234567890ABCDEF012");
        assert_eq!(legacy[0], 0x20);
        assert_eq!(&legacy[24 + 518..24 + 538], b"01234567890ABCDEF012");
        assert_eq!(get_le32(&legacy[24 + 542..24 + 546]), 2);
    }

    #[test]
    fn ioctrl_0x3001_single_and_multi_slice_framing() {
        let json = br#"{"cmdtype":1,"sequence":1,"req":{"storage":"sdcard"}}"#;
        let mut out_seq = 10u16;
        let mut slice_seq = 0u16;
        let pkts = build_ioctrl_packets(true, IO_TYPE_CTRL, json, &mut out_seq, &mut slice_seq, 7);
        assert_eq!(pkts.len(), 1);
        let p = &pkts[0];
        assert_eq!(p.len(), 16 + 24 + json.len());
        assert_eq!(p[0], TYPE_FRAMED);
        assert_eq!(get_le16(&p[2..4]), AV_VERSION);
        assert_eq!(get_le16(&p[4..6]), 10);
        assert_eq!(&p[8..16], &[0u8; 8]); // k=0 control group
        assert_eq!(p[16 + 1], 0x70);
        assert_eq!(get_le16(&p[16 + 2..16 + 4]), 0); // ctrl_slice_seq
        assert_eq!(get_le16(&p[16 + 4..16 + 6]), 1); // slice_count
        assert_eq!(get_le16(&p[16 + 6..16 + 8]), 0); // slice_idx
        assert_eq!(get_le32(&p[16 + 8..16 + 12]), (4 + json.len()) as u32);
        assert_eq!(get_le32(&p[16 + 12..16 + 16]), 7); // req_index
        assert_eq!(get_le32(&p[16 + 20..16 + 24]), IO_TYPE_CTRL);
        assert_eq!(&p[16 + 24..], json);
        assert_eq!(out_seq, 11);
        assert_eq!(slice_seq, 1);

        // Multi-slice payload (2500 bytes -> 3 slices: 1024 + 1024 + 456 including 4B io_type)
        let big = vec![0x5a; 2500];
        let pkts2 =
            build_ioctrl_packets(true, IO_TYPE_CTRL, &big, &mut out_seq, &mut slice_seq, 8);
        assert_eq!(pkts2.len(), 3);
        assert_eq!(get_le16(&pkts2[0][16 + 4..16 + 6]), 3);
        assert_eq!(get_le16(&pkts2[0][16 + 6..16 + 8]), 0);
        assert_eq!(get_le32(&pkts2[0][16 + 8..16 + 12]), 1024);
        assert_eq!(get_le32(&pkts2[0][16 + 20..16 + 24]), IO_TYPE_CTRL);
        assert_eq!(get_le16(&pkts2[2][16 + 6..16 + 8]), 2);
        assert_eq!(get_le32(&pkts2[2][16 + 8..16 + 12]), 456);
    }

    #[test]
    fn ctrl_reply_splits_json_and_binary() {
        let raw = b"{\"mtype\":12289,\"result\":0}\n\n\xff\xd8\xff\xd9";
        let reply = TutkCtrlReply::parse(raw).unwrap();
        assert_eq!(reply.json, "{\"mtype\":12289,\"result\":0}");
        assert_eq!(reply.binary, vec![0xff, 0xd8, 0xff, 0xd9]);

        let text_only = TutkCtrlReply::parse(b"{\"result\":0}\0").unwrap();
        assert_eq!(text_only.json, "{\"result\":0}");
        assert!(text_only.binary.is_empty());
    }

    #[test]
    fn fec_receiver_and_frame_queue_recover_dropped_slice() {
        // Build a 4-slice keyframe carrying Annex-B IDR + 16-byte trailer, encode 1 parity
        // packet over k=4, drop slice #1, and verify FrameQueue emits the exact frame!
        let mut full_frame = vec![0x00, 0x00, 0x00, 0x01, 0x65];
        full_frame.extend((0..120).map(|i| (i * 7 + 3) as u8));
        let mut trailer = [0u8; 16];
        trailer[0] = 0x4e; // H264
        trailer[2] = 1; // keyframe
        let mut wire_frame = full_frame.clone();
        wire_frame.extend_from_slice(&trailer);

        let chunk_sz = wire_frame.len().div_ceil(4);
        let mut data_packets: Vec<Vec<u8>> = Vec::new();
        for i in 0..4usize {
            let start = i * chunk_sz;
            let end = (start + chunk_sz).min(wire_frame.len());
            let slice_payload = &wire_frame[start..end];
            let mut pkt = vec![0u8; SLICE_HEADER_LEN + slice_payload.len()];
            pkt[0] = 5; // keyframe
            pkt[1] = u8::from(i == 3);
            put_le16(&mut pkt[4..6], 4); // count
            put_le16(&mut pkt[6..8], if i == 3 { 16 } else { i as u16 });
            put_le16(&mut pkt[8..10], slice_payload.len() as u16);
            put_le32(&mut pkt[12..16], 100); // frame_no
            pkt[SLICE_HEADER_LEN..].copy_from_slice(slice_payload);
            data_packets.push(pkt);
        }

        let coded_len = data_packets.iter().map(Vec::len).max().unwrap();
        let padded: Vec<Vec<u8>> = data_packets
            .iter()
            .map(|p| {
                let mut v = p.clone();
                v.resize(coded_len, 0);
                v
            })
            .collect();
        let parity_bytes = fec::encode(&padded, 4);
        let mut parity_pkt = vec![0u8; SLICE_HEADER_LEN + coded_len];
        put_le16(&mut parity_pkt[8..10], coded_len as u16);
        parity_pkt[SLICE_HEADER_LEN..].copy_from_slice(&parity_bytes);

        let mut fecs = FecReceiver::default();
        let mut fq = FrameQueue::default();

        // Deliver slices 0, 2, 3 (drop slice 1!), then parity packet 4
        for idx in [0usize, 2, 3] {
            fecs.add(1, idx as u8, 4, 1, &data_packets[idx], |s| {
                let h = parse_slice_header(s).unwrap();
                fq.add(h, &s[SLICE_HEADER_LEN..]);
            });
        }
        assert!(fecs.has_holes());
        let mut emitted = Vec::new();
        fq.flush(fecs.has_holes(), |d, k| emitted.push((d.to_vec(), k)));
        assert!(emitted.is_empty());

        // Now deliver parity packet -> recovers slice 1!
        fecs.add(1, 4, 4, 1, &parity_pkt, |s| {
            let h = parse_slice_header(s).unwrap();
            fq.add(h, &s[SLICE_HEADER_LEN..]);
        });
        assert_eq!(fecs.recovered, 1);
        assert_eq!(fecs.lost, 0);
        fq.flush(fecs.has_holes(), |d, k| emitted.push((d.to_vec(), k)));
        assert_eq!(emitted.len(), 1);
        assert!(emitted[0].1);
        assert_eq!(emitted[0].0, full_frame);
    }

    #[test]
    fn parse_tutk_readiness_handles_prepare_and_ipcam_flag() {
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
        assert_eq!(
            parse_tutk_server_ready(r#"{"print":{"gcode_state":"IDLE"}}"#),
            TutkReadiness::Unknown
        );

        let mut polls = 0;
        let ready = wait_for_tutk_ready(
            Duration::from_millis(200),
            Duration::from_millis(5),
            || {
                polls += 1;
                if polls >= 2 {
                    TutkReadiness::Ready
                } else {
                    TutkReadiness::Pending
                }
            },
        );
        assert_eq!(ready, TutkReadiness::Ready);
        assert_eq!(polls, 2);
    }

    #[test]
    fn split_annexb_nals_handles_3_and_4_byte_start_codes() {
        let au = [
            0, 0, 0, 1, 0x67, 0x42, 0, 0, 1, 0x68, 0xce, 0, 0, 0, 1, 0x65, 0x88,
        ];
        let nals = split_annexb_nals(&au);
        assert_eq!(nals.len(), 3);
        assert_eq!(nals[0], &[0, 0, 0, 1, 0x67, 0x42]);
        assert_eq!(nals[1], &[0, 0, 1, 0x68, 0xce]);
        assert_eq!(nals[2], &[0, 0, 0, 1, 0x65, 0x88]);
    }
}
