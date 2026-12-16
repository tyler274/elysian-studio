//! X1/H2 LAN live view: RTSPS `:322` interleaved RTP H.264 → RGBA.
//!
//! Cloud Agora stays in `tutk` / `cloud_api`: this tree does not dlopen
//! `libbambu_networking` or `agora_rtc_sdk`.

use std::io::{Read, Write};
use std::time::{Duration, Instant};

use base64::Engine;
use elysian_device::Frame;
use openh264::formats::YUVSource;
use rand::RngCore;
use rustls::{ClientConnection, StreamOwned};

use crate::camera::{tls_connect, CameraError, RtspsSession, LAN_RTSPS_PORT};
use crate::cloud_api::md5_hex;
use crate::mqtt::LAN_MQTT_USER;

const STREAM_PATH: &str = "/streaming/live/1";
const MAX_BUF: usize = 2 * 1024 * 1024;
const DEFAULT_SESSION_TIMEOUT_SECS: u64 = 60;
const MIN_KEEPALIVE_SECS: u64 = 5;
const MAX_KEEPALIVE_SECS: u64 = 25;
const RTCP_RR_INTERVAL: Duration = Duration::from_secs(5);
const READ_POLL_TIMEOUT: Duration = Duration::from_secs(2);
const STREAM_STALL_TIMEOUT: Duration = Duration::from_secs(20);
const TEARDOWN_WRITE_TIMEOUT: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum VideoCodec {
    H264,
    Hevc,
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SdpVideo {
    pub codec: VideoCodec,
    pub payload: u8,
    pub control: String,
    /// Raw H.264 NALUs (without Annex-B start codes) from `sprop-parameter-sets`.
    pub sprop_nals: Vec<Vec<u8>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RtspSessionInfo {
    pub id: String,
    pub timeout_secs: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum KeepaliveMethod {
    GetParameter,
    Options,
}

/// Periodic RTSP keepalive (`GET_PARAMETER` with `OPTIONS` fallback) and
/// idempotent `TEARDOWN` state machine.
#[derive(Debug, Clone)]
pub(crate) struct RtspKeepalive {
    base_url: String,
    session_id: String,
    #[allow(dead_code)]
    timeout_secs: u64,
    interval: Duration,
    last_sent: Instant,
    method: KeepaliveMethod,
    pending_cseq: Option<u32>,
    pings_sent: u64,
    teardown_sent: bool,
}

impl RtspKeepalive {
    pub(crate) fn new(base_url: String, session: &RtspSessionInfo, now: Instant) -> Self {
        let half = (session.timeout_secs / 2).clamp(MIN_KEEPALIVE_SECS, MAX_KEEPALIVE_SECS);
        Self {
            base_url,
            session_id: session.id.clone(),
            timeout_secs: session.timeout_secs,
            interval: Duration::from_secs(half),
            last_sent: now,
            method: KeepaliveMethod::GetParameter,
            pending_cseq: None,
            pings_sent: 0,
            teardown_sent: false,
        }
    }

    #[cfg(test)]
    pub(crate) fn interval(&self) -> Duration {
        self.interval
    }

    #[cfg(test)]
    pub(crate) fn timeout_secs(&self) -> u64 {
        self.timeout_secs
    }

    #[cfg(test)]
    pub(crate) fn method(&self) -> KeepaliveMethod {
        self.method
    }

    pub(crate) fn method_name(&self) -> &'static str {
        match self.method {
            KeepaliveMethod::GetParameter => "GET_PARAMETER",
            KeepaliveMethod::Options => "OPTIONS",
        }
    }

    pub(crate) fn is_due(&self, now: Instant) -> bool {
        !self.teardown_sent && now.saturating_duration_since(self.last_sent) >= self.interval
    }

    pub(crate) fn build_keepalive(&mut self, cseq: u32, auth: &str, now: Instant) -> String {
        self.last_sent = now;
        self.pending_cseq = Some(cseq);
        self.pings_sent += 1;
        build_request(
            self.method_name(),
            &self.base_url,
            cseq,
            auth,
            &[
                ("Session", self.session_id.as_str()),
                ("User-Agent", "elysian-studio"),
            ],
        )
    }

    /// Handle an asynchronous RTSP response received while streaming.
    /// If the server rejects `GET_PARAMETER` (405/501), fall back to `OPTIONS`.
    pub(crate) fn on_response(&mut self, status: u16, cseq: Option<u32>) {
        let matches_pending = match (self.pending_cseq, cseq) {
            (Some(p), Some(r)) => p == r,
            (Some(_), None) => true,
            (None, _) => false,
        };
        if matches_pending {
            self.pending_cseq = None;
            if matches!(status, 405 | 501) && self.method == KeepaliveMethod::GetParameter {
                self.method = KeepaliveMethod::Options;
            }
        }
    }

    /// Build a `TEARDOWN` request at most once for this session.
    pub(crate) fn build_teardown(&mut self, cseq: u32, auth: &str) -> Option<String> {
        if self.teardown_sent || self.session_id.is_empty() {
            return None;
        }
        self.teardown_sent = true;
        Some(build_request(
            "TEARDOWN",
            &self.base_url,
            cseq,
            auth,
            &[
                ("Session", self.session_id.as_str()),
                ("User-Agent", "elysian-studio"),
            ],
        ))
    }

    #[cfg(test)]
    pub(crate) fn teardown_sent(&self) -> bool {
        self.teardown_sent
    }

    #[cfg(test)]
    pub(crate) fn pings_sent(&self) -> u64 {
        self.pings_sent
    }
}

/// Minimal RFC 3550 RTCP Receiver Report tracker so live555 RTP sinks stay alive.
struct RtcpTracker {
    our_ssrc: u32,
    peer_ssrc: Option<u32>,
    base_seq: u16,
    max_seq: u16,
    seq_cycles: u32,
    seq_init: bool,
    packets_received: u32,
    expected_prior: u32,
    received_prior: u32,
    last_rr: Instant,
}

impl RtcpTracker {
    fn new(now: Instant) -> Self {
        Self {
            our_ssrc: rand::rngs::OsRng.next_u32(),
            peer_ssrc: None,
            base_seq: 0,
            max_seq: 0,
            seq_cycles: 0,
            seq_init: false,
            packets_received: 0,
            expected_prior: 0,
            received_prior: 0,
            last_rr: now,
        }
    }

    fn note_rtp(&mut self, packet: &[u8]) {
        if packet.len() < 12 {
            return;
        }
        let seq = u16::from_be_bytes([packet[2], packet[3]]);
        let ssrc = u32::from_be_bytes([packet[8], packet[9], packet[10], packet[11]]);
        self.peer_ssrc = Some(ssrc);
        if !self.seq_init {
            self.seq_init = true;
            self.base_seq = seq;
            self.max_seq = seq;
        } else {
            let delta = seq.wrapping_sub(self.max_seq);
            if delta < 30_000 {
                if seq < self.max_seq {
                    self.seq_cycles = self.seq_cycles.wrapping_add(1 << 16);
                }
                self.max_seq = seq;
            }
        }
        self.packets_received = self.packets_received.wrapping_add(1);
    }

    fn maybe_build_interleaved_rr(&mut self, now: Instant) -> Option<Vec<u8>> {
        let peer_ssrc = self.peer_ssrc?;
        if !self.seq_init || now.saturating_duration_since(self.last_rr) < RTCP_RR_INTERVAL {
            return None;
        }
        self.last_rr = now;
        let ext_max = self.seq_cycles.wrapping_add(self.max_seq as u32);
        let expected = ext_max.wrapping_sub(self.base_seq as u32).wrapping_add(1);
        let lost = expected
            .saturating_sub(self.packets_received)
            .min(0x7f_ffff);
        let exp_interval = expected.saturating_sub(self.expected_prior);
        let rcv_interval = self.packets_received.saturating_sub(self.received_prior);
        self.expected_prior = expected;
        self.received_prior = self.packets_received;
        let lost_interval = exp_interval.saturating_sub(rcv_interval);
        let fraction = if exp_interval > 0 && lost_interval > 0 {
            ((lost_interval << 8) / exp_interval).min(255) as u8
        } else {
            0
        };

        let mut rtcp = Vec::with_capacity(48);
        // RR (PT=201), V=2, RC=1, length=7 words (32 bytes)
        rtcp.extend_from_slice(&[0x81, 201, 0x00, 0x07]);
        rtcp.extend_from_slice(&self.our_ssrc.to_be_bytes());
        rtcp.extend_from_slice(&peer_ssrc.to_be_bytes());
        rtcp.push(fraction);
        rtcp.push(((lost >> 16) & 0xff) as u8);
        rtcp.push(((lost >> 8) & 0xff) as u8);
        rtcp.push((lost & 0xff) as u8);
        rtcp.extend_from_slice(&ext_max.to_be_bytes());
        rtcp.extend_from_slice(&0u32.to_be_bytes()); // jitter
        rtcp.extend_from_slice(&0u32.to_be_bytes()); // LSR
        rtcp.extend_from_slice(&0u32.to_be_bytes()); // DLSR

        // SDES (PT=202), V=2, SC=1, CNAME="elysian"
        let cname = b"elysian";
        let mut sdes = Vec::with_capacity(16);
        sdes.extend_from_slice(&[0x81, 202, 0x00, 0x00]);
        sdes.extend_from_slice(&self.our_ssrc.to_be_bytes());
        sdes.push(1); // CNAME
        sdes.push(cname.len() as u8);
        sdes.extend_from_slice(cname);
        sdes.push(0); // END
        while sdes.len() % 4 != 0 {
            sdes.push(0);
        }
        let sdes_words = (sdes.len() / 4 - 1) as u16;
        sdes[2..4].copy_from_slice(&sdes_words.to_be_bytes());
        rtcp.extend_from_slice(&sdes);

        let mut frame = Vec::with_capacity(4 + rtcp.len());
        frame.push(b'$');
        frame.push(1);
        frame.extend_from_slice(&(rtcp.len() as u16).to_be_bytes());
        frame.extend_from_slice(&rtcp);
        Some(frame)
    }
}

/// Ensures `TEARDOWN` is sent on stream exit, error, or panic so we never leak
/// one of the printer's two RTSP session slots.
struct ActiveSessionGuard<'a> {
    conn: &'a mut RtspConn,
    keepalive: &'a mut RtspKeepalive,
}

impl ActiveSessionGuard<'_> {
    fn teardown_now(&mut self) {
        self.conn.teardown_best_effort(self.keepalive);
    }
}

impl Drop for ActiveSessionGuard<'_> {
    fn drop(&mut self) {
        self.conn.teardown_best_effort(self.keepalive);
    }
}

struct DigestChallenge {
    realm: String,
    nonce: String,
}

enum Auth {
    Basic,
    Digest(DigestChallenge),
}

struct RtspConn {
    tls: StreamOwned<ClientConnection, std::net::TcpStream>,
    buf: Vec<u8>,
    cseq: u32,
    auth: Auth,
    user: String,
    password: String,
}

pub(crate) fn describe(host: &str, access_code: &str) -> Result<RtspsSession, CameraError> {
    let mut conn = RtspConn::connect(host, access_code)?;
    let base = rtsp_base(host);
    let (sdp, _) = conn.describe(&base)?;
    Ok(RtspsSession {
        url: format!("RTSPS :{LAN_RTSPS_PORT} on {host}"),
        sdp,
    })
}

pub(crate) fn stream_frames(
    host: &str,
    access_code: &str,
    mut on_frame: impl FnMut(Frame) -> bool,
) -> Result<(), CameraError> {
    let mut conn = RtspConn::connect(host, access_code)?;
    let base = rtsp_base(host);
    let (sdp, content_base) = conn.describe(&base)?;
    let video = parse_sdp_video(&sdp, &content_base)
        .ok_or_else(|| CameraError::Message("RTSPS DESCRIBE has no video track".into()))?;
    if video.codec == VideoCodec::Hevc {
        return Err(CameraError::Message(
            "RTSPS :322 is HEVC; this client decodes H.264 only".into(),
        ));
    }
    if video.codec != VideoCodec::H264 {
        return Err(CameraError::Message("RTSPS :322 video is not H.264".into()));
    }
    let session = match conn.setup(&video.control) {
        Ok(session) => session,
        Err(err) => {
            let alt = format!("{}/trackID=1", content_base.trim_end_matches('/'));
            conn.setup(&alt).map_err(|_| err)?
        }
    };
    let mut keepalive = RtspKeepalive::new(base.clone(), &session, Instant::now());
    let mut guard = ActiveSessionGuard {
        conn: &mut conn,
        keepalive: &mut keepalive,
    };

    guard.conn.play(&base, &session.id)?;
    guard
        .conn
        .tls
        .get_ref()
        .set_read_timeout(Some(READ_POLL_TIMEOUT))?;

    let mut decoder = crate::camera::new_h264_decoder()?;

    // Inject SDP sprop-parameter-sets (SPS/PPS) with Annex-B start codes before
    // the first IDR frame so openh264 decodes reliably on frame 1.
    let mut sprop_annexb = Vec::new();
    for raw_nal in &video.sprop_nals {
        let prefixed = annexb(raw_nal);
        sprop_annexb.extend_from_slice(&prefixed);
        let _ = decoder.decode(&prefixed);
    }

    let mut depay = H264Depay::default();
    let mut rtcp = RtcpTracker::new(Instant::now());
    let mut last_packet_at = Instant::now();
    let mut seen_inband_sps = false;
    let mut decoded_any = false;

    loop {
        let now = Instant::now();
        if guard.keepalive.is_due(now) {
            guard.conn.send_keepalive(guard.keepalive, now)?;
        }
        if let Some(rr) = rtcp.maybe_build_interleaved_rr(now) {
            let _ = guard.conn.tls.write_all(&rr);
            let _ = guard.conn.tls.flush();
        }

        let Some((channel, packet)) = guard.conn.read_interleaved_step(guard.keepalive)? else {
            if Instant::now().saturating_duration_since(last_packet_at) >= STREAM_STALL_TIMEOUT {
                return Err(CameraError::Message(
                    "RTSPS stream timed out waiting for RTP data".into(),
                ));
            }
            continue;
        };
        last_packet_at = Instant::now();
        if channel != 0 {
            continue;
        }
        if packet.len() < 2 || (packet[1] & 0x7f) != video.payload {
            continue;
        }
        rtcp.note_rtp(&packet);
        let Some(payload) = rtp_payload(&packet) else {
            continue;
        };
        for nal in depay.push(payload) {
            let nal_type = nal.get(4).map(|b| b & 0x1f).unwrap_or(0);
            if nal_type == 7 {
                seen_inband_sps = true;
            }
            // If an IDR arrives before any in-band SPS and we haven't decoded a
            // frame yet, feed cached SDP sprop SPS/PPS immediately ahead of it.
            let decoded =
                if nal_type == 5 && !seen_inband_sps && !decoded_any && !sprop_annexb.is_empty() {
                    let mut au = Vec::with_capacity(sprop_annexb.len() + nal.len());
                    au.extend_from_slice(&sprop_annexb);
                    au.extend_from_slice(&nal);
                    decoder.decode(&au)
                } else {
                    decoder.decode(&nal)
                };
            match decoded {
                Ok(Some(yuv)) => {
                    decoded_any = true;
                    let (width, height) = yuv.dimensions();
                    let mut rgba = vec![0u8; yuv.rgba8_len()];
                    yuv.write_rgba8(&mut rgba);
                    let frame = Frame {
                        width: width as u32,
                        height: height as u32,
                        rgba,
                    };
                    if !on_frame(frame) {
                        guard.teardown_now();
                        return Ok(());
                    }
                }
                Ok(None) => {}
                Err(_) => {}
            }
        }
    }
}

fn rtsp_base(host: &str) -> String {
    format!("rtsp://{host}:{LAN_RTSPS_PORT}{STREAM_PATH}")
}

impl RtspConn {
    fn connect(host: &str, access_code: &str) -> Result<Self, CameraError> {
        if access_code.is_empty() {
            return Err(CameraError::Message("LAN access code is empty".into()));
        }
        let tls = tls_connect(host, LAN_RTSPS_PORT)?;
        Ok(Self {
            tls,
            buf: Vec::new(),
            cseq: 1,
            auth: Auth::Basic,
            user: LAN_MQTT_USER.to_string(),
            password: access_code.to_string(),
        })
    }

    fn authorization(&self, method: &str, uri: &str) -> String {
        match &self.auth {
            Auth::Basic => basic_auth(&self.user, &self.password),
            Auth::Digest(challenge) => {
                digest_auth(&self.user, &self.password, challenge, method, uri)
            }
        }
    }

    fn describe(&mut self, base: &str) -> Result<(String, String), CameraError> {
        let _ = self.roundtrip("OPTIONS", base, &[("User-Agent", "elysian-studio")])?;
        let (status, headers, body) = self.roundtrip(
            "DESCRIBE",
            base,
            &[
                ("Accept", "application/sdp"),
                ("User-Agent", "elysian-studio"),
            ],
        )?;
        if status != 200 {
            return Err(CameraError::Message(format!(
                "RTSPS DESCRIBE HTTP {status}"
            )));
        }
        if body.trim().is_empty() {
            return Err(CameraError::Message("empty RTSPS DESCRIBE body".into()));
        }
        let content_base = headers
            .get("content-base")
            .map(|s| s.trim().trim_end_matches('/').to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| base.trim_end_matches('/').to_string());
        Ok((body, content_base))
    }

    fn setup(&mut self, control: &str) -> Result<RtspSessionInfo, CameraError> {
        let (status, headers, _) = self.roundtrip(
            "SETUP",
            control,
            &[
                ("Transport", "RTP/AVP/TCP;unicast;interleaved=0-1"),
                ("User-Agent", "elysian-studio"),
            ],
        )?;
        if status != 200 {
            return Err(CameraError::Message(format!("RTSPS SETUP HTTP {status}")));
        }
        parse_session_info(headers.get("session").map(String::as_str).unwrap_or(""))
            .ok_or_else(|| CameraError::Message("RTSPS SETUP missing Session".into()))
    }

    fn play(&mut self, base: &str, session: &str) -> Result<(), CameraError> {
        let (status, _, _) = self.roundtrip(
            "PLAY",
            base,
            &[
                ("Session", session),
                ("Range", "npt=0.000-"),
                ("User-Agent", "elysian-studio"),
            ],
        )?;
        if status != 200 {
            return Err(CameraError::Message(format!("RTSPS PLAY HTTP {status}")));
        }
        Ok(())
    }

    fn send_keepalive(
        &mut self,
        keepalive: &mut RtspKeepalive,
        now: Instant,
    ) -> Result<(), CameraError> {
        let method = keepalive.method_name();
        let auth = self.authorization(method, &keepalive.base_url);
        let cseq = self.cseq;
        self.cseq += 1;
        let req = keepalive.build_keepalive(cseq, &auth, now);
        self.tls.write_all(req.as_bytes())?;
        self.tls.flush()?;
        Ok(())
    }

    fn teardown_best_effort(&mut self, keepalive: &mut RtspKeepalive) {
        let auth = self.authorization("TEARDOWN", &keepalive.base_url);
        let cseq = self.cseq;
        let Some(req) = keepalive.build_teardown(cseq, &auth) else {
            return;
        };
        self.cseq += 1;
        let _ = self
            .tls
            .get_ref()
            .set_write_timeout(Some(TEARDOWN_WRITE_TIMEOUT));
        let _ = self.tls.write_all(req.as_bytes());
        let _ = self.tls.flush();
    }

    fn roundtrip(
        &mut self,
        method: &str,
        url: &str,
        extra: &[(&str, &str)],
    ) -> Result<(u16, std::collections::BTreeMap<String, String>, String), CameraError> {
        let mut last = self.send(method, url, extra)?;
        if last.0 == 401 {
            if let Some(challenge) =
                parse_digest_challenge(last.1.get("www-authenticate").unwrap_or(&String::new()))
            {
                self.auth = Auth::Digest(challenge);
                last = self.send(method, url, extra)?;
            }
        }
        Ok(last)
    }

    fn send(
        &mut self,
        method: &str,
        url: &str,
        extra: &[(&str, &str)],
    ) -> Result<(u16, std::collections::BTreeMap<String, String>, String), CameraError> {
        let auth = self.authorization(method, url);
        let req = build_request(method, url, self.cseq, &auth, extra);
        self.cseq += 1;
        self.tls.write_all(req.as_bytes())?;
        self.tls.flush()?;
        self.read_response()
    }

    fn fill(&mut self) -> Result<(), CameraError> {
        if self.buf.len() >= MAX_BUF {
            return Err(CameraError::Message("RTSPS buffer overflow".into()));
        }
        let mut tmp = [0u8; 4096];
        let n = self.tls.read(&mut tmp)?;
        if n == 0 {
            return Err(CameraError::Message("RTSPS connection closed".into()));
        }
        self.buf.extend_from_slice(&tmp[..n]);
        Ok(())
    }

    /// Like `fill()`, but returns `Ok(false)` on socket read timeout so callers
    /// can service keepalives/RTCP between reads.
    fn fill_timeout_ok(&mut self) -> Result<bool, CameraError> {
        if self.buf.len() >= MAX_BUF {
            return Err(CameraError::Message("RTSPS buffer overflow".into()));
        }
        let mut tmp = [0u8; 4096];
        match self.tls.read(&mut tmp) {
            Ok(0) => Err(CameraError::Message("RTSPS connection closed".into())),
            Ok(n) => {
                self.buf.extend_from_slice(&tmp[..n]);
                Ok(true)
            }
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                Ok(false)
            }
            Err(err) => Err(err.into()),
        }
    }

    fn read_response(
        &mut self,
    ) -> Result<(u16, std::collections::BTreeMap<String, String>, String), CameraError> {
        loop {
            if let Some(split) = find_headers_end(&self.buf) {
                let head = String::from_utf8_lossy(&self.buf[..split]).into_owned();
                let headers = parse_headers(&head);
                let status = rtsp_status(&head)?;
                let len = headers
                    .get("content-length")
                    .and_then(|v| v.parse::<usize>().ok())
                    .unwrap_or(0);
                while self.buf.len() < split + len {
                    self.fill()?;
                }
                let body = self.buf[split..split + len].to_vec();
                self.buf.drain(..split + len);
                return Ok((status, headers, String::from_utf8_lossy(&body).into_owned()));
            }
            self.fill()?;
        }
    }

    fn read_interleaved_step(
        &mut self,
        keepalive: &mut RtspKeepalive,
    ) -> Result<Option<(u8, Vec<u8>)>, CameraError> {
        loop {
            if self.buf.first() == Some(&b'$') {
                if self.buf.len() >= 4 {
                    let channel = self.buf[1];
                    let len = u16::from_be_bytes([self.buf[2], self.buf[3]]) as usize;
                    if self.buf.len() >= 4 + len {
                        let packet = self.buf[4..4 + len].to_vec();
                        self.buf.drain(..4 + len);
                        return Ok(Some((channel, packet)));
                    }
                }
            } else if let Some(split) = find_headers_end(&self.buf) {
                // Late RTSP response (keepalive reply / server status).
                let head = String::from_utf8_lossy(&self.buf[..split]).into_owned();
                let headers = parse_headers(&head);
                if let Ok(status) = rtsp_status(&head) {
                    let cseq = headers.get("cseq").and_then(|v| v.parse::<u32>().ok());
                    keepalive.on_response(status, cseq);
                }
                let len = headers
                    .get("content-length")
                    .and_then(|v| v.parse::<usize>().ok())
                    .unwrap_or(0);
                while self.buf.len() < split + len {
                    if !self.fill_timeout_ok()? {
                        return Ok(None);
                    }
                }
                self.buf.drain(..split + len);
                continue;
            } else if !self.buf.is_empty() && self.buf[0] != b'$' && self.buf[0] != b'R' {
                self.buf.remove(0);
                continue;
            }
            if !self.fill_timeout_ok()? {
                return Ok(None);
            }
        }
    }
}

fn build_request(
    method: &str,
    url: &str,
    cseq: u32,
    authorization: &str,
    extra: &[(&str, &str)],
) -> String {
    let mut req = format!("{method} {url} RTSP/1.0\r\nCSeq: {cseq}\r\n");
    if !authorization.is_empty() {
        req.push_str("Authorization: ");
        req.push_str(authorization);
        req.push_str("\r\n");
    }
    for (key, value) in extra {
        req.push_str(key);
        req.push_str(": ");
        req.push_str(value);
        req.push_str("\r\n");
    }
    req.push_str("\r\n");
    req
}

fn basic_auth(user: &str, password: &str) -> String {
    let raw = format!("{user}:{password}");
    format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode(raw.as_bytes())
    )
}

fn digest_auth(
    user: &str,
    password: &str,
    challenge: &DigestChallenge,
    method: &str,
    uri: &str,
) -> String {
    let ha1 = md5_hex(format!("{user}:{}:{password}", challenge.realm).as_bytes());
    let ha2 = md5_hex(format!("{method}:{uri}").as_bytes());
    let response = md5_hex(format!("{ha1}:{}:{ha2}", challenge.nonce).as_bytes());
    format!(
        "Digest username=\"{user}\", realm=\"{}\", nonce=\"{}\", uri=\"{uri}\", response=\"{response}\"",
        challenge.realm, challenge.nonce
    )
}

fn parse_digest_challenge(header: &str) -> Option<DigestChallenge> {
    let lower = header.to_ascii_lowercase();
    if !lower.contains("digest") {
        return None;
    }
    Some(DigestChallenge {
        realm: quoted_param(header, "realm")?,
        nonce: quoted_param(header, "nonce")?,
    })
}

fn quoted_param(header: &str, name: &str) -> Option<String> {
    let needle = format!("{name}=");
    let lower = header.to_ascii_lowercase();
    let start = lower.find(&needle)?;
    let rest = &header[start + needle.len()..];
    if let Some(stripped) = rest.strip_prefix('"') {
        let end = stripped.find('"')?;
        Some(stripped[..end].to_string())
    } else {
        let end = rest.find([',', ' ']).unwrap_or(rest.len());
        Some(rest[..end].trim().to_string())
    }
}

fn find_headers_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n").map(|i| i + 4)
}

fn rtsp_status(head: &str) -> Result<u16, CameraError> {
    let line = head.lines().next().unwrap_or("");
    let mut parts = line.split_whitespace();
    let _ = parts.next();
    parts
        .next()
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| CameraError::Message(format!("bad RTSP status: {line}")))
}

fn parse_headers(head: &str) -> std::collections::BTreeMap<String, String> {
    let mut out = std::collections::BTreeMap::new();
    for line in head.lines().skip(1) {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        out.insert(key.trim().to_ascii_lowercase(), value.trim().to_string());
    }
    out
}

fn parse_session_info(raw: &str) -> Option<RtspSessionInfo> {
    let mut parts = raw.split(';');
    let id = parts.next()?.trim();
    if id.is_empty() {
        return None;
    }
    let mut timeout_secs = DEFAULT_SESSION_TIMEOUT_SECS;
    for param in parts {
        if let Some((k, v)) = param.split_once('=') {
            if k.trim().eq_ignore_ascii_case("timeout") {
                if let Ok(secs) = v.trim().parse::<u64>() {
                    timeout_secs = secs.clamp(5, 3600);
                }
            }
        }
    }
    Some(RtspSessionInfo {
        id: id.to_string(),
        timeout_secs,
    })
}

#[cfg(test)]
fn parse_session(raw: &str) -> Option<String> {
    parse_session_info(raw).map(|s| s.id)
}

/// Decode a base64-encoded H.264 NALU, tolerating missing `=` padding.
fn decode_b64_nal(b64: &str) -> Option<Vec<u8>> {
    let trimmed = b64.trim();
    if trimmed.is_empty() {
        return None;
    }
    base64::engine::general_purpose::STANDARD
        .decode(trimmed)
        .or_else(|_| {
            base64::engine::general_purpose::STANDARD_NO_PAD.decode(trimmed.trim_end_matches('='))
        })
        .ok()
        .filter(|v| !v.is_empty())
}

/// Parse a comma-separated `sprop-parameter-sets` value into raw NALUs (no start codes).
pub(crate) fn parse_sprop_value(value: &str) -> Vec<Vec<u8>> {
    value.split(',').filter_map(decode_b64_nal).collect()
}

/// Parse SDP `sprop-parameter-sets` from a video `a=fmtp:` line and return
/// Annex-B prefixed NALUs (`00 00 00 01 <nal>`) ready for an H.264 decoder.
#[allow(dead_code)]
pub fn parse_sprop_parameter_sets(sdp: &str) -> Vec<Vec<u8>> {
    parse_sdp_video(sdp, "rtsp://localhost/streaming/live/1")
        .map(|v| v.sprop_nals.iter().map(|n| annexb(n)).collect())
        .unwrap_or_default()
}

pub(crate) fn parse_sdp_video(sdp: &str, base: &str) -> Option<SdpVideo> {
    let mut in_video = false;
    let mut payload = 96u8;
    let mut codec = VideoCodec::Other;
    let mut control = String::new();
    let mut content_base = base.to_string();
    let mut fmtp_entries: Vec<(u8, String)> = Vec::new();
    for line in sdp.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("Content-Base:") {
            content_base = rest.trim().trim_end_matches('/').to_string();
        }
        if line.starts_with("m=video") {
            in_video = true;
            if let Some(pt) = line.split_whitespace().nth(3) {
                payload = pt.parse().unwrap_or(96);
            }
            continue;
        }
        if line.starts_with("m=") {
            in_video = false;
            continue;
        }
        if !in_video {
            continue;
        }
        if let Some(rest) = line.strip_prefix("a=rtpmap:") {
            let mut parts = rest.split_whitespace();
            if let Some(pt) = parts.next().and_then(|s| s.parse().ok()) {
                payload = pt;
            }
            let name = parts.next().unwrap_or("").to_ascii_uppercase();
            codec = if name.starts_with("H264") {
                VideoCodec::H264
            } else if name.starts_with("H265") || name.starts_with("HEVC") {
                VideoCodec::Hevc
            } else {
                VideoCodec::Other
            };
        }
        if let Some(rest) = line.strip_prefix("a=fmtp:") {
            if let Some((pt_str, params)) = rest.split_once(char::is_whitespace) {
                if let Ok(pt) = pt_str.trim().parse::<u8>() {
                    fmtp_entries.push((pt, params.trim().to_string()));
                }
            }
        }
        if let Some(rest) = line.strip_prefix("a=control:") {
            control = rest.trim().to_string();
        }
    }
    if codec == VideoCodec::Other && sdp.to_ascii_uppercase().contains("H264") {
        codec = VideoCodec::H264;
    }
    if !sdp.contains("m=video") && codec == VideoCodec::Other {
        return None;
    }
    if control.is_empty() {
        control = format!("{content_base}/trackID=0");
    } else {
        control = join_control(&content_base, &control);
    }
    let mut sprop_nals = Vec::new();
    for (pt, params) in fmtp_entries {
        if pt != payload {
            continue;
        }
        for kv in params.split(';') {
            if let Some((k, v)) = kv.split_once('=') {
                if k.trim().eq_ignore_ascii_case("sprop-parameter-sets") {
                    sprop_nals.extend(parse_sprop_value(v));
                }
            }
        }
    }
    Some(SdpVideo {
        codec,
        payload,
        control,
        sprop_nals,
    })
}

fn join_control(base: &str, control: &str) -> String {
    if control.eq("*") {
        return base.to_string();
    }
    if control.starts_with("rtsp://") || control.starts_with("rtsps://") {
        return control.replacen("rtsps://", "rtsp://", 1);
    }
    if base.ends_with('/') {
        format!("{base}{control}")
    } else {
        format!("{base}/{control}")
    }
}

pub(crate) fn rtp_payload(packet: &[u8]) -> Option<&[u8]> {
    if packet.len() < 12 {
        return None;
    }
    if packet[0] >> 6 != 2 {
        return None;
    }
    let cc = (packet[0] & 0x0f) as usize;
    let extension = packet[0] & 0x10 != 0;
    let padding = packet[0] & 0x20 != 0;
    let mut offset = 12 + cc * 4;
    if packet.len() < offset {
        return None;
    }
    if extension {
        if packet.len() < offset + 4 {
            return None;
        }
        let ext_len = u16::from_be_bytes([packet[offset + 2], packet[offset + 3]]) as usize;
        offset += 4 + ext_len * 4;
    }
    if packet.len() < offset {
        return None;
    }
    let mut end = packet.len();
    if padding {
        let pad = packet[end - 1] as usize;
        end = end.saturating_sub(pad);
    }
    if offset >= end {
        None
    } else {
        Some(&packet[offset..end])
    }
}

#[derive(Default)]
pub(crate) struct H264Depay {
    fu: Vec<u8>,
}

impl H264Depay {
    pub(crate) fn push(&mut self, payload: &[u8]) -> Vec<Vec<u8>> {
        if payload.is_empty() {
            return Vec::new();
        }
        let nal_type = payload[0] & 0x1f;
        match nal_type {
            1..=23 => vec![annexb(payload)],
            24 => stap_a(payload),
            28 => self.fu_a(payload).into_iter().collect(),
            _ => Vec::new(),
        }
    }

    fn fu_a(&mut self, payload: &[u8]) -> Option<Vec<u8>> {
        if payload.len() < 3 {
            return None;
        }
        let fu_indicator = payload[0];
        let fu_header = payload[1];
        let start = fu_header & 0x80 != 0;
        let end = fu_header & 0x40 != 0;
        let nal_type = fu_header & 0x1f;
        let nal_header = (fu_indicator & 0xe0) | nal_type;
        if start {
            self.fu.clear();
            self.fu.push(nal_header);
        } else if self.fu.is_empty() {
            return None;
        }
        self.fu.extend_from_slice(&payload[2..]);
        if end {
            let nal = std::mem::take(&mut self.fu);
            Some(annexb(&nal))
        } else {
            None
        }
    }
}

fn stap_a(payload: &[u8]) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    let mut i = 1;
    while i + 2 <= payload.len() {
        let len = u16::from_be_bytes([payload[i], payload[i + 1]]) as usize;
        i += 2;
        if i + len > payload.len() {
            break;
        }
        out.push(annexb(&payload[i..i + len]));
        i += len;
    }
    out
}

fn annexb(nal: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + nal.len());
    out.extend_from_slice(&[0, 0, 0, 1]);
    out.extend_from_slice(nal);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sdp_h264_control_is_joined() {
        let sdp = "\
v=0\r\n\
m=video 0 RTP/AVP 96\r\n\
a=rtpmap:96 H264/90000\r\n\
a=control:trackID=0\r\n";
        let video = parse_sdp_video(sdp, "rtsp://192.168.1.9:322/streaming/live/1").unwrap();
        assert_eq!(video.codec, VideoCodec::H264);
        assert_eq!(video.payload, 96);
        assert_eq!(
            video.control,
            "rtsp://192.168.1.9:322/streaming/live/1/trackID=0"
        );
    }

    #[test]
    fn sdp_hevc_is_detected() {
        let sdp = "m=video 0 RTP/AVP 96\na=rtpmap:96 H265/90000\na=control:trackID=1\n";
        let video = parse_sdp_video(sdp, "rtsp://h:322/streaming/live/1").unwrap();
        assert_eq!(video.codec, VideoCodec::Hevc);
    }

    #[test]
    fn rtp_skips_header() {
        let mut pkt = vec![0x80, 96, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0];
        pkt.extend_from_slice(&[0x67, 0x42]);
        assert_eq!(rtp_payload(&pkt), Some(&[0x67, 0x42][..]));
    }

    #[test]
    fn fu_a_reassembles_nal() {
        let mut depay = H264Depay::default();
        let start = [0x7c, 0x85, 0xaa];
        let end = [0x7c, 0x45, 0xbb];
        assert!(depay.push(&start).is_empty());
        let nals = depay.push(&end);
        assert_eq!(nals.len(), 1);
        assert_eq!(&nals[0][..4], &[0, 0, 0, 1]);
        assert_eq!(nals[0][4], 0x65);
        assert_eq!(&nals[0][5..], &[0xaa, 0xbb]);
    }

    #[test]
    fn stap_a_splits_nals() {
        let payload = [0x18, 0x00, 0x02, 0x67, 0x42, 0x00, 0x02, 0x68, 0xce];
        let nals = stap_a(&payload);
        assert_eq!(nals.len(), 2);
        assert_eq!(nals[0], vec![0, 0, 0, 1, 0x67, 0x42]);
        assert_eq!(nals[1], vec![0, 0, 0, 1, 0x68, 0xce]);
    }

    #[test]
    fn digest_response_matches_rfc2617_example() {
        let challenge = DigestChallenge {
            realm: "testrealm@host.com".into(),
            nonce: "dcd98b7102dd2f0e8b11d0f600bfb0c093".into(),
        };
        let header = digest_auth(
            "Mufasa",
            "Circle Of Life",
            &challenge,
            "GET",
            "/dir/index.html",
        );
        let ha1 = md5_hex(b"Mufasa:testrealm@host.com:Circle Of Life");
        let ha2 = md5_hex(b"GET:/dir/index.html");
        let response =
            md5_hex(format!("{ha1}:dcd98b7102dd2f0e8b11d0f600bfb0c093:{ha2}").as_bytes());
        assert!(header.contains(&format!("response=\"{response}\"")));
    }

    #[test]
    fn session_strips_timeout() {
        assert_eq!(parse_session("1A2B;timeout=60").as_deref(), Some("1A2B"));
    }

    #[test]
    fn session_info_parses_timeout_and_defaults() {
        let info = parse_session_info("DEADBEEF; timeout=40").unwrap();
        assert_eq!(info.id, "DEADBEEF");
        assert_eq!(info.timeout_secs, 40);

        let default = parse_session_info("CAFE").unwrap();
        assert_eq!(default.id, "CAFE");
        assert_eq!(default.timeout_secs, 60);

        let clamped_low = parse_session_info("ABC;timeout=1").unwrap();
        assert_eq!(clamped_low.timeout_secs, 5);

        assert!(parse_session_info("  ;timeout=60").is_none());
    }

    #[test]
    fn sdp_parses_sprop_parameter_sets_with_annexb() {
        // Real H.264 baseline SPS/PPS base64 (includes trailing `=` padding)
        let sps_raw: &[u8] = &[
            0x67, 0x42, 0xc0, 0x1f, 0x95, 0xa0, 0x14, 0x01, 0x6e, 0xc0, 0x44,
        ];
        let pps_raw: &[u8] = &[0x68, 0xce, 0x3c, 0x80];
        let sps_b64 = base64::engine::general_purpose::STANDARD.encode(sps_raw);
        let pps_b64 = base64::engine::general_purpose::STANDARD.encode(pps_raw);
        let sdp = format!(
            "v=0\r\n\
             m=video 0 RTP/AVP 96\r\n\
             a=rtpmap:96 H264/90000\r\n\
             a=fmtp:96 packetization-mode=1; profile-level-id=42c01f; sprop-parameter-sets={sps_b64},{pps_b64}\r\n\
             a=control:trackID=0\r\n\
             m=audio 0 RTP/AVP 97\r\n\
             a=fmtp:97 sprop-parameter-sets=AAAA\r\n"
        );
        let video = parse_sdp_video(&sdp, "rtsp://192.168.1.9:322/streaming/live/1").unwrap();
        assert_eq!(video.sprop_nals.len(), 2);
        assert_eq!(video.sprop_nals[0], sps_raw);
        assert_eq!(video.sprop_nals[1], pps_raw);

        let annexb_nals = parse_sprop_parameter_sets(&sdp);
        assert_eq!(annexb_nals.len(), 2);
        assert_eq!(&annexb_nals[0][..4], &[0, 0, 0, 1]);
        assert_eq!(&annexb_nals[0][4..], sps_raw);
        assert_eq!(&annexb_nals[1][..4], &[0, 0, 0, 1]);
        assert_eq!(&annexb_nals[1][4..], pps_raw);
    }

    #[test]
    fn sprop_handles_unpadded_base64_and_whitespace() {
        let nals = parse_sprop_value(" Z0LAH5Wg , aM48gA ");
        assert_eq!(nals.len(), 2);
        assert_eq!(nals[0][0] & 0x1f, 7); // SPS
        assert_eq!(nals[1][0] & 0x1f, 8); // PPS
    }

    #[test]
    fn keepalive_state_machine_fallback_and_idempotent_teardown() {
        let t0 = Instant::now();
        let sess = RtspSessionInfo {
            id: "SESS42".into(),
            timeout_secs: 30,
        };
        let mut ka = RtspKeepalive::new("rtsp://10.0.0.2:322/streaming/live/1".into(), &sess, t0);
        assert_eq!(ka.timeout_secs(), 30);
        assert_eq!(ka.interval(), Duration::from_secs(15));
        assert_eq!(ka.method(), KeepaliveMethod::GetParameter);
        assert!(!ka.is_due(t0 + Duration::from_secs(14)));
        assert!(ka.is_due(t0 + Duration::from_secs(15)));

        let req1 = ka.build_keepalive(5, "Basic dGVzdA==", t0 + Duration::from_secs(15));
        assert!(req1.starts_with("GET_PARAMETER rtsp://10.0.0.2:322/streaming/live/1 RTSP/1.0\r\n"));
        assert!(req1.contains("CSeq: 5\r\n"));
        assert!(req1.contains("Session: SESS42\r\n"));
        assert_eq!(ka.pings_sent(), 1);
        assert!(!ka.is_due(t0 + Duration::from_secs(20)));

        // Server rejects GET_PARAMETER with 405 -> falls back to OPTIONS
        ka.on_response(405, Some(5));
        assert_eq!(ka.method(), KeepaliveMethod::Options);
        let req2 = ka.build_keepalive(6, "Basic dGVzdA==", t0 + Duration::from_secs(30));
        assert!(req2.starts_with("OPTIONS rtsp://10.0.0.2:322/streaming/live/1 RTSP/1.0\r\n"));
        assert!(req2.contains("Session: SESS42\r\n"));

        // Teardown is emitted once and suppresses subsequent teardowns & keepalives
        let td = ka.build_teardown(7, "Basic dGVzdA==").unwrap();
        assert!(td.starts_with("TEARDOWN rtsp://10.0.0.2:322/streaming/live/1 RTSP/1.0\r\n"));
        assert!(td.contains("CSeq: 7\r\n"));
        assert!(td.contains("Session: SESS42\r\n"));
        assert!(ka.teardown_sent());
        assert!(ka.build_teardown(8, "Basic dGVzdA==").is_none());
        assert!(!ka.is_due(t0 + Duration::from_secs(120)));
    }

    #[test]
    fn rtcp_tracker_builds_interleaved_channel_1_rr() {
        let t0 = Instant::now();
        let mut rtcp = RtcpTracker::new(t0);
        // Before any RTP packet, no RR
        assert!(rtcp
            .maybe_build_interleaved_rr(t0 + Duration::from_secs(10))
            .is_none());
        // Synthetic RTP packet: V=2, PT=96, seq=10, ssrc=0x11223344
        let pkt = [
            0x80, 96, 0x00, 0x0a, 0, 0, 0, 0, 0x11, 0x22, 0x33, 0x44, 0x65,
        ];
        rtcp.note_rtp(&pkt);
        assert!(rtcp
            .maybe_build_interleaved_rr(t0 + Duration::from_secs(2))
            .is_none());
        let rr = rtcp
            .maybe_build_interleaved_rr(t0 + Duration::from_secs(6))
            .unwrap();
        assert_eq!(rr[0], b'$');
        assert_eq!(rr[1], 1); // RTCP channel
        let payload_len = u16::from_be_bytes([rr[2], rr[3]]) as usize;
        assert_eq!(rr.len(), 4 + payload_len);
        assert_eq!(rr[4], 0x81); // V=2, RC=1
        assert_eq!(rr[5], 201); // RTCP RR
        assert_eq!(&rr[12..16], &[0x11, 0x22, 0x33, 0x44]); // peer SSRC
    }
}
