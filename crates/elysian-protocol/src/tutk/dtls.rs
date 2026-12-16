//! DTLS 1.2 PSK handshake and record protection for TUTK IOTC sessions.
//!
//! Clean-room port of OBN `IotcClient.cpp` DTLS-PSK layer:
//! - Cipher suites `0xC038` (`TLS_ECDHE_PSK_WITH_AES_256_CBC_SHA384` + EtM RFC 7366)
//!   and `0xCCAC` (`TLS_ECDHE_PSK_WITH_CHACHA20_POLY1305_SHA256`, RFC 7905).
//! - Extended Master Secret (RFC 7627) + X25519 ephemeral key exchange.
//! - PSK identity `"AUTHPWD_<account>"`, PSK = zero-truncated `SHA-256(passwd)`.

use rand::RngCore;

use crate::camera::CameraError;

use super::crypto::{
    aes256_cbc_decrypt, aes256_cbc_encrypt, chacha20_poly1305_open, chacha20_poly1305_seal, ct_eq,
    derive_psk, hmac_sha384, sha256_digest, sha384_digest, tls12_prf_sha256, tls12_prf_sha384,
    x25519_exchange,
};

pub const SUITE_AES256_CBC_SHA384: u16 = 0xC038;
pub const SUITE_CHACHA20_POLY1305: u16 = 0xCCAC;
pub const MAX_RECORD_PLAINTEXT: usize = 16384;

pub const CONTENT_CHANGE_CIPHER_SPEC: u8 = 0x14;
pub const CONTENT_ALERT: u8 = 0x15;
pub const CONTENT_HANDSHAKE: u8 = 0x16;
pub const CONTENT_APP_DATA: u8 = 0x17;

const CIPHER_SUITES: [u8; 6] = [
    0xC0, 0x38, // TLS_ECDHE_PSK_WITH_AES_256_CBC_SHA384
    0xCC, 0xAC, // TLS_ECDHE_PSK_WITH_CHACHA20_POLY1305_SHA256
    0x00, 0xFF, // TLS_EMPTY_RENEGOTIATION_INFO_SCSV
];

const CLIENT_HELLO_EXTENSIONS: [u8; 84] = [
    0x00, 0x52, // extensions length (82)
    0x00, 0x0b, 0x00, 0x04, 0x03, 0x00, 0x01, 0x02, // ec_point_formats
    0x00, 0x0a, 0x00, 0x0c, 0x00, 0x0a, // supported_groups:
    0x00, 0x1d, 0x00, 0x17, 0x00, 0x1e, // x25519, secp256r1, x448,
    0x00, 0x19, 0x00, 0x18, // secp521r1, secp384r1
    0x00, 0x23, 0x00, 0x00, // session_ticket
    0x00, 0x16, 0x00, 0x00, // encrypt_then_mac
    0x00, 0x17, 0x00, 0x00, // extended_master_secret
    0x00, 0x0d, 0x00, 0x2a, 0x00, 0x28, // signature_algorithms
    0x04, 0x03, 0x05, 0x03, 0x06, 0x03, 0x08, 0x07, 0x08, 0x08, 0x08, 0x09, 0x08, 0x0a, 0x08, 0x0b,
    0x08, 0x04, 0x08, 0x05, 0x08, 0x06, 0x04, 0x01, 0x05, 0x01, 0x06, 0x01, 0x03, 0x03, 0x03, 0x01,
    0x03, 0x02, 0x04, 0x02, 0x05, 0x02, 0x06, 0x02,
];

#[derive(Debug, Clone)]
pub struct DtlsSession {
    pub client_random: [u8; 32],
    pub server_random: [u8; 32],
    pub master_secret: [u8; 48],
    pub client_write_key: [u8; 32],
    pub server_write_key: [u8; 32],
    pub client_write_iv: [u8; 16],
    pub server_write_iv: [u8; 16],
    pub client_write_mac_key: [u8; 48],
    pub server_write_mac_key: [u8; 48],
    pub cipher_suite: u16,
    pub use_ems: bool,
    pub use_etm: bool,
    pub epoch: u16,
    pub tx_seq: u64,
    pub rx_seq: u64,
    pub handshake_complete: bool,
    #[allow(dead_code)]
    pub relay_tag: u32,
    pub pkt_seq: u16,
}

impl Default for DtlsSession {
    fn default() -> Self {
        Self {
            client_random: [0u8; 32],
            server_random: [0u8; 32],
            master_secret: [0u8; 48],
            client_write_key: [0u8; 32],
            server_write_key: [0u8; 32],
            client_write_iv: [0u8; 16],
            server_write_iv: [0u8; 16],
            client_write_mac_key: [0u8; 48],
            server_write_mac_key: [0u8; 48],
            cipher_suite: 0,
            use_ems: false,
            use_etm: false,
            epoch: 0,
            tx_seq: 0,
            rx_seq: 0,
            handshake_complete: false,
            relay_tag: 0,
            pkt_seq: 0,
        }
    }
}

/// Build the 12-byte RFC 7905 DTLS ChaCha20-Poly1305 nonce:
/// `iv XOR (0x00[4] || epoch[2 BE] || seq[6 BE])`.
pub fn build_relay_nonce(iv: &[u8; 12], epoch: u16, seq: u64) -> [u8; 12] {
    let mut nonce = *iv;
    nonce[4] ^= (epoch >> 8) as u8;
    nonce[5] ^= epoch as u8;
    for i in 0..6 {
        nonce[6 + i] ^= (seq >> (40 - 8 * i)) as u8;
    }
    nonce
}

pub fn build_dtls_record_hdr(content_type: u8, epoch: u16, seq: u64, length: u16) -> [u8; 13] {
    [
        content_type,
        0xfe,
        0xfd,
        (epoch >> 8) as u8,
        epoch as u8,
        (seq >> 40) as u8,
        (seq >> 32) as u8,
        (seq >> 24) as u8,
        (seq >> 16) as u8,
        (seq >> 8) as u8,
        seq as u8,
        (length >> 8) as u8,
        length as u8,
    ]
}

pub fn build_dtls_hs_hdr(hs_type: u8, body_len: u32, msg_seq: u16) -> [u8; 12] {
    [
        hs_type,
        (body_len >> 16) as u8,
        (body_len >> 8) as u8,
        body_len as u8,
        (msg_seq >> 8) as u8,
        msg_seq as u8,
        0,
        0,
        0,
        (body_len >> 16) as u8,
        (body_len >> 8) as u8,
        body_len as u8,
    ]
}

pub fn build_additional_data(content_type: u8, epoch: u16, seq: u64, length: u16) -> [u8; 13] {
    [
        (epoch >> 8) as u8,
        epoch as u8,
        (seq >> 40) as u8,
        (seq >> 32) as u8,
        (seq >> 24) as u8,
        (seq >> 16) as u8,
        (seq >> 8) as u8,
        seq as u8,
        content_type,
        0xfe,
        0xfd,
        (length >> 8) as u8,
        length as u8,
    ]
}

fn read_be16(p: &[u8]) -> u16 {
    u16::from_be_bytes([p[0], p[1]])
}

fn read_be48(p: &[u8]) -> u64 {
    ((p[0] as u64) << 40)
        | ((p[1] as u64) << 32)
        | ((p[2] as u64) << 24)
        | ((p[3] as u64) << 16)
        | ((p[4] as u64) << 8)
        | (p[5] as u64)
}

pub fn alert_name(desc: u8) -> &'static str {
    match desc {
        10 => "unexpected_message",
        20 => "bad_record_mac",
        40 => "handshake_failure",
        47 => "illegal_parameter",
        70 => "protocol_version",
        _ => "other",
    }
}

impl DtlsSession {
    pub fn suite_prf(&self, secret: &[u8], label: &str, seed: &[u8], out_len: usize) -> Vec<u8> {
        if self.cipher_suite == SUITE_AES256_CBC_SHA384 {
            tls12_prf_sha384(secret, label, seed, out_len)
        } else {
            tls12_prf_sha256(secret, label, seed, out_len)
        }
    }

    pub fn transcript_hash(&self, transcript: &[u8]) -> Vec<u8> {
        if self.cipher_suite == SUITE_AES256_CBC_SHA384 {
            sha384_digest(transcript).to_vec()
        } else {
            sha256_digest(transcript).to_vec()
        }
    }

    /// Build ClientHello DTLS 1.2 record (record version 0xFEFF per RFC 6347 §4.2.1)
    /// and append its handshake message to `transcript`.
    pub fn build_client_hello(&self, transcript: &mut Vec<u8>) -> Vec<u8> {
        let mut body = Vec::with_capacity(140);
        body.extend_from_slice(&[0xfe, 0xfd]); // DTLS 1.2
        body.extend_from_slice(&self.client_random);
        body.push(0x00); // session_id len
        body.push(0x00); // cookie len
        body.push(0x00);
        body.push(CIPHER_SUITES.len() as u8);
        body.extend_from_slice(&CIPHER_SUITES);
        body.extend_from_slice(&[0x01, 0x00]); // null compression
        body.extend_from_slice(&CLIENT_HELLO_EXTENSIONS);

        let hs_hdr = build_dtls_hs_hdr(0x01, body.len() as u32, 0);
        let mut rec_hdr = build_dtls_record_hdr(CONTENT_HANDSHAKE, 0, 0, (12 + body.len()) as u16);
        rec_hdr[2] = 0xff; // DTLS 1.0 record version for ClientHello

        transcript.extend_from_slice(&hs_hdr);
        transcript.extend_from_slice(&body);

        let mut rec = Vec::with_capacity(13 + 12 + body.len());
        rec.extend_from_slice(&rec_hdr);
        rec.extend_from_slice(&hs_hdr);
        rec.extend_from_slice(&body);
        rec
    }

    /// Parse the server's `ServerHello + ServerKeyExchange + ServerHelloDone` flight.
    /// Returns the server's 32-byte X25519 public key.
    pub fn parse_server_hello_flight(
        &mut self,
        raw: &[u8],
        transcript: &mut Vec<u8>,
    ) -> Result<[u8; 32], CameraError> {
        if raw.len() >= 15 && raw[0] == CONTENT_ALERT {
            return Err(CameraError::Message(format!(
                "TUTK DTLS server alert level={} desc={} ({})",
                raw[13],
                raw[14],
                alert_name(raw[14])
            )));
        }
        if raw.len() < 13 + 12 + 2 + 32 + 1 || raw[0] != CONTENT_HANDSHAKE || raw[13] != 0x02 {
            return Err(CameraError::Message(format!(
                "TUTK DTLS expected ServerHello, got record 0x{:02x} ({} bytes)",
                raw.first().copied().unwrap_or(0),
                raw.len()
            )));
        }

        self.cipher_suite = 0;
        self.use_ems = false;
        self.use_etm = false;
        let mut server_pub = [0u8; 32];
        let mut have_key = false;

        let mut pos = 0usize;
        while pos + 13 + 12 <= raw.len() {
            let rec = &raw[pos..];
            let rlen = read_be16(&rec[11..13]) as usize;
            if pos + 13 + rlen > raw.len() {
                break;
            }
            pos += 13 + rlen;
            if rec[0] != CONTENT_HANDSHAKE || rlen < 12 {
                continue;
            }
            let hs = &rec[13..13 + rlen];
            let htype = hs[0];
            let hlen = ((hs[1] as usize) << 16) | ((hs[2] as usize) << 8) | (hs[3] as usize);
            if 12 + hlen > rlen {
                continue;
            }
            let body = &hs[12..12 + hlen];

            if htype == 0x0e {
                const SERVER_HELLO_DONE: [u8; 12] = [
                    0x0e, 0x00, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
                ];
                transcript.extend_from_slice(&SERVER_HELLO_DONE);
                continue;
            }
            transcript.extend_from_slice(&hs[..12 + hlen]);

            if htype == 0x02 {
                if hlen < 2 + 32 + 1 {
                    return Err(CameraError::Message(
                        "TUTK DTLS truncated ServerHello".into(),
                    ));
                }
                self.server_random.copy_from_slice(&body[2..34]);
                let sid_len = body[34] as usize;
                let mut off = 2 + 32 + 1 + sid_len;
                if off + 3 > hlen {
                    return Err(CameraError::Message(
                        "TUTK DTLS ServerHello missing cipher suite".into(),
                    ));
                }
                self.cipher_suite = read_be16(&body[off..off + 2]);
                off += 3;
                if off + 2 <= hlen {
                    let ext_len = read_be16(&body[off..off + 2]) as usize;
                    let e_end = hlen.min(off + 2 + ext_len);
                    let mut e = off + 2;
                    while e + 4 <= e_end {
                        let etype = read_be16(&body[e..e + 2]);
                        let elen = read_be16(&body[e + 2..e + 4]) as usize;
                        if etype == 0x0016 {
                            self.use_etm = true;
                        } else if etype == 0x0017 {
                            self.use_ems = true;
                        }
                        e += 4 + elen;
                    }
                }
            } else if htype == 0x0c
                && hlen >= 38
                && body[0] == 0
                && body[1] == 0
                && body[2] == 0x03
                && read_be16(&body[3..5]) == 0x001d
                && body[5] == 32
            {
                server_pub.copy_from_slice(&body[6..38]);
                have_key = true;
            }
        }

        if self.cipher_suite != SUITE_AES256_CBC_SHA384
            && self.cipher_suite != SUITE_CHACHA20_POLY1305
        {
            return Err(CameraError::Message(format!(
                "TUTK DTLS unsupported cipher suite 0x{:04x}",
                self.cipher_suite
            )));
        }
        if !have_key {
            return Err(CameraError::Message(
                "TUTK DTLS missing X25519 ServerKeyExchange".into(),
            ));
        }
        Ok(server_pub)
    }

    /// Derive master secret (Extended Master Secret when negotiated) and traffic key block.
    pub fn derive_session_keys(&mut self, premaster: &[u8], transcript: &[u8]) {
        let ms = if self.use_ems {
            let hash = self.transcript_hash(transcript);
            self.suite_prf(premaster, "extended master secret", &hash, 48)
        } else {
            let mut seed = [0u8; 64];
            seed[..32].copy_from_slice(&self.client_random);
            seed[32..64].copy_from_slice(&self.server_random);
            self.suite_prf(premaster, "master secret", &seed, 48)
        };
        self.master_secret.copy_from_slice(&ms);

        let mut seed = [0u8; 64];
        seed[..32].copy_from_slice(&self.server_random);
        seed[32..64].copy_from_slice(&self.client_random);

        if self.cipher_suite == SUITE_AES256_CBC_SHA384 {
            let kb = self.suite_prf(&self.master_secret, "key expansion", &seed, 192);
            self.client_write_mac_key.copy_from_slice(&kb[0..48]);
            self.server_write_mac_key.copy_from_slice(&kb[48..96]);
            self.client_write_key.copy_from_slice(&kb[96..128]);
            self.server_write_key.copy_from_slice(&kb[128..160]);
            self.client_write_iv.copy_from_slice(&kb[160..176]);
            self.server_write_iv.copy_from_slice(&kb[176..192]);
        } else {
            let kb = self.suite_prf(&self.master_secret, "key expansion", &seed, 88);
            self.client_write_key.copy_from_slice(&kb[0..32]);
            self.server_write_key.copy_from_slice(&kb[32..64]);
            self.client_write_iv[..12].copy_from_slice(&kb[64..76]);
            self.server_write_iv[..12].copy_from_slice(&kb[76..88]);
        }
    }

    pub fn finished_verify_data(&self, transcript: &[u8], label: &str) -> [u8; 12] {
        let hash = self.transcript_hash(transcript);
        let vd = self.suite_prf(&self.master_secret, label, &hash, 12);
        let mut out = [0u8; 12];
        out.copy_from_slice(&vd);
        out
    }

    /// Build Flight 2 (`ClientKeyExchange` + `ChangeCipherSpec` + encrypted `Finished`)
    /// from the server's X25519 key, updating `self` keys/epoch/seq and `transcript`.
    pub fn build_client_flight2(
        &mut self,
        server_pub: &[u8; 32],
        passwd: &str,
        account: &str,
        transcript: &mut Vec<u8>,
    ) -> Result<Vec<u8>, CameraError> {
        let (client_pub, ecdh) = x25519_exchange(server_pub)?;
        let psk = derive_psk(passwd);

        // RFC 5489 ECDHE-PSK premaster: len(ecdh) || ecdh || len(psk) || psk
        let mut premaster = [0u8; 2 + 32 + 2 + 32];
        premaster[0] = 0x00;
        premaster[1] = 0x20;
        premaster[2..34].copy_from_slice(&ecdh);
        premaster[34] = 0x00;
        premaster[35] = 0x20;
        premaster[36..68].copy_from_slice(&psk);

        let identity = format!("AUTHPWD_{account}");
        let mut cke = Vec::with_capacity(2 + identity.len() + 1 + 32);
        cke.extend_from_slice(&(identity.len() as u16).to_be_bytes());
        cke.extend_from_slice(identity.as_bytes());
        cke.push(32);
        cke.extend_from_slice(&client_pub);

        let cke_hs = build_dtls_hs_hdr(0x10, cke.len() as u32, 1);
        let cke_rec = build_dtls_record_hdr(CONTENT_HANDSHAKE, 0, 1, (12 + cke.len()) as u16);
        transcript.extend_from_slice(&cke_hs);
        transcript.extend_from_slice(&cke);

        self.derive_session_keys(&premaster, transcript);

        let mut ccs = [0u8; 14];
        ccs[..13].copy_from_slice(&build_dtls_record_hdr(CONTENT_CHANGE_CIPHER_SPEC, 0, 2, 1));
        ccs[13] = 0x01;

        let mut fin = [0u8; 24];
        fin[..12].copy_from_slice(&build_dtls_hs_hdr(0x14, 12, 2));
        fin[12..24].copy_from_slice(&self.finished_verify_data(transcript, "client finished"));
        transcript.extend_from_slice(&fin);

        self.epoch = 1;
        self.tx_seq = 0;
        let fin_rec = self.encrypt_record(CONTENT_HANDSHAKE, &fin)?;

        let mut flight2 = Vec::with_capacity(13 + 12 + cke.len() + ccs.len() + fin_rec.len());
        flight2.extend_from_slice(&cke_rec);
        flight2.extend_from_slice(&cke_hs);
        flight2.extend_from_slice(&cke);
        flight2.extend_from_slice(&ccs);
        flight2.extend_from_slice(&fin_rec);
        Ok(flight2)
    }

    pub fn encrypt_record(
        &mut self,
        content_type: u8,
        plain: &[u8],
    ) -> Result<Vec<u8>, CameraError> {
        if plain.len() > MAX_RECORD_PLAINTEXT {
            return Err(CameraError::Message("TUTK DTLS plaintext too large".into()));
        }
        let rec = if self.cipher_suite == SUITE_AES256_CBC_SHA384 {
            encrypt_record_cbc_etm(
                &self.client_write_key,
                &self.client_write_mac_key,
                content_type,
                self.epoch,
                self.tx_seq,
                plain,
            )?
        } else {
            let mut iv = [0u8; 12];
            iv.copy_from_slice(&self.client_write_iv[..12]);
            encrypt_record_chacha(
                &self.client_write_key,
                &iv,
                content_type,
                self.epoch,
                self.tx_seq,
                plain,
            )
        };
        self.tx_seq += 1;
        Ok(rec)
    }

    pub fn decrypt_record(&self, dtls_rec: &[u8]) -> Result<Vec<u8>, CameraError> {
        if dtls_rec.len() < 13 {
            return Err(CameraError::Message("TUTK DTLS short record".into()));
        }
        let rec_hdr = &dtls_rec[..13];
        let payload = &dtls_rec[13..];
        if self.cipher_suite == SUITE_AES256_CBC_SHA384 {
            decrypt_record_cbc_etm(
                &self.server_write_key,
                &self.server_write_mac_key,
                rec_hdr,
                payload,
            )
        } else {
            let mut iv = [0u8; 12];
            iv.copy_from_slice(&self.server_write_iv[..12]);
            decrypt_record_chacha(&self.server_write_key, &iv, rec_hdr, payload)
        }
    }

    pub fn verify_server_finished(
        &self,
        decrypted_fin: &[u8],
        transcript: &[u8],
    ) -> Result<(), CameraError> {
        if decrypted_fin.len() < 24 {
            return Err(CameraError::Message(format!(
                "TUTK DTLS short server Finished ({})",
                decrypted_fin.len()
            )));
        }
        let expected = self.finished_verify_data(transcript, "server finished");
        if !ct_eq(&decrypted_fin[12..24], &expected) {
            return Err(CameraError::Message(
                "TUTK DTLS server Finished verification failed".into(),
            ));
        }
        Ok(())
    }
}

fn etm_mac(mac_key: &[u8; 48], ad: &[u8; 13], fragment: &[u8]) -> [u8; 48] {
    let mut inp = Vec::with_capacity(13 + fragment.len());
    inp.extend_from_slice(ad);
    inp.extend_from_slice(fragment);
    hmac_sha384(mac_key, &inp)
}

fn encrypt_record_cbc_etm(
    key: &[u8; 32],
    mac_key: &[u8; 48],
    content_type: u8,
    epoch: u16,
    seq: u64,
    plain: &[u8],
) -> Result<Vec<u8>, CameraError> {
    let pad_len = 16 - (plain.len() % 16);
    let mut iv = [0u8; 16];
    rand::rngs::OsRng.fill_bytes(&mut iv);

    let mut padded = Vec::with_capacity(plain.len() + pad_len);
    padded.extend_from_slice(plain);
    padded.resize(padded.len() + pad_len, (pad_len - 1) as u8);

    let ct = aes256_cbc_encrypt(key, &iv, &padded)?;
    let mut fragment = Vec::with_capacity(16 + ct.len());
    fragment.extend_from_slice(&iv);
    fragment.extend_from_slice(&ct);

    let ad = build_additional_data(content_type, epoch, seq, fragment.len() as u16);
    let mac = etm_mac(mac_key, &ad, &fragment);

    let rec_hdr = build_dtls_record_hdr(content_type, epoch, seq, (fragment.len() + 48) as u16);
    let mut out = Vec::with_capacity(13 + fragment.len() + 48);
    out.extend_from_slice(&rec_hdr);
    out.extend_from_slice(&fragment);
    out.extend_from_slice(&mac);
    Ok(out)
}

fn decrypt_record_cbc_etm(
    key: &[u8; 32],
    mac_key: &[u8; 48],
    rec_hdr: &[u8],
    payload: &[u8],
) -> Result<Vec<u8>, CameraError> {
    let epoch = read_be16(&rec_hdr[3..5]);
    let seq = read_be48(&rec_hdr[5..11]);
    let wire_len = read_be16(&rec_hdr[11..13]) as usize;
    if payload.len() < wire_len || wire_len < 16 + 16 + 48 {
        return Err(CameraError::Message("TUTK DTLS CBC short payload".into()));
    }
    let frag_len = wire_len - 48;
    let cipher_len = frag_len - 16;
    if !cipher_len.is_multiple_of(16) {
        return Err(CameraError::Message(
            "TUTK DTLS CBC unaligned ciphertext".into(),
        ));
    }
    let fragment = &payload[..frag_len];
    let rx_mac = &payload[frag_len..wire_len];
    let ad = build_additional_data(rec_hdr[0], epoch, seq, frag_len as u16);
    let expected = etm_mac(mac_key, &ad, fragment);
    if !ct_eq(&expected, rx_mac) {
        return Err(CameraError::Message("TUTK DTLS bad record MAC".into()));
    }
    let mut iv = [0u8; 16];
    iv.copy_from_slice(&fragment[..16]);
    let dec = aes256_cbc_decrypt(key, &iv, &fragment[16..])?;
    let pad_val = *dec
        .last()
        .ok_or_else(|| CameraError::Message("empty CBC".into()))?;
    let pad_count = pad_val as usize + 1;
    if pad_count > dec.len() {
        return Err(CameraError::Message("TUTK DTLS invalid CBC padding".into()));
    }
    for &b in &dec[dec.len() - pad_count..] {
        if b != pad_val {
            return Err(CameraError::Message("TUTK DTLS bad CBC padding".into()));
        }
    }
    Ok(dec[..dec.len() - pad_count].to_vec())
}

fn encrypt_record_chacha(
    key: &[u8; 32],
    iv: &[u8; 12],
    content_type: u8,
    epoch: u16,
    seq: u64,
    plain: &[u8],
) -> Vec<u8> {
    let nonce = build_relay_nonce(iv, epoch, seq);
    let ad = build_additional_data(content_type, epoch, seq, plain.len() as u16);
    let sealed = chacha20_poly1305_seal(key, &nonce, &ad, plain);
    let rec_hdr = build_dtls_record_hdr(content_type, epoch, seq, sealed.len() as u16);
    let mut out = Vec::with_capacity(13 + sealed.len());
    out.extend_from_slice(&rec_hdr);
    out.extend_from_slice(&sealed);
    out
}

fn decrypt_record_chacha(
    key: &[u8; 32],
    iv: &[u8; 12],
    rec_hdr: &[u8],
    payload: &[u8],
) -> Result<Vec<u8>, CameraError> {
    let epoch = read_be16(&rec_hdr[3..5]);
    let seq = read_be48(&rec_hdr[5..11]);
    let sealed_len = read_be16(&rec_hdr[11..13]) as usize;
    if payload.len() < sealed_len || sealed_len < 16 {
        return Err(CameraError::Message("TUTK DTLS AEAD short payload".into()));
    }
    let plain_len = sealed_len - 16;
    let nonce = build_relay_nonce(iv, epoch, seq);
    let ad = build_additional_data(rec_hdr[0], epoch, seq, plain_len as u16);
    chacha20_poly1305_open(key, &nonce, &ad, &payload[..sealed_len])
        .ok_or_else(|| CameraError::Message("TUTK DTLS AEAD authentication failed".into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relay_nonce_xor_layout() {
        let iv = [
            0x10, 0x20, 0x30, 0x40, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08,
        ];
        let nonce = build_relay_nonce(&iv, 0x0001, 0x0000_0000_0005);
        assert_eq!(&nonce[..4], &iv[..4]);
        assert_eq!(nonce[4], 0x01);
        assert_eq!(nonce[5], 0x02 ^ 0x01);
        assert_eq!(nonce[11], 0x08 ^ 0x05);
    }

    #[test]
    fn dtls_cbc_etm_and_chacha_record_roundtrip() {
        for suite in [SUITE_AES256_CBC_SHA384, SUITE_CHACHA20_POLY1305] {
            let mut client = DtlsSession {
                cipher_suite: suite,
                use_ems: true,
                use_etm: suite == SUITE_AES256_CBC_SHA384,
                client_random: [0x11; 32],
                server_random: [0x22; 32],
                ..Default::default()
            };
            client.derive_session_keys(&[0x55; 68], b"transcript-bytes");
            client.epoch = 1;
            client.tx_seq = 7;

            // Mirror keys so client decrypts what it encrypted (swapping client/server keys)
            let mut server = client.clone();
            server.server_write_key = client.client_write_key;
            server.server_write_iv = client.client_write_iv;
            server.server_write_mac_key = client.client_write_mac_key;

            let msg = b"hello TUTK AV payload";
            let rec = client.encrypt_record(CONTENT_APP_DATA, msg).unwrap();
            assert_eq!(client.tx_seq, 8);
            let dec = server.decrypt_record(&rec).unwrap();
            assert_eq!(dec, msg);

            // Corrupting a byte must fail MAC/AEAD
            let mut bad = rec.clone();
            let last = bad.len() - 1;
            bad[last] ^= 0x80;
            assert!(server.decrypt_record(&bad).is_err());
        }
    }

    #[test]
    fn client_hello_and_server_hello_flight_parse() {
        let mut ds = DtlsSession {
            client_random: [0xaa; 32],
            ..Default::default()
        };
        let mut transcript = Vec::new();
        let ch = ds.build_client_hello(&mut transcript);
        assert_eq!(ch[0], CONTENT_HANDSHAKE);
        assert_eq!(ch[1], 0xfe);
        assert_eq!(ch[2], 0xff); // DTLS 1.0 record version
        assert_eq!(ch[13], 0x01); // ClientHello
        assert_eq!(transcript.len(), ch.len() - 13);

        // Construct synthetic ServerHello + ServerKeyExchange + ServerHelloDone
        let mut sh_body = Vec::new();
        sh_body.extend_from_slice(&[0xfe, 0xfd]); // DTLS 1.2
        sh_body.extend_from_slice(&[0xbb; 32]); // server_random
        sh_body.push(0); // session_id
        sh_body.extend_from_slice(&SUITE_AES256_CBC_SHA384.to_be_bytes());
        sh_body.push(0); // compression
                         // Extensions: EtM (0x0016) + EMS (0x0017)
        sh_body.extend_from_slice(&8u16.to_be_bytes());
        sh_body.extend_from_slice(&[0x00, 0x16, 0x00, 0x00, 0x00, 0x17, 0x00, 0x00]);
        let sh_hs = build_dtls_hs_hdr(0x02, sh_body.len() as u32, 0);
        let sh_rec = build_dtls_record_hdr(CONTENT_HANDSHAKE, 0, 0, (12 + sh_body.len()) as u16);

        let srv_kx = rustls::crypto::ring::kx_group::X25519.start().unwrap();
        let srv_pub: [u8; 32] = srv_kx.pub_key().try_into().unwrap();
        let mut ske_body = Vec::new();
        ske_body.extend_from_slice(&[0x00, 0x00, 0x03, 0x00, 0x1d, 32]);
        ske_body.extend_from_slice(&srv_pub);
        let ske_hs = build_dtls_hs_hdr(0x0c, ske_body.len() as u32, 1);
        let ske_rec = build_dtls_record_hdr(CONTENT_HANDSHAKE, 0, 1, (12 + ske_body.len()) as u16);

        let shd_hs = build_dtls_hs_hdr(0x0e, 0, 2);
        let shd_rec = build_dtls_record_hdr(CONTENT_HANDSHAKE, 0, 2, 12);

        let mut flight = Vec::new();
        flight.extend_from_slice(&sh_rec);
        flight.extend_from_slice(&sh_hs);
        flight.extend_from_slice(&sh_body);
        flight.extend_from_slice(&ske_rec);
        flight.extend_from_slice(&ske_hs);
        flight.extend_from_slice(&ske_body);
        flight.extend_from_slice(&shd_rec);
        flight.extend_from_slice(&shd_hs);

        let parsed_pub = ds
            .parse_server_hello_flight(&flight, &mut transcript)
            .unwrap();
        assert_eq!(parsed_pub, srv_pub);
        assert_eq!(ds.cipher_suite, SUITE_AES256_CBC_SHA384);
        assert!(ds.use_ems);
        assert!(ds.use_etm);

        let flight2 = ds
            .build_client_flight2(&parsed_pub, "secret123", "admin", &mut transcript)
            .unwrap();
        assert!(!flight2.is_empty());
        assert_eq!(ds.epoch, 1);
        assert_eq!(ds.tx_seq, 1);
        let _ = srv_kx;
    }
}
