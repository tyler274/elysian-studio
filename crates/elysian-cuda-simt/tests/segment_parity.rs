//! The kernel's per-candidate math, run on the host, against the CPU slicer.
//! The device runs the same source; `elysian-gpu/tests/cuda_simt_parity.rs`
//! checks it there.

use elysian_cuda_simt::segment::{round, triangle_plane_segment};
use glam::Vec3;

fn want(a: Vec3, b: Vec3, c: Vec3, z: f32) -> [i64; 5] {
    match elysian_slicer::triangle_plane_segment(a, b, c, z) {
        Some((p, q)) => [p.x, p.y, q.x, q.y, 1],
        None => [0; 5],
    }
}

fn check(a: Vec3, b: Vec3, c: Vec3, z: f32) {
    let got = triangle_plane_segment(a.to_array(), b.to_array(), c.to_array(), z);
    assert_eq!(got, want(a, b, c, z), "tri {a} {b} {c} z={z}");
}

#[test]
fn coplanar_and_vertex_cases_match_cpu() {
    let o = Vec3::ZERO;
    let x = Vec3::new(10.0, 0.0, 0.0);
    let y = Vec3::new(0.0, 10.0, 0.0);
    let top = Vec3::new(3.3, 3.1, 7.7);
    // Whole triangle in the plane: six hits a,b,b,c,c,a dedup to a,b,c,a.
    check(o, x, y, 0.0);
    for z in [0.0, 1e-10, 3.85, 7.7, 7.7 + 1e-7, -1.0, 9.0] {
        check(o, x, top, z);
        check(x, top, o, z);
        check(top, o, x, z);
    }
    // Degenerate triangle: every hit is the same point.
    check(top, top, top, 7.7);
}

/// A vertex on the plane is hit by both of its edges; undeduped, the first
/// two hits would be that vertex twice and the crossing would be lost.
#[test]
fn vertex_on_plane_is_hit_once() {
    let a = Vec3::new(0.0, 0.0, 0.0);
    let b = Vec3::new(4.0, 0.0, 5.0);
    let c = Vec3::new(0.0, 4.0, 10.0);
    let got = triangle_plane_segment(a.to_array(), b.to_array(), c.to_array(), 5.0);
    assert_eq!(got, want(a, b, c, 5.0));
    assert_eq!(got[4], 1);
    assert_ne!(got[..2], got[2..4]);
}

#[test]
fn every_rotation_of_many_triangles_matches_cpu() {
    let mut s = 0x9e37_79b9_u32;
    let mut next = move || {
        s ^= s << 13;
        s ^= s >> 17;
        s ^= s << 5;
        // Coarse grid so planes land on vertices and edges exactly.
        (s % 4001) as f32 * 0.005 - 10.0
    };
    for _ in 0..20_000 {
        let v = [
            Vec3::new(next(), next(), next() * 0.1),
            Vec3::new(next(), next(), next() * 0.1),
            Vec3::new(next(), next(), next() * 0.1),
        ];
        let z = next() * 0.1;
        check(v[0], v[1], v[2], z);
        check(v[0], v[1], v[2], v[0].z);
        check(v[1], v[2], v[0], v[1].z);
    }
}

#[test]
fn round_is_ties_away_from_zero_and_saturating() {
    let cases = [
        (0.5, 1),
        (-0.5, -1),
        (1.5, 2),
        (2.5, 3),
        (-2.5, -3),
        (0.49999999999999994, 0),
        (-0.49999999999999994, 0),
        (-0.0, 0),
        (4503599627370495.5, 4503599627370496),
        (1e300, i64::MAX),
        (-1e300, i64::MIN),
        (f64::NAN, 0),
    ];
    for (v, want) in cases {
        assert_eq!(round(v), want, "v={v}");
    }
}
