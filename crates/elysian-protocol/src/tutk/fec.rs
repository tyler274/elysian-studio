//! Systematic Vandermonde Reed–Solomon FEC over GF(2^8) (polynomial `0x11d`)
//! for the TUTK framed AV transport (clean-room port of OBN `Fec.cpp`).

use std::sync::OnceLock;

struct Gf {
    exp: [u8; 512],
    log: [usize; 256],
}

impl Gf {
    fn new() -> Self {
        let mut exp = [0u8; 512];
        let mut log = [0usize; 256];
        let mut x: usize = 1;
        for (i, slot) in exp.iter_mut().take(255).enumerate() {
            *slot = x as u8;
            log[x] = i;
            x <<= 1;
            if x & 0x100 != 0 {
                x ^= 0x11d;
            }
        }
        for i in 255..512 {
            exp[i] = exp[i - 255];
        }
        Self { exp, log }
    }

    #[inline]
    fn mul(&self, a: u8, b: u8) -> u8 {
        if a == 0 || b == 0 {
            0
        } else {
            self.exp[self.log[a as usize] + self.log[b as usize]]
        }
    }

    #[inline]
    fn inv(&self, a: u8) -> u8 {
        self.exp[255 - self.log[a as usize]]
    }

    #[inline]
    fn pow(&self, a: u8, n: usize) -> u8 {
        if n == 0 {
            1
        } else if a == 0 {
            0
        } else {
            self.exp[(self.log[a as usize] * n) % 255]
        }
    }
}

fn gf() -> &'static Gf {
    static GF: OnceLock<Gf> = OnceLock::new();
    GF.get_or_init(Gf::new)
}

fn invert(m: &mut [Vec<u8>]) -> bool {
    let g = gf();
    let n = m.len();
    let mut inv = vec![vec![0u8; n]; n];
    for (i, row) in inv.iter_mut().enumerate() {
        row[i] = 1;
    }

    for col in 0..n {
        let mut piv = col;
        while piv < n && m[piv][col] == 0 {
            piv += 1;
        }
        if piv == n {
            return false;
        }
        m.swap(piv, col);
        inv.swap(piv, col);

        let f = g.inv(m[col][col]);
        for j in 0..n {
            m[col][j] = g.mul(m[col][j], f);
            inv[col][j] = g.mul(inv[col][j], f);
        }
        for r in 0..n {
            if r == col || m[r][col] == 0 {
                continue;
            }
            let c = m[r][col];
            for j in 0..n {
                m[r][j] ^= g.mul(c, m[col][j]);
                inv[r][j] ^= g.mul(c, inv[col][j]);
            }
        }
    }
    m.clone_from_slice(&inv);
    true
}

fn generator_row(k: usize, row: usize) -> Vec<u8> {
    let mut out = vec![0u8; k];
    if row < k {
        out[row] = 1;
        return out;
    }
    let g = gf();
    let mut top = vec![vec![0u8; k]; k];
    for (r, trow) in top.iter_mut().enumerate() {
        for (c, cell) in trow.iter_mut().enumerate() {
            *cell = g.pow(r as u8, c);
        }
    }
    if !invert(&mut top) {
        return out;
    }
    for c in 0..k {
        let mut v = 0u8;
        for (j, trow) in top.iter().enumerate() {
            v ^= g.mul(g.pow(row as u8, j), trow[c]);
        }
        out[c] = v;
    }
    out
}

/// Parity block for row `row` (`>= k`) over `k` equally sized data blocks.
#[allow(dead_code)]
pub fn encode(data: &[Vec<u8>], row: usize) -> Vec<u8> {
    let g = gf();
    let k = data.len();
    if k == 0 {
        return Vec::new();
    }
    let coef = generator_row(k, row);
    let len = data[0].len();
    let mut out = vec![0u8; len];
    for (c, block) in data.iter().enumerate() {
        let factor = coef[c];
        if factor == 0 {
            continue;
        }
        for (o, &b) in out.iter_mut().zip(block.iter()) {
            *o ^= g.mul(factor, b);
        }
    }
    out
}

/// Recover missing data blocks (`0..k`) in `blocks` where present blocks have
/// length `len` and missing blocks are empty. Returns `false` if fewer than `k`
/// blocks are present or the matrix is singular.
pub fn recover(blocks: &mut [Vec<u8>], k: usize, len: usize) -> bool {
    let g = gf();
    if k == 0 || blocks.len() < k || k > 255 {
        return false;
    }
    let mut rows = Vec::with_capacity(k);
    for (i, b) in blocks.iter().enumerate() {
        if b.len() == len {
            rows.push(i);
            if rows.len() == k {
                break;
            }
        }
    }
    if rows.len() < k {
        return false;
    }

    let mut m: Vec<Vec<u8>> = rows.iter().map(|&r| generator_row(k, r)).collect();
    if !invert(&mut m) {
        return false;
    }

    let mut recovered_slots: Vec<(usize, Vec<u8>)> = Vec::new();
    for d in 0..k {
        if blocks[d].len() == len {
            continue;
        }
        let mut out = vec![0u8; len];
        for (j, &row_idx) in rows.iter().enumerate() {
            let c = m[d][j];
            if c == 0 {
                continue;
            }
            let src = &blocks[row_idx];
            for (o, &s) in out.iter_mut().zip(src.iter()) {
                *o ^= g.mul(c, s);
            }
        }
        recovered_slots.push((d, out));
    }
    for (d, buf) in recovered_slots {
        blocks[d] = buf;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_p2s_parity_row_k20() {
        // Observed on a P2S stream (k = 20, one parity packet), from OBN tutk_fec_test.cpp.
        const EXPECTED: [u8; 20] = [
            0x8f, 0xae, 0x5b, 0x70, 0xd0, 0xcd, 0x54, 0x43, 0x39, 0xa3, 0xc9, 0x58, 0x1b, 0xbb,
            0xb3, 0x18, 0x1b, 0x1c, 0x12, 0x14,
        ];
        let mut unit = vec![vec![0u8; 20]; 20];
        for (i, row) in unit.iter_mut().enumerate() {
            row[i] = 1;
        }
        let parity = encode(&unit, 20);
        assert_eq!(parity, EXPECTED);
    }

    fn run_recover(k: usize, m: usize, lost: &[usize]) {
        let len = 1044;
        let data: Vec<Vec<u8>> = (0..k)
            .map(|bi| {
                (0..len)
                    .map(|i| (((bi + 1) * 131 + i * 17 + k * 7 + m) & 0xff) as u8)
                    .collect()
            })
            .collect();
        let mut group = data.clone();
        for i in 0..m {
            group.push(encode(&data, k + i));
        }
        for &idx in lost {
            group[idx].clear();
        }
        assert!(recover(&mut group, k, len));
        for i in 0..k {
            assert_eq!(group[i], data[i], "block {i} mismatch");
        }
    }

    #[test]
    fn recovers_single_and_multi_packet_losses() {
        run_recover(20, 1, &[7]);
        run_recover(25, 1, &[0]);
        run_recover(25, 1, &[24]);
        run_recover(20, 1, &[]);
        run_recover(16, 2, &[3, 11]);
        run_recover(16, 3, &[0, 15, 16]);
    }

    #[test]
    fn fails_when_too_many_blocks_missing() {
        let data: Vec<Vec<u8>> = (0..10).map(|i| vec![(i * 19 + 3) as u8; 64]).collect();
        let mut group = data.clone();
        group.push(encode(&data, 10));
        group[2].clear();
        group[5].clear();
        assert!(!recover(&mut group, 10, 64));
    }
}
