//! Pure safe Rust cryptographic primitives for TUTK DTLS 1.2 PSK.
//!
//! Uses existing crate dependencies (`sha2`, `aes_gcm::aes`, `rustls::crypto::ring::kx_group::X25519`)
//! plus RFC 8439 ChaCha20-Poly1305 and RFC 2104 HMAC / RFC 5246 TLS 1.2 PRF.

use aes_gcm::aes::cipher::{BlockDecrypt, BlockEncrypt, KeyInit};
use aes_gcm::aes::Aes256;
use sha2::{Digest, Sha256, Sha384};

use crate::camera::CameraError;

/// Derive the 32-byte TUTK DTLS PSK from the URL's `passwd` value:
/// `SHA-256(passwd)` zero-filled from the first `0x00` byte onward (the printer
/// firmware keeps the digest as a C string while still passing 32 bytes to PSK).
pub fn derive_psk(passwd: &str) -> [u8; 32] {
    let mut psk = sha256_digest(passwd.as_bytes());
    if let Some(pos) = psk.iter().position(|&b| b == 0) {
        psk[pos..].fill(0);
    }
    psk
}

/// Constant-time equality over equal-length slices.
pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Feed `Sha384` in 64-byte chunks (half a 128-byte SHA-512 block) so `sha2`'s
/// internal block buffer compresses one block at a time and avoids AVX2
/// multi-block `vmovdqa` alignment faults under custom linkers.
pub fn sha384_update(hasher: &mut Sha384, data: &[u8]) {
    for chunk in data.chunks(64) {
        hasher.update(chunk);
    }
}

pub fn sha384_digest(data: &[u8]) -> [u8; 48] {
    let mut h = Sha384::new();
    sha384_update(&mut h, data);
    let mut out = [0u8; 48];
    out.copy_from_slice(&h.finalize());
    out
}

pub fn sha256_update(hasher: &mut Sha256, data: &[u8]) {
    for chunk in data.chunks(32) {
        hasher.update(chunk);
    }
}

pub fn sha256_digest(data: &[u8]) -> [u8; 32] {
    let mut h = Sha256::new();
    sha256_update(&mut h, data);
    let mut out = [0u8; 32];
    out.copy_from_slice(&h.finalize());
    out
}

pub fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    const BLOCK: usize = 64;
    let mut k_pad = [0u8; BLOCK];
    if key.len() > BLOCK {
        k_pad[..32].copy_from_slice(&sha256_digest(key));
    } else {
        k_pad[..key.len()].copy_from_slice(key);
    }
    let mut i_pad = [0x36u8; BLOCK];
    let mut o_pad = [0x5cu8; BLOCK];
    for i in 0..BLOCK {
        i_pad[i] ^= k_pad[i];
        o_pad[i] ^= k_pad[i];
    }
    let mut inner = Sha256::new();
    sha256_update(&mut inner, &i_pad);
    sha256_update(&mut inner, data);
    let inner_hash = inner.finalize();

    let mut outer = Sha256::new();
    sha256_update(&mut outer, &o_pad);
    sha256_update(&mut outer, &inner_hash);
    let mut out = [0u8; 32];
    out.copy_from_slice(&outer.finalize());
    out
}

pub fn hmac_sha384(key: &[u8], data: &[u8]) -> [u8; 48] {
    const BLOCK: usize = 128;
    let mut k_pad = [0u8; BLOCK];
    if key.len() > BLOCK {
        k_pad[..48].copy_from_slice(&sha384_digest(key));
    } else {
        k_pad[..key.len()].copy_from_slice(key);
    }
    let mut i_pad = [0x36u8; BLOCK];
    let mut o_pad = [0x5cu8; BLOCK];
    for i in 0..BLOCK {
        i_pad[i] ^= k_pad[i];
        o_pad[i] ^= k_pad[i];
    }
    let mut inner = Sha384::new();
    sha384_update(&mut inner, &i_pad);
    sha384_update(&mut inner, data);
    let inner_hash = inner.finalize();

    let mut outer = Sha384::new();
    sha384_update(&mut outer, &o_pad);
    sha384_update(&mut outer, &inner_hash);
    let mut out = [0u8; 48];
    out.copy_from_slice(&outer.finalize());
    out
}

pub fn tls12_prf_sha256(secret: &[u8], label: &str, seed: &[u8], out_len: usize) -> Vec<u8> {
    let mut label_seed = Vec::with_capacity(label.len() + seed.len());
    label_seed.extend_from_slice(label.as_bytes());
    label_seed.extend_from_slice(seed);

    let mut a = hmac_sha256(secret, &label_seed);
    let mut out = Vec::with_capacity(out_len);
    while out.len() < out_len {
        let mut inp = Vec::with_capacity(32 + label_seed.len());
        inp.extend_from_slice(&a);
        inp.extend_from_slice(&label_seed);
        let block = hmac_sha256(secret, &inp);
        let take = (out_len - out.len()).min(block.len());
        out.extend_from_slice(&block[..take]);
        a = hmac_sha256(secret, &a);
    }
    out
}

pub fn tls12_prf_sha384(secret: &[u8], label: &str, seed: &[u8], out_len: usize) -> Vec<u8> {
    let mut label_seed = Vec::with_capacity(label.len() + seed.len());
    label_seed.extend_from_slice(label.as_bytes());
    label_seed.extend_from_slice(seed);

    let mut a = hmac_sha384(secret, &label_seed);
    let mut out = Vec::with_capacity(out_len);
    while out.len() < out_len {
        let mut inp = Vec::with_capacity(48 + label_seed.len());
        inp.extend_from_slice(&a);
        inp.extend_from_slice(&label_seed);
        let block = hmac_sha384(secret, &inp);
        let take = (out_len - out.len()).min(block.len());
        out.extend_from_slice(&block[..take]);
        a = hmac_sha384(secret, &a);
    }
    out
}

/// Ephemeral X25519 key exchange using `rustls`'s ring backend.
/// Returns `(client_pub_key, shared_secret)`.
pub fn x25519_exchange(server_pub: &[u8; 32]) -> Result<([u8; 32], [u8; 32]), CameraError> {
    let kx = rustls::crypto::ring::kx_group::X25519
        .start()
        .map_err(|e| CameraError::Message(format!("X25519 keygen: {e}")))?;
    let mut client_pub = [0u8; 32];
    if kx.pub_key().len() != 32 {
        return Err(CameraError::Message("unexpected X25519 pubkey size".into()));
    }
    client_pub.copy_from_slice(kx.pub_key());
    let shared = kx
        .complete(server_pub)
        .map_err(|e| CameraError::Message(format!("X25519 derive: {e}")))?;
    let bytes = shared.secret_bytes();
    if bytes.len() != 32 {
        return Err(CameraError::Message("unexpected X25519 secret size".into()));
    }
    let mut secret = [0u8; 32];
    secret.copy_from_slice(bytes);
    Ok((client_pub, secret))
}

/// AES-256-CBC encrypt (caller handles TLS padding; `plain.len()` must be a multiple of 16).
pub fn aes256_cbc_encrypt(
    key: &[u8; 32],
    iv: &[u8; 16],
    plain: &[u8],
) -> Result<Vec<u8>, CameraError> {
    if !plain.len().is_multiple_of(16) {
        return Err(CameraError::Message(
            "AES-CBC plaintext not block-aligned".into(),
        ));
    }
    let cipher = Aes256::new(key.into());
    let mut out = Vec::with_capacity(plain.len());
    let mut prev = *iv;
    for chunk in plain.as_chunks::<16>().0 {
        let mut block = [0u8; 16];
        for i in 0..16 {
            block[i] = chunk[i] ^ prev[i];
        }
        let mut g = aes_gcm::aes::Block::from(block);
        cipher.encrypt_block(&mut g);
        prev.copy_from_slice(&g);
        out.extend_from_slice(&g);
    }
    Ok(out)
}

/// AES-256-CBC decrypt (no unpadding; `ciphertext.len()` must be a multiple of 16).
pub fn aes256_cbc_decrypt(
    key: &[u8; 32],
    iv: &[u8; 16],
    ciphertext: &[u8],
) -> Result<Vec<u8>, CameraError> {
    if !ciphertext.len().is_multiple_of(16) {
        return Err(CameraError::Message(
            "AES-CBC ciphertext not block-aligned".into(),
        ));
    }
    let cipher = Aes256::new(key.into());
    let mut out = Vec::with_capacity(ciphertext.len());
    let mut prev = *iv;
    for chunk in ciphertext.as_chunks::<16>().0 {
        let mut g = aes_gcm::aes::Block::clone_from_slice(chunk);
        cipher.decrypt_block(&mut g);
        for i in 0..16 {
            out.push(g[i] ^ prev[i]);
        }
        prev.copy_from_slice(chunk);
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// RFC 8439 ChaCha20-Poly1305 AEAD (for cipher suite 0xCCAC)
// ---------------------------------------------------------------------------

#[inline]
fn quarter_round(s: &mut [u32; 16], a: usize, b: usize, c: usize, d: usize) {
    s[a] = s[a].wrapping_add(s[b]);
    s[d] = (s[d] ^ s[a]).rotate_left(16);
    s[c] = s[c].wrapping_add(s[d]);
    s[b] = (s[b] ^ s[c]).rotate_left(12);
    s[a] = s[a].wrapping_add(s[b]);
    s[d] = (s[d] ^ s[a]).rotate_left(8);
    s[c] = s[c].wrapping_add(s[d]);
    s[b] = (s[b] ^ s[c]).rotate_left(7);
}

fn chacha20_block(key: &[u8; 32], counter: u32, nonce: &[u8; 12]) -> [u8; 64] {
    let mut init = [0u32; 16];
    init[0] = 0x6170_7865;
    init[1] = 0x3320_646e;
    init[2] = 0x7962_2d32;
    init[3] = 0x6b20_6574;
    for i in 0..8 {
        init[4 + i] =
            u32::from_le_bytes([key[i * 4], key[i * 4 + 1], key[i * 4 + 2], key[i * 4 + 3]]);
    }
    init[12] = counter;
    init[13] = u32::from_le_bytes([nonce[0], nonce[1], nonce[2], nonce[3]]);
    init[14] = u32::from_le_bytes([nonce[4], nonce[5], nonce[6], nonce[7]]);
    init[15] = u32::from_le_bytes([nonce[8], nonce[9], nonce[10], nonce[11]]);

    let mut state = init;
    for _ in 0..10 {
        quarter_round(&mut state, 0, 4, 8, 12);
        quarter_round(&mut state, 1, 5, 9, 13);
        quarter_round(&mut state, 2, 6, 10, 14);
        quarter_round(&mut state, 3, 7, 11, 15);
        quarter_round(&mut state, 0, 5, 10, 15);
        quarter_round(&mut state, 1, 6, 11, 12);
        quarter_round(&mut state, 2, 7, 8, 13);
        quarter_round(&mut state, 3, 4, 9, 14);
    }

    let mut out = [0u8; 64];
    for i in 0..16 {
        let w = state[i].wrapping_add(init[i]).to_le_bytes();
        out[i * 4..i * 4 + 4].copy_from_slice(&w);
    }
    out
}

fn chacha20_xor(key: &[u8; 32], mut counter: u32, nonce: &[u8; 12], data: &mut [u8]) {
    for chunk in data.chunks_mut(64) {
        let ks = chacha20_block(key, counter, nonce);
        counter = counter.wrapping_add(1);
        for (b, &k) in chunk.iter_mut().zip(ks.iter()) {
            *b ^= k;
        }
    }
}

/// Poly1305 MAC (RFC 8439 §2.5) using 26-bit limbs (Donna-style, overflow-free in `u64`).
fn poly1305_mac(key: &[u8; 32], msg: &[u8]) -> [u8; 16] {
    let t0 = u32::from_le_bytes([key[0], key[1], key[2], key[3]]) & 0x0fff_ffff;
    let t1 = u32::from_le_bytes([key[4], key[5], key[6], key[7]]) & 0x0fff_fffc;
    let t2 = u32::from_le_bytes([key[8], key[9], key[10], key[11]]) & 0x0fff_fffc;
    let t3 = u32::from_le_bytes([key[12], key[13], key[14], key[15]]) & 0x0fff_fffc;

    let r0 = (t0 & 0x03ff_ffff) as u64;
    let r1 = (((t0 >> 26) | (t1 << 6)) & 0x03ff_ffff) as u64;
    let r2 = (((t1 >> 20) | (t2 << 12)) & 0x03ff_ffff) as u64;
    let r3 = (((t2 >> 14) | (t3 << 18)) & 0x03ff_ffff) as u64;
    let r4 = (t3 >> 8) as u64;

    let s1 = r1 * 5;
    let s2 = r2 * 5;
    let s3 = r3 * 5;
    let s4 = r4 * 5;

    let (mut h0, mut h1, mut h2, mut h3, mut h4) = (0u64, 0u64, 0u64, 0u64, 0u64);

    for chunk in msg.chunks(16) {
        let mut block = [0u8; 17];
        block[..chunk.len()].copy_from_slice(chunk);
        block[chunk.len()] = 1;

        let b0 = u32::from_le_bytes([block[0], block[1], block[2], block[3]]) as u64;
        let b1 = u32::from_le_bytes([block[4], block[5], block[6], block[7]]) as u64;
        let b2 = u32::from_le_bytes([block[8], block[9], block[10], block[11]]) as u64;
        let b3 = u32::from_le_bytes([block[12], block[13], block[14], block[15]]) as u64;
        let hibit = (block[16] as u64) << 24;

        h0 += b0 & 0x03ff_ffff;
        h1 += ((b0 >> 26) | (b1 << 6)) & 0x03ff_ffff;
        h2 += ((b1 >> 20) | (b2 << 12)) & 0x03ff_ffff;
        h3 += ((b2 >> 14) | (b3 << 18)) & 0x03ff_ffff;
        h4 += (b3 >> 8) | hibit;

        let d0 = h0 * r0 + h1 * s4 + h2 * s3 + h3 * s2 + h4 * s1;
        let d1 = h0 * r1 + h1 * r0 + h2 * s4 + h3 * s3 + h4 * s2;
        let d2 = h0 * r2 + h1 * r1 + h2 * r0 + h3 * s4 + h4 * s3;
        let d3 = h0 * r3 + h1 * r2 + h2 * r1 + h3 * r0 + h4 * s4;
        let d4 = h0 * r4 + h1 * r3 + h2 * r2 + h3 * r1 + h4 * r0;

        let mut c = d0 >> 26;
        h0 = d0 & 0x03ff_ffff;
        let d1 = d1 + c;
        c = d1 >> 26;
        h1 = d1 & 0x03ff_ffff;
        let d2 = d2 + c;
        c = d2 >> 26;
        h2 = d2 & 0x03ff_ffff;
        let d3 = d3 + c;
        c = d3 >> 26;
        h3 = d3 & 0x03ff_ffff;
        let d4 = d4 + c;
        c = d4 >> 26;
        h4 = d4 & 0x03ff_ffff;
        h0 += c * 5;
        c = h0 >> 26;
        h0 &= 0x03ff_ffff;
        h1 += c;
    }

    // Final carry propagation and conditional reduction mod (2^130 - 5).
    let mut c = h1 >> 26;
    h1 &= 0x03ff_ffff;
    h2 += c;
    c = h2 >> 26;
    h2 &= 0x03ff_ffff;
    h3 += c;
    c = h3 >> 26;
    h3 &= 0x03ff_ffff;
    h4 += c;
    c = h4 >> 26;
    h4 &= 0x03ff_ffff;
    h0 += c * 5;
    c = h0 >> 26;
    h0 &= 0x03ff_ffff;
    h1 += c;

    // Compute h + 5 - 2^130
    let mut g0 = h0.wrapping_add(5);
    c = g0 >> 26;
    g0 &= 0x03ff_ffff;
    let mut g1 = h1.wrapping_add(c);
    c = g1 >> 26;
    g1 &= 0x03ff_ffff;
    let mut g2 = h2.wrapping_add(c);
    c = g2 >> 26;
    g2 &= 0x03ff_ffff;
    let mut g3 = h3.wrapping_add(c);
    c = g3 >> 26;
    g3 &= 0x03ff_ffff;
    let g4 = h4.wrapping_add(c).wrapping_sub(1 << 26);

    let mask = (g4 >> 63).wrapping_sub(1);
    let nmask = !mask;
    h0 = (h0 & nmask) | (g0 & mask);
    h1 = (h1 & nmask) | (g1 & mask);
    h2 = (h2 & nmask) | (g2 & mask);
    h3 = (h3 & nmask) | (g3 & mask);
    h4 = (h4 & nmask) | (g4 & mask);

    // Pack into 128-bit integer and add s = key[16..32].
    let f0 = (h0 | (h1 << 26)) & 0xffff_ffff;
    let f1 = ((h1 >> 6) | (h2 << 20)) & 0xffff_ffff;
    let f2 = ((h2 >> 12) | (h3 << 14)) & 0xffff_ffff;
    let f3 = ((h3 >> 18) | (h4 << 8)) & 0xffff_ffff;

    let pad0 = u32::from_le_bytes([key[16], key[17], key[18], key[19]]) as u64;
    let pad1 = u32::from_le_bytes([key[20], key[21], key[22], key[23]]) as u64;
    let pad2 = u32::from_le_bytes([key[24], key[25], key[26], key[27]]) as u64;
    let pad3 = u32::from_le_bytes([key[28], key[29], key[30], key[31]]) as u64;

    let w0 = f0 + pad0;
    let w1 = f1 + pad1 + (w0 >> 32);
    let w2 = f2 + pad2 + (w1 >> 32);
    let w3 = f3 + pad3 + (w2 >> 32);

    let mut tag = [0u8; 16];
    tag[0..4].copy_from_slice(&(w0 as u32).to_le_bytes());
    tag[4..8].copy_from_slice(&(w1 as u32).to_le_bytes());
    tag[8..12].copy_from_slice(&(w2 as u32).to_le_bytes());
    tag[12..16].copy_from_slice(&(w3 as u32).to_le_bytes());
    tag
}

fn poly1305_aead_tag(otk: &[u8; 32], aad: &[u8], ciphertext: &[u8]) -> [u8; 16] {
    let aad_pad = (16 - (aad.len() % 16)) % 16;
    let ct_pad = (16 - (ciphertext.len() % 16)) % 16;
    let mut mac_data = Vec::with_capacity(aad.len() + aad_pad + ciphertext.len() + ct_pad + 16);
    mac_data.extend_from_slice(aad);
    mac_data.resize(mac_data.len() + aad_pad, 0);
    mac_data.extend_from_slice(ciphertext);
    mac_data.resize(mac_data.len() + ct_pad, 0);
    mac_data.extend_from_slice(&(aad.len() as u64).to_le_bytes());
    mac_data.extend_from_slice(&(ciphertext.len() as u64).to_le_bytes());
    poly1305_mac(otk, &mac_data)
}

/// RFC 8439 ChaCha20-Poly1305 seal: returns `ciphertext || tag[16]`.
pub fn chacha20_poly1305_seal(
    key: &[u8; 32],
    nonce: &[u8; 12],
    aad: &[u8],
    plaintext: &[u8],
) -> Vec<u8> {
    let otk_block = chacha20_block(key, 0, nonce);
    let mut otk = [0u8; 32];
    otk.copy_from_slice(&otk_block[..32]);

    let mut out = Vec::with_capacity(plaintext.len() + 16);
    out.extend_from_slice(plaintext);
    chacha20_xor(key, 1, nonce, &mut out);
    let tag = poly1305_aead_tag(&otk, aad, &out);
    out.extend_from_slice(&tag);
    out
}

/// RFC 8439 ChaCha20-Poly1305 open: `sealed` is `ciphertext || tag[16]`.
pub fn chacha20_poly1305_open(
    key: &[u8; 32],
    nonce: &[u8; 12],
    aad: &[u8],
    sealed: &[u8],
) -> Option<Vec<u8>> {
    if sealed.len() < 16 {
        return None;
    }
    let (ciphertext, tag) = sealed.split_at(sealed.len() - 16);
    let otk_block = chacha20_block(key, 0, nonce);
    let mut otk = [0u8; 32];
    otk.copy_from_slice(&otk_block[..32]);

    let expected = poly1305_aead_tag(&otk, aad, ciphertext);
    if !ct_eq(&expected, tag) {
        return None;
    }
    let mut plain = ciphertext.to_vec();
    chacha20_xor(key, 1, nonce, &mut plain);
    Some(plain)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn derive_psk_zero_truncates_from_first_nul_byte() {
        // Find a password whose SHA-256 contains a 0x00 byte so we exercise truncation.
        let mut hit = None;
        for i in 0..10_000u32 {
            let candidate = format!("pw{i}");
            let raw = Sha256::digest(candidate.as_bytes());
            if let Some(pos) = raw.iter().position(|&b| b == 0) {
                if pos > 0 && pos < 31 {
                    hit = Some((candidate, raw, pos));
                    break;
                }
            }
        }
        let (pw, raw, pos) = hit.expect("should find a SHA-256 containing 0x00");
        let psk = derive_psk(&pw);
        assert_eq!(&psk[..pos], &raw[..pos]);
        assert!(psk[pos..].iter().all(|&b| b == 0));

        // Also check a password whose SHA-256 has no 0x00 byte stays intact.
        let mut no_nul = None;
        for i in 0..100u32 {
            let candidate = format!("clean{i}");
            let raw = Sha256::digest(candidate.as_bytes());
            if !raw.contains(&0) {
                no_nul = Some((candidate, raw));
                break;
            }
        }
        let (pw2, raw2) = no_nul.unwrap();
        assert_eq!(&derive_psk(&pw2)[..], &raw2[..]);
    }

    #[test]
    fn hmac_sha256_matches_rfc4231_tc2() {
        let mac = hmac_sha256(b"Jefe", b"what do ya want for nothing?");
        let expected: [u8; 32] = [
            0x5b, 0xdc, 0xc1, 0x46, 0xbf, 0x60, 0x75, 0x4e, 0x6a, 0x04, 0x24, 0x26, 0x08, 0x95,
            0x75, 0xc7, 0x5a, 0x00, 0x3f, 0x08, 0x9d, 0x27, 0x39, 0x83, 0x9d, 0xec, 0x58, 0xb9,
            0x64, 0xec, 0x38, 0x43,
        ];
        assert_eq!(mac, expected);
    }

    #[test]
    fn hmac_sha384_matches_rfc4231_tc2() {
        let mac = hmac_sha384(b"Jefe", b"what do ya want for nothing?");
        let expected: [u8; 48] = [
            0xaf, 0x45, 0xd2, 0xe3, 0x76, 0x48, 0x40, 0x31, 0x61, 0x7f, 0x78, 0xd2, 0xb5, 0x8a,
            0x6b, 0x1b, 0x9c, 0x7e, 0xf4, 0x64, 0xf5, 0xa0, 0x1b, 0x47, 0xe4, 0x2e, 0xc3, 0x73,
            0x63, 0x22, 0x44, 0x5e, 0x8e, 0x22, 0x40, 0xca, 0x5e, 0x69, 0xe2, 0xc7, 0x8b, 0x32,
            0x39, 0xec, 0xfa, 0xb2, 0x16, 0x49,
        ];
        assert_eq!(mac, expected);
    }

    #[test]
    fn chacha20_poly1305_matches_rfc8439_section_2_8_2() {
        let key: [u8; 32] = [
            0x80, 0x81, 0x82, 0x83, 0x84, 0x85, 0x86, 0x87, 0x88, 0x89, 0x8a, 0x8b, 0x8c, 0x8d,
            0x8e, 0x8f, 0x90, 0x91, 0x92, 0x93, 0x94, 0x95, 0x96, 0x97, 0x98, 0x99, 0x9a, 0x9b,
            0x9c, 0x9d, 0x9e, 0x9f,
        ];
        let nonce: [u8; 12] = [
            0x07, 0x00, 0x00, 0x00, 0x40, 0x41, 0x42, 0x43, 0x44, 0x45, 0x46, 0x47,
        ];
        let aad: [u8; 12] = [
            0x50, 0x51, 0x52, 0x53, 0xc0, 0xc1, 0xc2, 0xc3, 0xc4, 0xc5, 0xc6, 0xc7,
        ];
        let pt = b"Ladies and Gentlemen of the class of '99: If I could offer you only one tip for the future, sunscreen would be it.";

        let expected_ct: [u8; 114] = [
            0xd3, 0x1a, 0x8d, 0x34, 0x64, 0x8e, 0x60, 0xdb, 0x7b, 0x86, 0xaf, 0xbc, 0x53, 0xef,
            0x7e, 0xc2, 0xa4, 0xad, 0xed, 0x51, 0x29, 0x6e, 0x08, 0xfe, 0xa9, 0xe2, 0xb5, 0xa7,
            0x36, 0xee, 0x62, 0xd6, 0x3d, 0xbe, 0xa4, 0x5e, 0x8c, 0xa9, 0x67, 0x12, 0x82, 0xfa,
            0xfb, 0x69, 0xda, 0x92, 0x72, 0x8b, 0x1a, 0x71, 0xde, 0x0a, 0x9e, 0x06, 0x0b, 0x29,
            0x05, 0xd6, 0xa5, 0xb6, 0x7e, 0xcd, 0x3b, 0x36, 0x92, 0xdd, 0xbd, 0x7f, 0x2d, 0x77,
            0x8b, 0x8c, 0x98, 0x03, 0xae, 0xe3, 0x28, 0x09, 0x1b, 0x58, 0xfa, 0xb3, 0x24, 0xe4,
            0xfa, 0xd6, 0x75, 0x94, 0x55, 0x85, 0x80, 0x8b, 0x48, 0x31, 0xd7, 0xbc, 0x3f, 0xf4,
            0xde, 0xf0, 0x8e, 0x4b, 0x7a, 0x9d, 0xe5, 0x76, 0xd2, 0x65, 0x86, 0xce, 0xc6, 0x4b,
            0x61, 0x16,
        ];
        let expected_tag: [u8; 16] = [
            0x1a, 0xe1, 0x0b, 0x59, 0x4f, 0x09, 0xe2, 0x6a, 0x7e, 0x90, 0x2e, 0xcb, 0xd0, 0x60,
            0x06, 0x91,
        ];

        let sealed = chacha20_poly1305_seal(&key, &nonce, &aad, pt);
        assert_eq!(&sealed[..pt.len()], &expected_ct[..]);
        assert_eq!(&sealed[pt.len()..], &expected_tag[..]);

        let opened = chacha20_poly1305_open(&key, &nonce, &aad, &sealed).unwrap();
        assert_eq!(opened, pt);

        // Tampering tag must fail authentication
        let mut bad = sealed.clone();
        bad[pt.len()] ^= 1;
        assert!(chacha20_poly1305_open(&key, &nonce, &aad, &bad).is_none());
    }

    #[test]
    fn aes256_cbc_roundtrip() {
        let key = [0x42u8; 32];
        let iv = [0x11u8; 16];
        let pt = [0xab_u8; 48];
        let ct = aes256_cbc_encrypt(&key, &iv, &pt).unwrap();
        assert_ne!(ct, pt);
        let dec = aes256_cbc_decrypt(&key, &iv, &ct).unwrap();
        assert_eq!(dec, pt);
    }

    #[test]
    fn x25519_exchange_succeeds_with_ring() {
        let peer = rustls::crypto::ring::kx_group::X25519.start().unwrap();
        let peer_pub: [u8; 32] = peer.pub_key().try_into().unwrap();
        let (cli_pub, cli_shared) = x25519_exchange(&peer_pub).unwrap();
        let peer_shared = peer.complete(&cli_pub).unwrap();
        assert_eq!(&cli_shared[..], peer_shared.secret_bytes());
    }
}
