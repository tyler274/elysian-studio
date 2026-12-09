//! TUTK `TransCodePartial` datagram obfuscation (clean-room port of OBN `IotcClient.cpp`).
//!
//! Control packets (`header[3] == 0x02`) are scrambled whole; data packets
//! (`header[3] == 0x0b`, carrying DTLS) are scrambled only in their first 64 bytes.

pub const DATA_SCRAMBLE_LEN: usize = 64;

const TRANS_KEY: [u8; 16] = *b"Charlie is the d";
const ROT: [u32; 4] = [1, 5, 9, 13];
const TAIL_PERM8: [usize; 8] = [7, 4, 3, 2, 1, 6, 5, 0];

fn encode_block(inp: &[u8; 16]) -> [u8; 16] {
    let mut dw = [0u32; 4];
    for i in 0..4 {
        let raw = u32::from_le_bytes([
            inp[i * 4],
            inp[i * 4 + 1],
            inp[i * 4 + 2],
            inp[i * 4 + 3],
        ]);
        let key = u32::from_le_bytes([
            TRANS_KEY[i * 4],
            TRANS_KEY[i * 4 + 1],
            TRANS_KEY[i * 4 + 2],
            TRANS_KEY[i * 4 + 3],
        ]);
        dw[i] = raw.rotate_right(ROT[i]) ^ key;
    }

    let mut t = [0u8; 16];
    for j in 0..4 {
        let bytes = dw[j].to_le_bytes();
        t[j * 4..j * 4 + 4].copy_from_slice(&bytes);
    }

    let o0 = u32::from_be_bytes([t[15], t[8], t[9], t[11]]).rotate_right(3);
    let o1 = u32::from_be_bytes([t[14], t[12], t[10], t[13]]).rotate_right(7);
    let o2 = u32::from_be_bytes([t[0], t[5], t[1], t[2]]).rotate_right(11);
    let o3 = u32::from_be_bytes([t[3], t[7], t[4], t[6]]).rotate_right(15);

    let mut out = [0u8; 16];
    out[0..4].copy_from_slice(&o0.to_le_bytes());
    out[4..8].copy_from_slice(&o1.to_le_bytes());
    out[8..12].copy_from_slice(&o2.to_le_bytes());
    out[12..16].copy_from_slice(&o3.to_le_bytes());
    out
}

fn decode_block(inp: &[u8; 16]) -> [u8; 16] {
    let o0 = u32::from_le_bytes([inp[0], inp[1], inp[2], inp[3]]).rotate_left(3);
    let o1 = u32::from_le_bytes([inp[4], inp[5], inp[6], inp[7]]).rotate_left(7);
    let o2 = u32::from_le_bytes([inp[8], inp[9], inp[10], inp[11]]).rotate_left(11);
    let o3 = u32::from_le_bytes([inp[12], inp[13], inp[14], inp[15]]).rotate_left(15);

    let mut t = [0u8; 16];
    t[0] = (o2 >> 24) as u8;
    t[1] = (o2 >> 8) as u8;
    t[2] = o2 as u8;
    t[3] = (o3 >> 24) as u8;
    t[4] = (o3 >> 8) as u8;
    t[5] = (o2 >> 16) as u8;
    t[6] = o3 as u8;
    t[7] = (o3 >> 16) as u8;
    t[8] = (o0 >> 16) as u8;
    t[9] = (o0 >> 8) as u8;
    t[10] = (o1 >> 8) as u8;
    t[11] = o0 as u8;
    t[12] = (o1 >> 16) as u8;
    t[13] = o1 as u8;
    t[14] = (o1 >> 24) as u8;
    t[15] = (o0 >> 24) as u8;

    let mut out = [0u8; 16];
    for i in 0..4 {
        let dw = u32::from_le_bytes([t[i * 4], t[i * 4 + 1], t[i * 4 + 2], t[i * 4 + 3]]);
        let key = u32::from_le_bytes([
            TRANS_KEY[i * 4],
            TRANS_KEY[i * 4 + 1],
            TRANS_KEY[i * 4 + 2],
            TRANS_KEY[i * 4 + 3],
        ]);
        let raw = (dw ^ key).rotate_left(ROT[i]);
        out[i * 4..i * 4 + 4].copy_from_slice(&raw.to_le_bytes());
    }
    out
}

/// Scramble `data` in place with TUTK's `TransCodePartial`.
pub fn trans_code_partial(data: &mut [u8]) {
    let full = (data.len() / 16) * 16;
    for chunk in data[..full].chunks_exact_mut(16) {
        let block: [u8; 16] = chunk.try_into().unwrap();
        chunk.copy_from_slice(&encode_block(&block));
    }
    let rem = data.len() - full;
    if rem == 8 {
        let mut tail = [0u8; 8];
        for (k, &p) in TAIL_PERM8.iter().enumerate() {
            tail[k] = data[full + p] ^ TRANS_KEY[p];
        }
        data[full..].copy_from_slice(&tail);
    } else {
        for (i, b) in data[full..].iter_mut().enumerate() {
            *b ^= TRANS_KEY[(full + i) % 16];
        }
    }
}

/// Unscramble `data` in place (exact inverse of [`trans_code_partial`]).
pub fn reverse_trans_code_partial(data: &mut [u8]) {
    let full = (data.len() / 16) * 16;
    for chunk in data[..full].chunks_exact_mut(16) {
        let block: [u8; 16] = chunk.try_into().unwrap();
        chunk.copy_from_slice(&decode_block(&block));
    }
    let rem = data.len() - full;
    if rem == 8 {
        let mut tail = [0u8; 8];
        for (k, &p) in TAIL_PERM8.iter().enumerate() {
            tail[p] = data[full + k] ^ TRANS_KEY[p];
        }
        data[full..].copy_from_slice(&tail);
    } else {
        for (i, b) in data[full..].iter_mut().enumerate() {
            *b ^= TRANS_KEY[(full + i) % 16];
        }
    }
}

/// Descramble a received IOTC datagram: header first (16 bytes), then either
/// up to 64 bytes for DTLS data packets (`data[3] == 0x0b`) or the full packet.
pub fn descramble_rx(data: &mut [u8]) {
    if data.len() < 16 {
        reverse_trans_code_partial(data);
        return;
    }
    reverse_trans_code_partial(&mut data[..16]);
    let end = if data[3] == 0x0b {
        data.len().min(DATA_SCRAMBLE_LEN)
    } else {
        data.len()
    };
    reverse_trans_code_partial(&mut data[16..end]);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_across_lengths_including_8_byte_tail() {
        for len in [0usize, 1, 7, 8, 15, 16, 24, 32, 44, 52, 54, 64, 88, 100, 200] {
            let orig: Vec<u8> = (0..len).map(|i| ((i * 37 + 13) & 0xff) as u8).collect();
            let mut buf = orig.clone();
            trans_code_partial(&mut buf);
            if len > 0 {
                assert_ne!(buf, orig, "len={len} should be obfuscated");
            }
            reverse_trans_code_partial(&mut buf);
            assert_eq!(buf, orig, "roundtrip failed for len={len}");
        }
    }

    #[test]
    fn known_vector_zero_block_and_iotc_header() {
        // Verify deterministic output on a canonical 16-byte IOTC header + 8-byte tail (24B alive)
        let mut pkt = [0u8; 24];
        pkt[0] = 0x04;
        pkt[1] = 0x02;
        pkt[2] = 0x1c;
        pkt[3] = 0x0a;
        pkt[4] = 0x08;
        pkt[8] = 0x27;
        pkt[9] = 0x04;
        pkt[10] = 0x21;
        pkt[16..24].copy_from_slice(&[0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88]);
        let orig = pkt;

        trans_code_partial(&mut pkt);
        // Check tail permutation directly:
        // tail[0] = orig[16+7] ^ key[7] = 0x88 ^ b' ' (0x20) = 0xa8
        // tail[7] = orig[16+0] ^ key[0] = 0x11 ^ b'C' (0x43) = 0x52
        assert_eq!(pkt[16], 0x88 ^ b' ');
        assert_eq!(pkt[23], 0x11 ^ b'C');

        reverse_trans_code_partial(&mut pkt);
        assert_eq!(pkt, orig);
    }

    #[test]
    fn descramble_rx_only_unscrambles_64_bytes_for_dtls_data() {
        let mut pkt = vec![0xaa; 100];
        pkt[0] = 0x04;
        pkt[1] = 0x02;
        pkt[2] = 0x1c;
        pkt[3] = 0x0b; // DTLS data
        let orig = pkt.clone();

        trans_code_partial(&mut pkt[..DATA_SCRAMBLE_LEN]);
        // Tail beyond 64 bytes untouched on wire
        assert_eq!(&pkt[64..], &orig[64..]);

        descramble_rx(&mut pkt);
        assert_eq!(pkt, orig);
    }
}
