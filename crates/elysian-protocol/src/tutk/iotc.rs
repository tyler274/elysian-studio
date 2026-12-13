//! TUTK IOTC UDP transport: LAN `:32761` broadcast discovery, regional master
//! JOIN (`:10240`), `:3478` rendezvous + UDP hole-punching, relay fallback,
//! DTLS-PSK handshake framing, and encrypted ApplicationData send/recv.
//!
//! Clean-room port of OBN `IotcClient.cpp` (100% safe Rust).

use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, ToSocketAddrs, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rand::RngCore;

use crate::camera::CameraError;

use super::dtls::{
    alert_name, DtlsSession, CONTENT_ALERT, CONTENT_APP_DATA, CONTENT_CHANGE_CIPHER_SPEC,
    CONTENT_HANDSHAKE,
};
use super::scramble::{
    descramble_rx, reverse_trans_code_partial, trans_code_partial, DATA_SCRAMBLE_LEN,
};

pub const UID_LEN: usize = 20;
pub const LAN_SEARCH_PORT: u16 = 32761;
pub const MASTER_PORT: u16 = 10240;
pub const RELAY_PORT: u16 = 3478;

const SDK_VERSION_LE: [u8; 4] = [0x04, 0x03, 0x03, 0x04]; // TUTK SDK 4.3.3.4

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IotcPath {
    Lan,
    P2p,
    Relay,
}

/// Controls which TUTK IOTC transport paths are attempted during connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum TutkPathMode {
    /// Race LAN `:32761` broadcast (250 ms head start) against cloud master/rendezvous/relay.
    #[default]
    Auto,
    /// Skip LAN `:32761` broadcast completely; traverse Bambu/TUTK cloud master `:10240`
    /// → `:3478` rendezvous → UDP hole-punch (P2P) or `:3478` relay.
    CloudOnly,
    /// Skip LAN `:32761` broadcast AND skip direct P2P candidate punching; force
    /// ThroughTek `:3478` cloud relay server.
    RelayOnly,
}

#[inline]
fn any_cancelled(a: &AtomicBool, b: Option<&AtomicBool>) -> bool {
    a.load(Ordering::Relaxed) || b.is_some_and(|x| x.load(Ordering::Relaxed))
}

#[derive(Debug)]
pub enum RecvAppData {
    Data(Vec<u8>),
    Timeout,
    Disconnected,
}

/// One established IOTC UDP session (LAN, direct P2P, or relay).
pub struct IotcConn {
    pub sock: UdpSocket,
    pub peer: SocketAddrV4,
    pub session_token: [u8; 8],
    pub dtls: DtlsSession,
    pub relay_tag: u32,
    pub is_relay: bool,
    pub is_lan: bool,
    pub uid_upper: String,
    pub relay_cookie: [u8; 8],
    pub have_relay_cookie: bool,
    last_alive: Instant,
    closed: bool,
}

impl IotcConn {
    pub fn path(&self) -> IotcPath {
        if self.is_lan {
            IotcPath::Lan
        } else if self.is_relay {
            IotcPath::Relay
        } else {
            IotcPath::P2p
        }
    }

    /// Run DTLS 1.2 PSK handshake over this IOTC connection.
    #[allow(dead_code)]
    pub fn dtls_handshake(&mut self, passwd: &str, account: &str) -> Result<(), CameraError> {
        let never = AtomicBool::new(false);
        self.dtls_handshake_cancellable(passwd, account, &never)
    }

    /// Run DTLS 1.2 PSK handshake over this IOTC connection, aborting promptly if `cancelled` is set.
    pub fn dtls_handshake_cancellable(
        &mut self,
        passwd: &str,
        account: &str,
        cancelled: &AtomicBool,
    ) -> Result<(), CameraError> {
        if cancelled.load(Ordering::Relaxed) {
            return Err(CameraError::Message("TUTK DTLS cancelled".into()));
        }
        let mut ds = DtlsSession {
            relay_tag: self.relay_tag,
            ..Default::default()
        };
        rand::rngs::OsRng.fill_bytes(&mut ds.client_random);

        let mut transcript = Vec::new();
        let hello = ds.build_client_hello(&mut transcript);
        let hello_seq = ds.pkt_seq;
        ds.pkt_seq = ds.pkt_seq.wrapping_add(1);

        let send_hello = |sock: &UdpSocket, peer: SocketAddrV4, tok: &[u8; 8], tag: u32| {
            send_dtls_packet(sock, peer, 0, tok, &hello, hello_seq, tag)
        };

        // Sent twice up front against early loss; repeats reuse hello_seq.
        send_hello(&self.sock, self.peer, &self.session_token, self.relay_tag)?;
        let _ = send_hello(&self.sock, self.peer, &self.session_token, self.relay_tag);

        // Off-LAN direct P2P needs a 02 04 33 packet between ClientHello and ServerHello.
        if !self.is_relay && !self.is_lan && !self.uid_upper.is_empty() {
            send_ctrl_0x33(
                &self.sock,
                self.peer,
                &self.uid_upper,
                &self.session_token,
                0x02,
            )?;
        }

        let mut flight = None;
        for attempt in 0..3 {
            if cancelled.load(Ordering::Relaxed) {
                return Err(CameraError::Message("TUTK DTLS cancelled".into()));
            }
            if attempt > 0 {
                let _ = send_hello(&self.sock, self.peer, &self.session_token, self.relay_tag);
            }
            if let Some(pkt) = recv_dtls_packet(
                &self.sock,
                self.peer,
                Duration::from_millis(1000),
                cancelled,
            ) {
                if pkt.len() >= 13 {
                    flight = Some(pkt);
                    break;
                }
            }
        }
        let flight = flight.ok_or_else(|| {
            if cancelled.load(Ordering::Relaxed) {
                CameraError::Message("TUTK DTLS cancelled".into())
            } else {
                CameraError::Message("TUTK DTLS: timed out waiting for ServerHello".into())
            }
        })?;

        let server_pub = ds.parse_server_hello_flight(&flight, &mut transcript)?;
        tracing::debug!(
            target: "elysian_protocol::tutk",
            suite = format!("0x{:04x}", ds.cipher_suite),
            ems = ds.use_ems,
            etm = ds.use_etm,
            "TUTK DTLS ServerHello parsed"
        );

        let flight2 = ds.build_client_flight2(&server_pub, passwd, account, &mut transcript)?;
        let f2_seq = ds.pkt_seq;
        ds.pkt_seq = ds.pkt_seq.wrapping_add(1);
        send_dtls_packet(
            &self.sock,
            self.peer,
            0,
            &self.session_token,
            &flight2,
            f2_seq,
            self.relay_tag,
        )?;

        let srv_fin = recv_server_finished(&self.sock, self.peer, &ds, &mut transcript, cancelled)?;
        ds.verify_server_finished(&srv_fin, &transcript)?;

        ds.tx_seq = 1;
        ds.rx_seq = 1;
        ds.handshake_complete = true;
        self.dtls = ds;
        tracing::debug!(target: "elysian_protocol::tutk", "TUTK DTLS handshake complete");
        Ok(())
    }

    /// Encrypt and send one DTLS ApplicationData record over IOTC.
    pub fn send_app_data(&mut self, data: &[u8]) -> Result<(), CameraError> {
        let dtls_rec = self.dtls.encrypt_record(CONTENT_APP_DATA, data)?;
        let seq = self.dtls.pkt_seq;
        self.dtls.pkt_seq = self.dtls.pkt_seq.wrapping_add(1);
        let sub_epoch = if self.is_relay {
            self.dtls.epoch as u32
        } else {
            0
        };
        send_dtls_packet(
            &self.sock,
            self.peer,
            sub_epoch,
            &self.session_token,
            &dtls_rec,
            seq,
            self.relay_tag,
        )
    }

    /// Receive and decrypt one DTLS ApplicationData record, servicing P2P/relay
    /// keepalives on the way.
    pub fn recv_app_data(&mut self, timeout: Duration) -> Result<RecvAppData, CameraError> {
        if !self.is_relay && self.last_alive.elapsed() >= Duration::from_secs(2) {
            let _ = send_p2p_session_ctrl(&self.sock, self.peer, &self.session_token, 0x27);
            self.last_alive = Instant::now();
        }

        let deadline = Instant::now() + timeout;
        let mut raw = vec![0u8; 65536 + 64];
        loop {
            let now = Instant::now();
            let remain = deadline.saturating_duration_since(now);
            let step = if timeout.is_zero() {
                Duration::from_millis(1)
            } else {
                remain.clamp(Duration::from_millis(1), Duration::from_millis(200))
            };
            let _ = self.sock.set_read_timeout(Some(step));

            match self.sock.recv_from(&mut raw) {
                Ok((n, src)) => {
                    if n < 16 {
                        if Instant::now() >= deadline {
                            return Ok(RecvAppData::Timeout);
                        }
                        continue;
                    }
                    let SocketAddr::V4(src_v4) = src else {
                        continue;
                    };
                    if src_v4 != self.peer {
                        continue;
                    }
                    descramble_rx(&mut raw[..n]);
                    if raw[0] != 0x04 || raw[1] != 0x02 {
                        continue;
                    }

                    // Re-ACK 03 03 43 pairing confirmed so relay stops retrying.
                    if raw[8] == 0x03 && raw[9] == 0x03 && raw[10] == 0x43 {
                        let tag = if n >= 40 {
                            u32::from_le_bytes([raw[36], raw[37], raw[38], raw[39]])
                        } else {
                            0
                        };
                        let _ = send_rdv_ack(
                            &self.sock,
                            src_v4,
                            &self.uid_upper,
                            &self.session_token,
                            tag,
                        );
                        continue;
                    }

                    // Relay peer disconnect notification (13 05 42).
                    if self.is_relay
                        && n == 24
                        && raw[8] == 0x13
                        && raw[9] == 0x05
                        && raw[10] == 0x42
                    {
                        return Ok(RecvAppData::Disconnected);
                    }

                    // Relay keepalive ping (23 05 42) -> answer pong (24 05 24).
                    if self.is_relay
                        && n == 24
                        && raw[8] == 0x23
                        && raw[9] == 0x05
                        && raw[10] == 0x42
                    {
                        self.relay_cookie.copy_from_slice(&raw[16..24]);
                        self.have_relay_cookie = true;
                        let mut pong = [0u8; 24];
                        pong.copy_from_slice(&raw[..24]);
                        pong[2] = 0x1c;
                        pong[8] = 0x24;
                        pong[9] = 0x05;
                        pong[10] = 0x24;
                        trans_code_partial(&mut pong);
                        let _ = self.sock.send_to(&pong, self.peer);
                        continue;
                    }

                    let is_dtls = if self.is_relay {
                        raw[8] == 0x03 && raw[9] == 0x05 && raw[10] == 0x42
                    } else {
                        raw[9] == 0x04
                            && ((raw[8] == 0x08 && raw[10] == 0x12)
                                || (raw[8] == 0x07 && raw[10] == 0x21))
                    };
                    if !is_dtls || n < 28 + 13 {
                        continue;
                    }
                    if raw[28] != CONTENT_APP_DATA {
                        continue;
                    }
                    match self.dtls.decrypt_record(&raw[28..n]) {
                        Ok(plain) => {
                            self.dtls.rx_seq += 1;
                            return Ok(RecvAppData::Data(plain));
                        }
                        Err(err) => {
                            tracing::debug!(
                                target: "elysian_protocol::tutk",
                                error = %err,
                                "TUTK DTLS record decrypt failed"
                            );
                        }
                    }
                }
                Err(err)
                    if matches!(
                        err.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    if Instant::now() >= deadline {
                        return Ok(RecvAppData::Timeout);
                    }
                }
                Err(err) => return Err(err.into()),
            }
        }
    }

    /// Send goodbye packets to release the printer's TUTK worker slot immediately.
    pub fn close(&mut self) {
        if self.closed {
            return;
        }
        self.closed = true;
        if self.is_relay && self.relay_tag != 0 {
            let mut pkt = [0u8; 24];
            pkt[0] = 0x04;
            pkt[1] = 0x02;
            pkt[2] = 0x1c;
            pkt[3] = 0x0a;
            pkt[4] = 0x08;
            pkt[8] = 0x14;
            pkt[9] = 0x05;
            pkt[10] = 0x24;
            pkt[12..16].copy_from_slice(&self.relay_tag.to_le_bytes());
            if self.have_relay_cookie {
                pkt[16..24].copy_from_slice(&self.relay_cookie);
            } else {
                pkt[16..24].copy_from_slice(&self.session_token);
            }
            trans_code_partial(&mut pkt);
            for _ in 0..5 {
                let _ = self.sock.send_to(&pkt, self.peer);
            }
        } else if !self.is_relay {
            for _ in 0..3 {
                let _ = send_p2p_session_ctrl(&self.sock, self.peer, &self.session_token, 0x17);
            }
        }
    }
}

impl Drop for IotcConn {
    fn drop(&mut self) {
        self.close();
    }
}

// ---------------------------------------------------------------------------
// Packet builders & helpers
// ---------------------------------------------------------------------------

pub fn write_rdv_hdr(p: &mut [u8], body_len: u32, t0: u8, t1: u8, t2: u8) {
    p[..16].fill(0);
    p[0] = 0x04;
    p[1] = 0x02;
    p[2] = 0x1c;
    p[3] = 0x02;
    p[4..8].copy_from_slice(&body_len.to_le_bytes());
    p[8] = t0;
    p[9] = t1;
    p[10] = t2;
}

fn copy_uid(dst: &mut [u8], uid_upper: &str) {
    let bytes = uid_upper.as_bytes();
    let n = bytes.len().min(UID_LEN).min(dst.len());
    dst[..n].copy_from_slice(&bytes[..n]);
}

/// Build an IOTC-encapsulated DTLS datagram (unscrambled or scrambled depending on caller).
pub fn build_dtls_datagram(
    is_relay: bool,
    epoch: u32,
    session_token: &[u8; 8],
    dtls_data: &[u8],
    pkt_seq: u16,
    relay_tag: u32,
) -> Result<Vec<u8>, CameraError> {
    if dtls_data.len() > 0xffff - 12 {
        return Err(CameraError::Message("TUTK DTLS datagram too large".into()));
    }
    let total = 28 + dtls_data.len();
    let mut pkt = vec![0u8; total];
    let payload_len = (12 + dtls_data.len()) as u16;

    pkt[0] = 0x04;
    pkt[1] = 0x02;
    pkt[2] = 0x1c;
    pkt[3] = 0x0b;
    pkt[4..6].copy_from_slice(&payload_len.to_le_bytes());
    pkt[6..8].copy_from_slice(&pkt_seq.to_le_bytes());

    if is_relay {
        pkt[8] = 0x04;
        pkt[9] = 0x05;
        pkt[10] = 0x24;
        pkt[11] = 0x00;
        pkt[12] = (relay_tag & 0xff) as u8;
        pkt[13] = ((relay_tag >> 8) & 0xff) as u8;
        pkt[14] = ((relay_tag >> 16) & 0xff) as u8;
        pkt[15] = 0x01;
        pkt[16] = 0x0c;
        pkt[20..28].copy_from_slice(session_token);
    } else {
        pkt[8] = 0x07;
        pkt[9] = 0x04;
        pkt[10] = 0x21;
        pkt[11] = 0x00;
        pkt[12] = session_token[0];
        pkt[13] = session_token[1];
        pkt[14] = 0x00;
        pkt[15] = 0x01;
        pkt[16] = 0x0c;
        pkt[17] = ((epoch >> 8) & 0xff) as u8;
        pkt[18] = (epoch & 0xff) as u8;
        pkt[19] = 0x00;
        pkt[20..28].copy_from_slice(session_token);
    }
    pkt[28..].copy_from_slice(dtls_data);

    let scram = total.min(DATA_SCRAMBLE_LEN);
    trans_code_partial(&mut pkt[..scram]);
    Ok(pkt)
}

fn send_dtls_packet(
    sock: &UdpSocket,
    dst: SocketAddrV4,
    epoch: u32,
    session_token: &[u8; 8],
    dtls_data: &[u8],
    pkt_seq: u16,
    relay_tag: u32,
) -> Result<(), CameraError> {
    let is_relay = dst.port() == RELAY_PORT;
    let pkt = build_dtls_datagram(
        is_relay,
        epoch,
        session_token,
        dtls_data,
        pkt_seq,
        relay_tag,
    )?;
    let n = sock.send_to(&pkt, dst)?;
    if n != pkt.len() {
        return Err(CameraError::Message("short UDP send on TUTK DTLS".into()));
    }
    Ok(())
}

fn recv_dtls_packet(
    sock: &UdpSocket,
    peer: SocketAddrV4,
    timeout: Duration,
    cancelled: &AtomicBool,
) -> Option<Vec<u8>> {
    let _ = sock.set_read_timeout(Some(Duration::from_millis(50)));
    let deadline = Instant::now() + timeout;
    let mut raw = [0u8; 2048];
    while Instant::now() < deadline && !cancelled.load(Ordering::Relaxed) {
        let Ok((n, src)) = sock.recv_from(&mut raw) else {
            continue;
        };
        if n < 24 {
            continue;
        }
        let SocketAddr::V4(src_v4) = src else {
            continue;
        };
        if src_v4 != peer {
            continue;
        }
        descramble_rx(&mut raw[..n]);
        if raw[0] != 0x04 || raw[1] != 0x02 {
            continue;
        }
        // Answer relay keepalive ping during handshake.
        if n == 24 && raw[8] == 0x23 && raw[9] == 0x05 && raw[10] == 0x42 {
            let mut pong = [0u8; 24];
            pong.copy_from_slice(&raw[..24]);
            pong[2] = 0x1c;
            pong[8] = 0x24;
            pong[9] = 0x05;
            pong[10] = 0x24;
            trans_code_partial(&mut pong);
            let _ = sock.send_to(&pong, src_v4);
            continue;
        }
        if n < 29 {
            continue;
        }
        let ct = raw[28];
        if ct != CONTENT_HANDSHAKE && ct != CONTENT_CHANGE_CIPHER_SPEC && ct != CONTENT_ALERT {
            continue;
        }
        return Some(raw[28..n].to_vec());
    }
    None
}

fn recv_server_finished(
    sock: &UdpSocket,
    peer: SocketAddrV4,
    ds: &DtlsSession,
    transcript: &mut Vec<u8>,
    cancelled: &AtomicBool,
) -> Result<Vec<u8>, CameraError> {
    let deadline = Instant::now() + Duration::from_secs(4);
    while Instant::now() < deadline {
        if cancelled.load(Ordering::Relaxed) {
            return Err(CameraError::Message("TUTK DTLS cancelled".into()));
        }
        let Some(raw) = recv_dtls_packet(sock, peer, Duration::from_millis(500), cancelled) else {
            continue;
        };
        if raw.len() < 13 {
            continue;
        }
        let mut off = 0usize;
        while off + 13 <= raw.len() {
            let rec = &raw[off..];
            let rlen = 13 + u16::from_be_bytes([rec[11], rec[12]]) as usize;
            if off + rlen > raw.len() {
                break;
            }
            off += rlen;
            if rec[0] == CONTENT_ALERT {
                let level = rec.get(13).copied().unwrap_or(0);
                let desc = rec.get(14).copied().unwrap_or(0);
                return Err(CameraError::Message(format!(
                    "TUTK DTLS server alert level={level} desc={desc} ({})",
                    alert_name(desc)
                )));
            }
            if rec[0] != CONTENT_HANDSHAKE {
                continue;
            }
            let epoch = u16::from_be_bytes([rec[3], rec[4]]);
            if epoch == 0 {
                // NewSessionTicket (epoch 0) is part of the Finished transcript.
                transcript.extend_from_slice(&rec[13..rlen]);
                continue;
            }
            return ds.decrypt_record(&rec[..rlen]);
        }
    }
    Err(CameraError::Message(
        "TUTK DTLS: timed out waiting for server Finished".into(),
    ))
}

fn send_ctrl_0x33(
    sock: &UdpSocket,
    dst: SocketAddrV4,
    uid_upper: &str,
    session_token: &[u8; 8],
    step: u8,
) -> Result<(), CameraError> {
    let mut pkt = [0u8; 52];
    write_rdv_hdr(&mut pkt, 36, step, 0x04, 0x33);
    copy_uid(&mut pkt[16..36], uid_upper);
    pkt[36..44].copy_from_slice(session_token);
    trans_code_partial(&mut pkt);
    sock.send_to(&pkt, dst)?;
    Ok(())
}

fn send_p2p_session_ctrl(
    sock: &UdpSocket,
    dst: SocketAddrV4,
    session_token: &[u8; 8],
    t0: u8,
) -> Result<(), CameraError> {
    let mut pkt = [0u8; 24];
    write_rdv_hdr(&mut pkt, 8, t0, 0x04, 0x21);
    pkt[3] = 0x0a;
    pkt[16..24].copy_from_slice(session_token);
    trans_code_partial(&mut pkt);
    sock.send_to(&pkt, dst)?;
    Ok(())
}

/// Build an 88-byte `01 06 21` LAN broadcast search packet (scrambled).
pub fn build_lan_search_packet(
    uid_upper: &str,
    session_token: &[u8; 8],
    authkey: &str,
) -> [u8; 88] {
    let mut pkt = [0u8; 88];
    write_rdv_hdr(&mut pkt, 72, 0x01, 0x06, 0x21);
    copy_uid(&mut pkt[16..36], uid_upper);
    pkt[52..56].copy_from_slice(&SDK_VERSION_LE);
    pkt[56..64].copy_from_slice(session_token);
    pkt[64] = 0x01;
    let kb = authkey.as_bytes();
    let kn = kb.len().min(8);
    pkt[74..74 + kn].copy_from_slice(&kb[..kn]);
    trans_code_partial(&mut pkt);
    pkt
}

/// Build a 54-byte master JOIN (`07 10 18`) packet (scrambled).
pub fn build_relay_join_packet(uid_upper: &str, relay_id: &str) -> [u8; 54] {
    let mut pkt = [0u8; 54];
    write_rdv_hdr(&mut pkt, 38, 0x07, 0x10, 0x18);
    copy_uid(&mut pkt[16..36], uid_upper);
    let rb = relay_id.as_bytes();
    let rn = rb.len().min(16);
    pkt[36..36 + rn].copy_from_slice(&rb[..rn]);
    pkt[52] = 0x06;
    pkt[53] = 0x00;
    trans_code_partial(&mut pkt);
    pkt
}

fn send_relay_knock(
    sock: &UdpSocket,
    dst: SocketAddrV4,
    uid_upper: &str,
    session_token: &[u8; 8],
    directed: bool,
) -> Result<(), CameraError> {
    let mut pkt = [0u8; 88];
    write_rdv_hdr(&mut pkt, 72, 0x01, 0x06, 0x21);
    copy_uid(&mut pkt[16..36], uid_upper);
    pkt[52..56].copy_from_slice(&SDK_VERSION_LE);
    pkt[56..64].copy_from_slice(session_token);
    if !directed {
        const INIT_FLAGS: [u8; 24] = [
            0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x64, 0x64, 0x35, 0x35,
            0x36, 0x63, 0x63, 0x04, 0x13, 0x13, 0x66, 0x0c, 0x0c, 0x05,
        ];
        pkt[64..88].copy_from_slice(&INIT_FLAGS);
    } else {
        const DIR_FLAGS: [u8; 24] = [
            0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x63, 0x04, 0x13, 0x13, 0x04, 0x0c, 0x0c, 0x63,
        ];
        pkt[64..88].copy_from_slice(&DIR_FLAGS);
    }
    trans_code_partial(&mut pkt);
    sock.send_to(&pkt, dst)?;
    Ok(())
}

// ---------------------------------------------------------------------------
// LAN discovery (:32761)
// ---------------------------------------------------------------------------

/// Parse Linux `/proc/net/route` for on-link IPv4 subnet broadcast addresses.
/// This ensures LAN broadcasts hit local Wi-Fi/Ethernet subnets even when a VPN
/// (e.g. WireGuard) holds the default route for `255.255.255.255`.
pub(crate) fn parse_proc_net_route_broadcasts(contents: &str) -> Vec<Ipv4Addr> {
    let mut out = Vec::new();
    for line in contents.lines().skip(1) {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() < 8 {
            continue;
        }
        let Ok(dest) = u32::from_str_radix(cols[1], 16) else {
            continue;
        };
        let Ok(gw) = u32::from_str_radix(cols[2], 16) else {
            continue;
        };
        let Ok(flags) = u32::from_str_radix(cols[3], 16) else {
            continue;
        };
        let Ok(mask) = u32::from_str_radix(cols[7], 16) else {
            continue;
        };
        // RTF_UP (0x1), on-link (gw == 0), non-default, non-host mask
        if (flags & 0x1) == 0 || gw != 0 || mask == 0 || mask == 0xffff_ffff {
            continue;
        }
        // /proc/net/route stores IPv4 in host byte order (little-endian on x86_64/aarch64)
        let dest_ip = Ipv4Addr::from(dest.to_ne_bytes());
        if dest_ip.is_loopback() || dest_ip.is_unspecified() {
            continue;
        }
        let d_u32 = u32::from(dest_ip);
        let m_u32 = u32::from(Ipv4Addr::from(mask.to_ne_bytes()));
        let bcast = Ipv4Addr::from((d_u32 & m_u32) | !m_u32);
        if !bcast.is_loopback() && !bcast.is_unspecified() && !out.contains(&bcast) {
            out.push(bcast);
        }
    }
    out
}

fn lan_broadcast_targets(lan_hint: Option<Ipv4Addr>) -> Vec<SocketAddrV4> {
    let mut ips = Vec::new();
    if let Some(hint) = lan_hint {
        if !hint.is_unspecified() && !hint.is_loopback() {
            ips.push(hint);
        }
    }
    if let Ok(route) = std::fs::read_to_string("/proc/net/route") {
        for ip in parse_proc_net_route_broadcasts(&route) {
            if !ips.contains(&ip) {
                ips.push(ip);
            }
        }
    }
    if !ips.contains(&Ipv4Addr::BROADCAST) {
        ips.push(Ipv4Addr::BROADCAST);
    }
    ips.into_iter()
        .map(|ip| SocketAddrV4::new(ip, LAN_SEARCH_PORT))
        .collect()
}

/// Find the printer on the local network via UDP `:32761` broadcast search.
pub fn iotc_lan_connect(
    uid_upper: &str,
    authkey: &str,
    timeout: Duration,
    lan_hint: Option<Ipv4Addr>,
    cancelled: &AtomicBool,
) -> Result<IotcConn, CameraError> {
    if uid_upper.len() != UID_LEN {
        return Err(CameraError::Message(format!(
            "TUTK UID must be {UID_LEN} chars, got {}",
            uid_upper.len()
        )));
    }
    let sock = UdpSocket::bind("0.0.0.0:0")?;
    let _ = sock.set_broadcast(true);

    let mut session_token = [0u8; 8];
    rand::rngs::OsRng.fill_bytes(&mut session_token);
    let search = build_lan_search_packet(uid_upper, &session_token, authkey);
    let targets = lan_broadcast_targets(lan_hint);

    let deadline = Instant::now() + timeout;
    let mut next_send = Instant::now();
    let mut resp = [0u8; 512];
    let mut found_peer = None;

    while Instant::now() < deadline && !cancelled.load(Ordering::Relaxed) {
        let now = Instant::now();
        if now >= next_send {
            for &t in &targets {
                let _ = sock.send_to(&search, t);
            }
            next_send = now + Duration::from_millis(250);
        }
        let _ = sock.set_read_timeout(Some(Duration::from_millis(50)));
        let Ok((n, src)) = sock.recv_from(&mut resp) else {
            continue;
        };
        if n < 200 {
            continue;
        }
        reverse_trans_code_partial(&mut resp[..n]);
        if resp[0] != 0x04
            || resp[1] != 0x02
            || resp[8] != 0x02
            || resp[9] != 0x06
            || resp[10] != 0x12
        {
            continue;
        }
        if &resp[16..36] != uid_upper.as_bytes() {
            continue;
        }
        if &resp[188..196] != session_token.as_slice() {
            continue;
        }
        if let SocketAddr::V4(v4) = src {
            found_peer = Some(v4);
            break;
        }
    }

    let peer = found_peer.ok_or_else(|| {
        CameraError::Message(format!(
            "TUTK LAN search timed out after {} ms",
            timeout.as_millis()
        ))
    })?;

    // Stock repeats the search unicast to the printer before starting DTLS.
    let _ = sock.send_to(&search, peer);
    tracing::debug!(
        target: "elysian_protocol::tutk",
        peer = %peer,
        "TUTK printer answered LAN search"
    );

    Ok(IotcConn {
        sock,
        peer,
        session_token,
        dtls: DtlsSession::default(),
        relay_tag: 0,
        is_relay: false,
        is_lan: true,
        uid_upper: uid_upper.to_string(),
        relay_cookie: [0u8; 8],
        have_relay_cookie: false,
        last_alive: Instant::now(),
        closed: false,
    })
}

// ---------------------------------------------------------------------------
// Master JOIN + Off-LAN :3478 rendezvous + Punch + Relay fallback
// ---------------------------------------------------------------------------

fn read_addr_rec(p: &[u8]) -> Option<SocketAddrV4> {
    if p.len() < 8 || p[0] != 0x02 || p[1] != 0x00 {
        return None;
    }
    let port = u16::from_be_bytes([p[2], p[3]]);
    let ip = Ipv4Addr::new(p[4], p[5], p[6], p[7]);
    if port == 0 || ip.is_unspecified() {
        return None;
    }
    Some(SocketAddrV4::new(ip, port))
}

pub(crate) fn parse_rdv_servers(reply: &[u8]) -> Vec<SocketAddrV4> {
    let mut out = Vec::new();
    if reply.len() < 24 {
        return out;
    }
    for i in 16..=reply.len() - 8 {
        if let Some(a) = read_addr_rec(&reply[i..i + 8]) {
            if a.port() == RELAY_PORT && !out.iter().any(|x: &SocketAddrV4| x.ip() == a.ip()) {
                out.push(a);
                if out.len() >= 4 {
                    break;
                }
            }
        }
    }
    out
}

pub(crate) fn parse_reflexive(reply: &[u8]) -> Option<SocketAddrV4> {
    if reply.len() < 24 {
        return None;
    }
    for i in 16..=reply.len() - 8 {
        if let Some(a) = read_addr_rec(&reply[i..i + 8]) {
            if a.port() != RELAY_PORT {
                return Some(a);
            }
        }
    }
    None
}

pub(crate) fn parse_candidates(reply: &[u8]) -> Vec<SocketAddrV4> {
    let mut out = Vec::new();
    let mut i = 36usize;
    while i + 8 <= reply.len() && out.len() < 4 {
        let p = &reply[i..i + 8];
        if p[1] == 0x00 && (p[0] == 0x00 || p[0] == 0x02) {
            let port = u16::from_be_bytes([p[2], p[3]]);
            let ip = Ipv4Addr::new(p[4], p[5], p[6], p[7]);
            if port != 0 && !ip.is_unspecified() {
                let a = SocketAddrV4::new(ip, port);
                if !out.contains(&a) {
                    out.push(a);
                }
            }
        }
        i += 16;
    }
    out
}

fn local_endpoint_for(remote: SocketAddrV4, bound_port: u16) -> SocketAddrV4 {
    if let Ok(probe) = UdpSocket::bind("0.0.0.0:0") {
        if probe.connect(remote).is_ok() {
            if let Ok(SocketAddr::V4(v4)) = probe.local_addr() {
                return SocketAddrV4::new(*v4.ip(), bound_port);
            }
        }
    }
    SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, bound_port)
}

fn send_stun_probe(sock: &UdpSocket, dst: SocketAddrV4, txn: &[u8; 8]) {
    let mut pkt = [0u8; 24];
    write_rdv_hdr(&mut pkt, 8, 0x03, 0x80, 0x3f);
    pkt[16..24].copy_from_slice(txn);
    trans_code_partial(&mut pkt);
    let _ = sock.send_to(&pkt, dst);
}

fn send_rdv_authkey(sock: &UdpSocket, dst: SocketAddrV4, uid_upper: &str, authkey: &str) {
    let mut pkt = [0u8; 48];
    write_rdv_hdr(&mut pkt, 32, 0x14, 0x02, 0x24);
    copy_uid(&mut pkt[16..36], uid_upper);
    let kb = authkey.as_bytes();
    let kn = kb.len().min(8);
    pkt[40..40 + kn].copy_from_slice(&kb[..kn]);
    trans_code_partial(&mut pkt);
    let _ = sock.send_to(&pkt, dst);
}

fn send_rdv_token(
    sock: &UdpSocket,
    dst: SocketAddrV4,
    uid_upper: &str,
    token: &[u8; 8],
    authkey: &str,
) {
    let mut pkt = [0u8; 64];
    write_rdv_hdr(&mut pkt, 48, 0x0a, 0x02, 0x24);
    copy_uid(&mut pkt[16..36], uid_upper);
    pkt[36..44].copy_from_slice(token);
    pkt[44] = 0x3c;
    let kb = authkey.as_bytes();
    let kn = kb.len().min(8);
    pkt[56..56 + kn].copy_from_slice(&kb[..kn]);
    trans_code_partial(&mut pkt);
    let _ = sock.send_to(&pkt, dst);
}

fn send_rdv_punch(
    sock: &UdpSocket,
    server: SocketAddrV4,
    uid_upper: &str,
    token: &[u8; 8],
    local_ep: SocketAddrV4,
    reflexive: SocketAddrV4,
) {
    let mut pkt = [0u8; 544];
    write_rdv_hdr(&mut pkt, 528, 0x04, 0x08, 0x24);
    copy_uid(&mut pkt[16..36], uid_upper);
    const PUNCH_CONST: [u8; 16] = [
        0x00, 0x02, 0xff, 0x04, 0xa6, 0xff, 0xff, 0xff, 0x00, 0x00, 0x00, 0x00, 0x04, 0x03, 0x03,
        0x04,
    ];
    pkt[52..68].copy_from_slice(&PUNCH_CONST);
    pkt[68..76].copy_from_slice(token);
    pkt[76] = 0x00;
    pkt[77] = 0x00;
    pkt[78..80].copy_from_slice(&local_ep.port().to_be_bytes());
    pkt[80..84].copy_from_slice(&local_ep.ip().octets());
    pkt[140] = 0x02;
    pkt[141] = 0x00;
    pkt[142..144].copy_from_slice(&reflexive.port().to_be_bytes());
    pkt[144..148].copy_from_slice(&reflexive.ip().octets());
    pkt[540] = 0x42;
    pkt[541] = 0x02;
    trans_code_partial(&mut pkt);
    let _ = sock.send_to(&pkt, server);
}

fn send_rdv_random(
    sock: &UdpSocket,
    dst: SocketAddrV4,
    uid_upper: &str,
    local_ep: SocketAddrV4,
    token: &[u8; 8],
    authkey: &str,
) {
    let mut pkt = [0u8; 288];
    write_rdv_hdr(&mut pkt, 272, 0x03, 0x02, 0x34);
    copy_uid(&mut pkt[16..36], uid_upper);
    pkt[36] = 0x00;
    pkt[37] = 0x00;
    pkt[38..40].copy_from_slice(&local_ep.port().to_be_bytes());
    pkt[40..44].copy_from_slice(&local_ep.ip().octets());
    pkt[100..108].copy_from_slice(token);
    pkt[108] = 0x02;
    let kb = authkey.as_bytes();
    let kn = kb.len().min(8);
    pkt[272..272 + kn].copy_from_slice(&kb[..kn]);
    trans_code_partial(&mut pkt);
    let _ = sock.send_to(&pkt, dst);
}

fn send_punch_to_candidate(sock: &UdpSocket, cand: SocketAddrV4, uid_upper: &str, token: &[u8; 8]) {
    let mut pkt = [0u8; 52];
    write_rdv_hdr(&mut pkt, 36, 0x01, 0x04, 0x33);
    copy_uid(&mut pkt[16..36], uid_upper);
    pkt[36..44].copy_from_slice(token);
    let r: u32 = rand::rngs::OsRng.next_u32();
    pkt[48..52].copy_from_slice(&r.to_le_bytes());
    trans_code_partial(&mut pkt);
    let _ = sock.send_to(&pkt, cand);
}

fn send_rdv_punch2(sock: &UdpSocket, dst: SocketAddrV4, uid_upper: &str, token: &[u8; 8]) {
    let mut pkt = [0u8; 60];
    write_rdv_hdr(&mut pkt, 44, 0x09, 0x02, 0x24);
    copy_uid(&mut pkt[16..36], uid_upper);
    pkt[36..44].copy_from_slice(token);
    pkt[44] = 0x01; // Relay request flag
    const TRAILER: [u8; 12] = [
        0x04, 0x03, 0x03, 0x04, 0x1c, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00,
    ];
    pkt[48..60].copy_from_slice(&TRAILER);
    trans_code_partial(&mut pkt);
    let _ = sock.send_to(&pkt, dst);
}

fn send_rdv_ack(
    sock: &UdpSocket,
    dst: SocketAddrV4,
    uid_upper: &str,
    token: &[u8; 8],
    tag: u32,
) -> Result<(), CameraError> {
    let mut pkt = [0u8; 44];
    write_rdv_hdr(&mut pkt, 28, 0x0c, 0x03, 0x24);
    pkt[12..16].copy_from_slice(&tag.to_le_bytes());
    copy_uid(&mut pkt[16..36], uid_upper);
    pkt[36..44].copy_from_slice(token);
    trans_code_partial(&mut pkt);
    sock.send_to(&pkt, dst)?;
    Ok(())
}

struct RendezvousOutcome {
    peer: SocketAddrV4,
    relay_tag: u32,
    punched: bool,
}

#[allow(clippy::too_many_arguments)]
fn offlan_rendezvous(
    sock: &UdpSocket,
    master_reply: &[u8],
    uid_upper: &str,
    authkey: &str,
    session_token: &[u8; 8],
    relay_only: bool,
    cancel_a: &AtomicBool,
    cancel_b: Option<&AtomicBool>,
) -> Option<RendezvousOutcome> {
    if authkey.is_empty() {
        return None;
    }
    let servers = parse_rdv_servers(master_reply);
    if servers.is_empty() {
        return None;
    }
    let mut reflexive = parse_reflexive(master_reply).unwrap_or(servers[0]);
    let bound_port = match sock.local_addr() {
        Ok(SocketAddr::V4(v4)) => v4.port(),
        _ => 0,
    };
    let local_ep = local_endpoint_for(servers[0], bound_port);
    let mut txn = [0u8; 8];
    rand::rngs::OsRng.fill_bytes(&mut txn);

    for &srv in &servers {
        send_stun_probe(sock, srv, &txn);
        send_rdv_authkey(sock, srv, uid_upper, authkey);
    }

    let _ = sock.set_read_timeout(Some(Duration::from_millis(50)));
    let mut candidates: Vec<SocketAddrV4> = Vec::new();
    let start = Instant::now();
    let deadline = start + Duration::from_secs(15);
    let mut last_probe = start;
    let mut last_challenge = start.checked_sub(Duration::from_secs(1)).unwrap_or(start);
    let mut last_session = last_challenge;
    let mut last_punch = last_challenge;
    let mut resp = [0u8; 1024];

    while Instant::now() < deadline {
        if any_cancelled(cancel_a, cancel_b) {
            return None;
        }
        let now = Instant::now();
        if !candidates.is_empty() {
            if now.saturating_duration_since(last_punch) >= Duration::from_millis(250) {
                last_punch = now;
                if !relay_only {
                    for &c in &candidates {
                        send_punch_to_candidate(sock, c, uid_upper, session_token);
                    }
                }
                for &srv in &servers {
                    send_rdv_punch2(sock, srv, uid_upper, session_token);
                    send_rdv_authkey(sock, srv, uid_upper, authkey);
                }
            }
        } else if now.saturating_duration_since(last_probe) >= Duration::from_secs(2) {
            last_probe = now;
            for &srv in &servers {
                send_stun_probe(sock, srv, &txn);
                send_rdv_authkey(sock, srv, uid_upper, authkey);
            }
        }

        let Ok((n, src)) = sock.recv_from(&mut resp) else {
            continue;
        };
        let SocketAddr::V4(src_v4) = src else {
            continue;
        };
        if n < 16 {
            continue;
        }
        reverse_trans_code_partial(&mut resp[..n]);
        if resp[0] != 0x04 || resp[1] != 0x02 {
            continue;
        }

        // Probe reply (04 80 4f): learn reflexive WAN address
        if resp[8] == 0x04 && resp[9] == 0x80 {
            if let Some(mine) = read_addr_rec(&resp[16..n]) {
                if mine.port() != RELAY_PORT {
                    reflexive = mine;
                }
            }
            continue;
        }

        // Direct printer rendezvous (02 06 12)
        if !relay_only && resp[8] == 0x02 && resp[9] == 0x06 && resp[10] == 0x12 {
            return Some(RendezvousOutcome {
                peer: src_v4,
                relay_tag: 0,
                punched: false,
            });
        }

        // Punch exchange with printer candidate (xx 04 33)
        if !relay_only
            && resp[9] == 0x04
            && resp[10] == 0x33
            && n >= 44
            && &resp[16..36] == uid_upper.as_bytes()
            && &resp[36..44] == session_token
        {
            if resp[8] == 0x01 {
                let _ = send_ctrl_0x33(sock, src_v4, uid_upper, session_token, 0x02);
                continue;
            }
            if resp[8] != 0x02 && resp[8] != 0x04 {
                continue;
            }
            if resp[8] == 0x02 {
                let _ = send_ctrl_0x33(sock, src_v4, uid_upper, session_token, 0x04);
                let _ = send_ctrl_0x33(sock, src_v4, uid_upper, session_token, 0x04);
            }
            return Some(RendezvousOutcome {
                peer: src_v4,
                relay_tag: 0,
                punched: true,
            });
        }

        // Server challenge (27 02 42) -> 04 08 24 candidate registration
        if resp[8] == 0x27 && resp[9] == 0x02 && resp[10] == 0x42 {
            if now.saturating_duration_since(last_challenge) >= Duration::from_millis(150) {
                last_challenge = now;
                for &srv in &servers {
                    send_rdv_punch(sock, srv, uid_upper, session_token, local_ep, reflexive);
                    send_stun_probe(sock, srv, &txn);
                    send_rdv_authkey(sock, srv, uid_upper, authkey);
                }
            }
            continue;
        }

        // Prepared session (15 02 42) -> 03 02 34 + 0a 02 24
        if resp[8] == 0x15 && resp[9] == 0x02 && resp[10] == 0x42 {
            if now.saturating_duration_since(last_session) >= Duration::from_millis(150) {
                last_session = now;
                for &srv in &servers {
                    send_rdv_random(sock, srv, uid_upper, local_ep, session_token, authkey);
                    send_rdv_token(sock, srv, uid_upper, session_token, authkey);
                }
            }
            continue;
        }

        // Candidate list from printer (01 03 43)
        if resp[8] == 0x01 && resp[9] == 0x03 && resp[10] == 0x43 {
            candidates = parse_candidates(&resp[..n]);
            if !relay_only {
                for _ in 0..3 {
                    for &c in &candidates {
                        send_punch_to_candidate(sock, c, uid_upper, session_token);
                    }
                }
            }
            for &srv in &servers {
                send_rdv_punch2(sock, srv, uid_upper, session_token);
                send_rdv_authkey(sock, srv, uid_upper, authkey);
            }
            continue;
        }

        // Pairing confirmed / relay ready (03 03 43)
        if resp[8] == 0x03 && resp[9] == 0x03 && resp[10] == 0x43 {
            let tag = if n >= 40 {
                u32::from_le_bytes([resp[36], resp[37], resp[38], resp[39]])
            } else {
                0
            };
            let _ = send_rdv_ack(sock, src_v4, uid_upper, session_token, tag);
            let _ = send_rdv_ack(sock, src_v4, uid_upper, session_token, tag);

            // Drain stray packets from other rendezvous servers
            let _ = sock.set_read_timeout(Some(Duration::from_millis(10)));
            let mut drain = [0u8; 1024];
            while sock.recv_from(&mut drain).is_ok() {}

            return Some(RendezvousOutcome {
                peer: src_v4,
                relay_tag: tag,
                punched: false,
            });
        }
    }
    None
}

fn recv_cancellable(
    sock: &UdpSocket,
    buf: &mut [u8],
    timeout: Duration,
    cancel_a: &AtomicBool,
    cancel_b: Option<&AtomicBool>,
) -> Option<(usize, SocketAddrV4)> {
    let deadline = Instant::now() + timeout;
    let _ = sock.set_read_timeout(Some(Duration::from_millis(50)));
    while !any_cancelled(cancel_a, cancel_b) && Instant::now() < deadline {
        if let Ok((n, SocketAddr::V4(v4))) = sock.recv_from(buf) {
            return Some((n, v4));
        }
    }
    None
}

/// JOIN regional IOTC masters (`:10240`), rendezvous through `:3478` servers,
/// punch P2P or fall back to relay.
#[allow(dead_code)]
pub fn iotc_relay_connect(
    uid_upper: &str,
    relay_id: &str,
    region: &str,
    authkey: &str,
    cancelled: &AtomicBool,
) -> Result<IotcConn, CameraError> {
    iotc_relay_connect_inner(uid_upper, relay_id, region, authkey, false, cancelled, None)
}

fn iotc_relay_connect_inner(
    uid_upper: &str,
    relay_id: &str,
    region: &str,
    authkey: &str,
    relay_only: bool,
    cancel_a: &AtomicBool,
    cancel_b: Option<&AtomicBool>,
) -> Result<IotcConn, CameraError> {
    if uid_upper.len() != UID_LEN {
        return Err(CameraError::Message(format!(
            "TUTK UID must be {UID_LEN} chars, got {}",
            uid_upper.len()
        )));
    }
    let mut hosts = Vec::new();
    let reg = region.trim().to_ascii_lowercase();
    if !reg.is_empty() {
        hosts.push(format!("{reg}-m1.iotcplatform.com"));
        hosts.push(format!("{reg}-m2.iotcplatform.com"));
    }
    hosts.push("m1.iotcplatform.com".to_string());
    hosts.push("m2.iotcplatform.com".to_string());
    hosts.push("m3.iotcplatform.com".to_string());

    let mut masters: Vec<SocketAddrV4> = Vec::new();
    for host in &hosts {
        if masters.len() >= 4 {
            break;
        }
        if let Ok(addrs) = (host.as_str(), MASTER_PORT).to_socket_addrs() {
            for addr in addrs {
                if let SocketAddr::V4(v4) = addr {
                    if !masters.contains(&v4) {
                        masters.push(v4);
                        if masters.len() >= 4 {
                            break;
                        }
                    }
                }
            }
        }
    }
    if masters.is_empty() {
        return Err(CameraError::Message(format!(
            "TUTK relay: no IPv4 master resolved for region {region}"
        )));
    }

    let sock = UdpSocket::bind("0.0.0.0:0")?;
    let mut session_token = [0u8; 8];
    rand::rngs::OsRng.fill_bytes(&mut session_token);

    let join = build_relay_join_packet(uid_upper, relay_id);
    let mut joined = 0usize;
    for &m in &masters {
        if sock.send_to(&join, m).is_ok() {
            joined += 1;
        }
    }
    if joined == 0 {
        return Err(CameraError::Message(
            "TUTK relay: failed to send master JOIN".into(),
        ));
    }

    let mut master_reply: Vec<u8> = Vec::new();
    let mut direct_peer: Option<SocketAddrV4> = None;
    let mut resp = [0u8; 256];

    // Wait up to 3s for the first master reply (08 10 83) or direct printer rendezvous (02 06 12).
    // Once a master reply arrives, allow only a brief 180ms window for a direct 02 06 12 before
    // entering :3478 rendezvous (avoiding the old 3-6s timeout stall).
    let first_deadline = Instant::now() + Duration::from_secs(3);
    let mut post_master_deadline: Option<Instant> = None;
    while !any_cancelled(cancel_a, cancel_b) {
        let now = Instant::now();
        let active_deadline = post_master_deadline.unwrap_or(first_deadline);
        if now >= active_deadline {
            break;
        }
        let remain = active_deadline.saturating_duration_since(now);
        let Some((n, src)) = recv_cancellable(&sock, &mut resp, remain, cancel_a, cancel_b) else {
            break;
        };
        if n < 16 {
            continue;
        }
        reverse_trans_code_partial(&mut resp[..n]);
        if resp[0] != 0x04 || resp[1] != 0x02 {
            continue;
        }
        if resp[8] == 0x08 && resp[9] == 0x10 && resp[10] == 0x83 {
            master_reply = resp[..n].to_vec();
            if relay_only {
                break;
            }
            if post_master_deadline.is_none() {
                post_master_deadline = Some(Instant::now() + Duration::from_millis(180));
            }
            continue;
        }
        if !relay_only && resp[8] == 0x02 && resp[9] == 0x06 && resp[10] == 0x12 {
            direct_peer = Some(src);
            break;
        }
    }

    let mut relay_tag = 0u32;
    let mut punched = false;
    let peer = if let Some(p) = direct_peer {
        p
    } else if !master_reply.is_empty() && !any_cancelled(cancel_a, cancel_b) {
        let outcome = offlan_rendezvous(
            &sock,
            &master_reply,
            uid_upper,
            authkey,
            &session_token,
            relay_only,
            cancel_a,
            cancel_b,
        )
        .ok_or_else(|| {
            if any_cancelled(cancel_a, cancel_b) {
                CameraError::Message("TUTK relay: cancelled".into())
            } else {
                CameraError::Message("TUTK relay: off-LAN rendezvous failed or timed out".into())
            }
        })?;
        relay_tag = outcome.relay_tag;
        punched = outcome.punched;
        outcome.peer
    } else if any_cancelled(cancel_a, cancel_b) {
        return Err(CameraError::Message("TUTK relay: cancelled".into()));
    } else {
        return Err(CameraError::Message(
            "TUTK relay: no master reply or rendezvous received".into(),
        ));
    };

    if !punched && peer.port() != RELAY_PORT {
        send_relay_knock(&sock, peer, uid_upper, &session_token, true)?;
    }

    let is_relay = peer.port() == RELAY_PORT;
    let dtls = DtlsSession {
        relay_tag,
        ..Default::default()
    };
    Ok(IotcConn {
        sock,
        peer,
        session_token,
        dtls,
        relay_tag,
        is_relay,
        is_lan: false,
        uid_upper: uid_upper.to_string(),
        relay_cookie: [0u8; 8],
        have_relay_cookie: false,
        last_alive: Instant::now(),
        closed: false,
    })
}

/// Race LAN broadcast search (250 ms head start) against master JOIN / rendezvous / relay,
/// preferring LAN if both succeed (matches OBN `TutkSession::Impl::open_path`).
#[allow(dead_code)]
pub fn iotc_open_path(
    uid_upper: &str,
    relay_id: &str,
    region: &str,
    authkey: &str,
    lan_hint: Option<Ipv4Addr>,
    cancelled: &Arc<AtomicBool>,
) -> Result<IotcConn, CameraError> {
    iotc_open_path_with_mode(
        uid_upper,
        relay_id,
        region,
        authkey,
        lan_hint,
        TutkPathMode::Auto,
        cancelled,
    )
}

/// Open an IOTC path honoring `mode` (`Auto` = LAN+Cloud race, `CloudOnly` = skip LAN `:32761`,
/// `RelayOnly` = force `:3478` relay server).
pub fn iotc_open_path_with_mode(
    uid_upper: &str,
    relay_id: &str,
    region: &str,
    authkey: &str,
    lan_hint: Option<Ipv4Addr>,
    mode: TutkPathMode,
    cancelled: &Arc<AtomicBool>,
) -> Result<IotcConn, CameraError> {
    if mode != TutkPathMode::Auto {
        let relay_only = mode == TutkPathMode::RelayOnly;
        return iotc_relay_connect_inner(
            uid_upper, relay_id, region, authkey, relay_only, cancelled, None,
        );
    }

    let lan_done = Arc::new(AtomicBool::new(false));
    let lan_stop = Arc::new(AtomicBool::new(false));
    let relay_stop = Arc::new(AtomicBool::new(false));

    let uid_lan = uid_upper.to_string();
    let ak_lan = authkey.to_string();
    let lan_done_t = Arc::clone(&lan_done);
    let lan_stop_t = Arc::clone(&lan_stop);
    let relay_stop_t = Arc::clone(&relay_stop);
    let cancel_t = Arc::clone(cancelled);

    let lan_handle = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_millis(1500);
        let res = loop {
            if cancel_t.load(Ordering::Relaxed) || lan_stop_t.load(Ordering::Relaxed) {
                break Err(CameraError::Message("TUTK LAN search cancelled".into()));
            }
            let remain = deadline.saturating_duration_since(Instant::now());
            if remain.is_zero() {
                break Err(CameraError::Message(
                    "TUTK LAN search timed out after 1500 ms".into(),
                ));
            }
            let slice = remain.min(Duration::from_millis(300));
            match iotc_lan_connect(&uid_lan, &ak_lan, slice, lan_hint, &lan_stop_t) {
                Ok(conn) => break Ok(conn),
                Err(_) if Instant::now() < deadline && !cancel_t.load(Ordering::Relaxed) => {
                    continue
                }
                Err(err) => break Err(err),
            }
        };
        if res.is_ok() {
            relay_stop_t.store(true, Ordering::Relaxed);
        }
        lan_done_t.store(true, Ordering::Release);
        res
    });

    let head_start = Instant::now() + Duration::from_millis(250);
    while !lan_done.load(Ordering::Acquire) && Instant::now() < head_start {
        if cancelled.load(Ordering::Relaxed) {
            lan_stop.store(true, Ordering::Relaxed);
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }

    let mut relay_res: Option<Result<IotcConn, CameraError>> = None;
    if !cancelled.load(Ordering::Relaxed) && !relay_stop.load(Ordering::Relaxed) {
        let r = iotc_relay_connect_inner(
            uid_upper,
            relay_id,
            region,
            authkey,
            false,
            cancelled,
            Some(&relay_stop),
        );
        if r.is_ok() {
            lan_stop.store(true, Ordering::Relaxed);
        }
        relay_res = Some(r);
    }

    let lan_res = lan_handle.join().unwrap_or_else(|_| {
        Err(CameraError::Message(
            "TUTK LAN search thread panicked".into(),
        ))
    });

    if let Ok(conn) = lan_res {
        if let Some(Ok(mut unused_relay)) = relay_res {
            unused_relay.close();
        }
        return Ok(conn);
    }
    if let Some(Ok(conn)) = relay_res {
        return Ok(conn);
    }
    let lan_err = lan_res.err().map(|e| e.to_string()).unwrap_or_default();
    let relay_err = relay_res
        .and_then(|r| r.err())
        .map(|e| e.to_string())
        .unwrap_or_default();
    Err(CameraError::Message(format!(
        "TUTK unreachable via LAN ({lan_err}) and relay ({relay_err})"
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lan_search_packet_layout_and_unscramble() {
        let uid = "01234567890ABCDEF012";
        let tok = [1, 2, 3, 4, 5, 6, 7, 8];
        let mut pkt = build_lan_search_packet(uid, &tok, "AUTH1234");
        assert_eq!(pkt.len(), 88);
        reverse_trans_code_partial(&mut pkt);
        assert_eq!(&pkt[0..4], &[0x04, 0x02, 0x1c, 0x02]);
        assert_eq!(u32::from_le_bytes([pkt[4], pkt[5], pkt[6], pkt[7]]), 72);
        assert_eq!(&pkt[8..11], &[0x01, 0x06, 0x21]);
        assert_eq!(&pkt[16..36], uid.as_bytes());
        assert_eq!(&pkt[52..56], &SDK_VERSION_LE);
        assert_eq!(&pkt[56..64], &tok);
        assert_eq!(pkt[64], 0x01);
        assert_eq!(&pkt[74..82], b"AUTH1234");
    }

    #[test]
    fn relay_join_packet_layout_and_unscramble() {
        let uid = "01234567890ABCDEF012";
        let mut pkt = build_relay_join_packet(uid, "RELAYID0123456789XYZ");
        assert_eq!(pkt.len(), 54);
        reverse_trans_code_partial(&mut pkt);
        assert_eq!(&pkt[0..4], &[0x04, 0x02, 0x1c, 0x02]);
        assert_eq!(pkt[4], 38);
        assert_eq!(&pkt[8..11], &[0x07, 0x10, 0x18]);
        assert_eq!(&pkt[16..36], uid.as_bytes());
        assert_eq!(&pkt[36..52], b"RELAYID012345678");
        assert_eq!(&pkt[52..54], &[0x06, 0x00]);
    }

    #[test]
    fn parse_master_reply_servers_reflexive_and_candidates() {
        let mut reply = vec![0u8; 64];
        // Server at [16]: 1.2.3.4:3478
        reply[16..24].copy_from_slice(&[0x02, 0x00, 0x0d, 0x96, 1, 2, 3, 4]);
        // Reflexive at [24]: 203.0.113.5:54321
        reply[24..32].copy_from_slice(&[0x02, 0x00, 0xd4, 0x31, 203, 0, 113, 5]);
        let servers = parse_rdv_servers(&reply);
        assert_eq!(
            servers,
            vec![SocketAddrV4::new(Ipv4Addr::new(1, 2, 3, 4), 3478)]
        );
        let refl = parse_reflexive(&reply).unwrap();
        assert_eq!(
            refl,
            SocketAddrV4::new(Ipv4Addr::new(203, 0, 113, 5), 54321)
        );

        let mut cand_pkt = vec![0u8; 68];
        // Candidate 0 at [36]: LAN 192.168.1.165:12345 (family 0x00)
        cand_pkt[36..44].copy_from_slice(&[0x00, 0x00, 0x30, 0x39, 192, 168, 1, 165]);
        // Candidate 1 at [52]: Public 198.51.100.7:12345 (family 0x02)
        cand_pkt[52..60].copy_from_slice(&[0x02, 0x00, 0x30, 0x39, 198, 51, 100, 7]);
        let cands = parse_candidates(&cand_pkt);
        assert_eq!(
            cands,
            vec![
                SocketAddrV4::new(Ipv4Addr::new(192, 168, 1, 165), 12345),
                SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 7), 12345),
            ]
        );
    }

    #[test]
    fn proc_net_route_extracts_on_link_subnet_broadcast() {
        let sample = "\
Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\t\tMTU\tWindow\tIRTT
wg0\t00000000\t00000000\t0001\t0\t0\t0\t00000000\t0\t0\t0
wlp9s0\t0001A8C0\t00000000\t0001\t0\t0\t600\t00FFFFFF\t0\t0\t0
lo\t0000007F\t00000000\t0001\t0\t0\t0\t000000FF\t0\t0\t0
";
        let bcasts = parse_proc_net_route_broadcasts(sample);
        assert_eq!(bcasts, vec![Ipv4Addr::new(192, 168, 1, 255)]);
    }

    #[test]
    fn dtls_datagram_scrambles_only_first_64_bytes() {
        let tok = [0xaa; 8];
        let payload = vec![0x55; 80];
        let mut pkt = build_dtls_datagram(false, 0, &tok, &payload, 42, 0).unwrap();
        assert_eq!(pkt.len(), 28 + 80);
        // Bytes past 64 are unscrambled on wire
        assert_eq!(&pkt[64..], &payload[64 - 28..]);
        descramble_rx(&mut pkt);
        assert_eq!(&pkt[0..4], &[0x04, 0x02, 0x1c, 0x0b]);
        assert_eq!(u16::from_le_bytes([pkt[6], pkt[7]]), 42);
        assert_eq!(&pkt[8..11], &[0x07, 0x04, 0x21]);
        assert_eq!(&pkt[20..28], &tok);
        assert_eq!(&pkt[28..], &payload[..]);
    }
}
