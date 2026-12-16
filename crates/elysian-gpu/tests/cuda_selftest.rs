//! Launches the SIMT and Tile skeleton kernels on CUDA device 0.
//! Build/run: `scripts/cuda-env.sh cargo oxide test --device-codegen-crate
//! elysian_cuda_simt -- -p elysian-gpu --features cuda --test cuda_selftest`.
#![cfg(feature = "cuda")]

use elysian_cuda_simt::{edge_cross_x_cpu, Simt};
use elysian_gpu::cuda::{tile_count_crossing, tile_edge_cross_x};

/// 1000 is not a multiple of the Tile width (128) nor the SIMT block (256).
const N: usize = 1000;

fn z() -> Vec<f32> {
    (0..N).map(|i| i as f32).collect()
}

/// Edges with values chosen so `xa + t * (xb - xa)` rounds differently
/// when the multiply-add is fused.
fn edges() -> (Vec<u32>, Vec<u32>, Vec<f64>, Vec<f64>) {
    let m = N as u32 + 1;
    let a: Vec<u32> = (0..N as u32).collect();
    let b: Vec<u32> = (0..N as u32).map(|i| (i * 7 + 3) % m).collect();
    let xs: Vec<f64> = (0..m)
        .map(|i| (i as f64 * 0.1).sin() * 1e3 + 1.0 / 3.0)
        .collect();
    let zs: Vec<f64> = (0..m).map(|i| i as f64 * 0.137 + 0.01).collect();
    (a, b, xs, zs)
}

#[test]
fn simt_crosses_counts_like_cpu() {
    let simt = Simt::new(0).expect("cuda init + module load");
    assert_eq!(simt.count_crossing(&z(), 500.0).unwrap(), 500);
}

#[test]
fn tile_crosses_counts_like_cpu() {
    assert_eq!(tile_count_crossing(&z(), 500.0).unwrap(), 500);
}

#[test]
fn simt_and_tile_edge_cross_match_cpu_bits() {
    let (a, b, xs, zs) = edges();
    let cpu = edge_cross_x_cpu(&a, &b, &xs, &zs, 0.75, 42.5);
    let simt = Simt::new(0)
        .unwrap()
        .edge_cross_x(&a, &b, &xs, &zs, 0.75, 42.5)
        .unwrap();
    let tile = tile_edge_cross_x(&a, &b, &xs, &zs, 0.75, 42.5).unwrap();
    let diff = |g: &[i64]| g.iter().zip(&cpu).filter(|(g, c)| g != c).count();
    eprintln!(
        "bit mismatches vs CPU: simt={} tile={} of {N}",
        diff(&simt),
        diff(&tile)
    );
    assert_eq!(
        diff(&simt),
        0,
        "SIMT f64 differs from CPU (FMA contraction?)"
    );
    assert_eq!(
        diff(&tile),
        0,
        "Tile f64 differs from CPU (FMA contraction?)"
    );
}
