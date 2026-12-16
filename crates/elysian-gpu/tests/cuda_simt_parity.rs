//! The SIMT contour kernel on CUDA device 0 against the CPU slicer, compared
//! exactly. Fails, never skips, without a working GPU.
//! Run: `scripts/cuda-env.sh cargo oxide test --device-codegen-crate
//! elysian_cuda_simt -- -p elysian-gpu --features cuda --test cuda_simt_parity`.
#![cfg(feature = "cuda")]

use elysian_config::SliceSettings;
use elysian_cuda_simt::segment::{edge_ab_crossing_bits, round};
use elysian_cuda_simt::Simt;
use elysian_geom::TriangleMesh;
use elysian_gpu::cuda::simt_kernel;
use elysian_gpu::{
    slice_mesh_on_cuda, Candidate, ContourKernel, CpuReferenceKernel, CudaContourJob, CudaKernel,
};
use elysian_slicer::{cpu_plane_contours, layer_plan, LayerHeightProfile};
use glam::Vec3;

fn job() -> CudaContourJob {
    CudaContourJob::new(CudaKernel::Simt).expect("CUDA SIMT init")
}

fn plan_zs(mesh: &TriangleMesh) -> Vec<f64> {
    layer_plan(mesh, &SliceSettings::default())
        .unwrap()
        .iter()
        .map(|l| l.slice_z_mm)
        .collect()
}

fn sloped() -> TriangleMesh {
    TriangleMesh {
        vertices: vec![
            Vec3::new(0.0, 0.0, 0.0),
            Vec3::new(10.0, 0.0, 0.0),
            Vec3::new(0.0, 10.0, 0.0),
            Vec3::new(3.3, 3.1, 7.7),
        ],
        indices: vec![[0, 2, 1], [0, 1, 3], [1, 2, 3], [2, 0, 3]],
    }
}

/// Hundreds of boxes and slanted slivers at odd offsets: thousands of
/// candidates per layer with vertices on and off the planes.
fn crowd() -> TriangleMesh {
    let mut mesh = TriangleMesh::default();
    for i in 0..400u32 {
        let f = i as f32;
        let mut b = TriangleMesh::box_mm(
            1.0 + (f * 0.37) % 3.0,
            0.7 + (f * 0.11) % 2.0,
            2.0 + f % 9.0,
        );
        let (dx, dy, dz) = ((f * 1.31) % 60.0, (f * 2.17) % 60.0, (f * 0.173) % 5.0);
        for v in &mut b.vertices {
            *v += Vec3::new(dx, dy, dz);
            v.x += v.z * 0.05 * (f % 3.0 - 1.0);
        }
        mesh.append(&b);
        let base = mesh.vertices.len() as u32;
        mesh.vertices.extend([
            Vec3::new(dx, dy, dz),
            Vec3::new(dx + 2.3, dy + 0.4, dz + 0.2 * (i % 7) as f32),
            Vec3::new(dx + 0.6, dy + 1.9, dz + 0.1 * f % 11.0),
        ]);
        mesh.indices.push([base, base + 1, base + 2]);
    }
    mesh
}

fn assert_contours_match(name: &str, mesh: &TriangleMesh, zs: &[f64], job: &mut CudaContourJob) {
    let got = job.plane_contours(mesh, zs, None).unwrap();
    let want = cpu_plane_contours(mesh, zs, None).unwrap();
    assert_eq!(got.len(), zs.len(), "{name}");
    for (i, (g, w)) in got.iter().zip(&want).enumerate() {
        assert_eq!(g, w, "{name}: layer {i} z={}", zs[i]);
    }
}

#[test]
fn fixtures_match_cpu_contours_exactly() {
    let mut job = job();
    let cube = TriangleMesh::cube(20.0);
    let mut zs = plan_zs(&cube);
    zs.extend([0.0, 20.0, 10.0, -0.5, 20.5]);
    assert_contours_match("cube", &cube, &zs, &mut job);

    let tet = sloped();
    let mut zs = plan_zs(&tet);
    zs.extend([0.0, 7.7, 3.85, 7.7 - 1e-9]);
    assert_contours_match("sloped tetrahedron", &tet, &zs, &mut job);

    for (name, mesh) in [
        ("bridge", TriangleMesh::bridge_beam(5.0, 8.0, 6.0, 2.0)),
        ("tab", TriangleMesh::cube_with_tab(10.0, 3.0, 2.0, 2.0, 4.0)),
    ] {
        let mut zs = plan_zs(&mesh);
        zs.extend([0.0, 2.0, 6.0, 8.0, 10.0]);
        assert_contours_match(name, &mesh, &zs, &mut job);
    }

    let golden = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../tests/golden/cube_20mm.stl"
    );
    let stl = elysian_io::load_stl(golden).unwrap();
    let zs = plan_zs(&stl);
    assert_contours_match("golden cube_20mm.stl", &stl, &zs, &mut job);
    assert!(job.stats.candidates > 0);
}

#[test]
fn partial_batches_and_adaptive_layers_match_cpu() {
    let mesh = crowd();
    let zs = plan_zs(&mesh);
    for batch in [1000, 777] {
        let mut job = job().with_batch(batch);
        assert_contours_match("crowd", &mesh, &zs, &mut job);
        assert!(job.stats.batches > 1, "batch {batch} never split");
        assert_ne!(job.stats.candidates % batch, 0, "no partial batch");
    }

    let settings = SliceSettings::default();
    let profile = LayerHeightProfile::adaptive_for_mesh(&mesh, &settings, 0.3, 1.0);
    let zs: Vec<f64> = elysian_slicer::layer_plan_with_profile(&mesh, &settings, &profile)
        .unwrap()
        .iter()
        .map(|l| l.slice_z_mm)
        .collect();
    assert_contours_match("crowd adaptive", &mesh, &zs, &mut job().with_batch(4096));
}

/// Every (triangle, plane) pair, including ones the cull would skip, against
/// the CPU oracle segment by segment, across two meshes on one kernel.
#[test]
fn raw_segments_match_reference_kernel() {
    let mut gpu = simt_kernel().expect("CUDA SIMT init");
    let mut cpu = CpuReferenceKernel::default();
    for mesh in [crowd(), sloped()] {
        gpu.load_mesh(&mesh).unwrap();
        cpu.load_mesh(&mesh).unwrap();
        let mut zs: Vec<f32> = (0..60).map(|i| i as f32 * 0.25 - 1.0).collect();
        zs.extend(mesh.vertices.iter().step_by(7).map(|v| v.z));
        let batch: Vec<Candidate> = zs
            .iter()
            .flat_map(|&z| (0..mesh.indices.len() as u32).map(move |tri| Candidate { tri, z }))
            .collect();
        for chunk in batch.chunks(50_001) {
            let (mut got, mut want) = (Vec::new(), Vec::new());
            gpu.segments(chunk, &mut got).unwrap();
            cpu.segments(chunk, &mut want).unwrap();
            assert_eq!(got.len(), chunk.len());
            let bad: Vec<_> = (0..chunk.len()).filter(|&i| got[i] != want[i]).collect();
            assert!(
                bad.is_empty(),
                "{} of {} differ, first {:?}: gpu {:?} cpu {:?}",
                bad.len(),
                chunk.len(),
                chunk[bad[0]],
                got[bad[0]],
                want[bad[0]]
            );
        }
    }
    let mut out = Vec::new();
    gpu.segments(&[], &mut out).unwrap();
    assert!(out.is_empty());
}

#[test]
fn device_round_is_ties_away_from_zero() {
    let xs = [
        0.5,
        -0.5,
        1.5,
        -1.5,
        2.5,
        -2.5,
        15.5,
        -16.5,
        0.49999999999999994,
        -0.49999999999999994,
        -0.0,
        4503599627370495.5,
        1e300,
        -1e300,
        f64::NAN,
    ];
    // Host `round` is pinned to `f64::round` in elysian-cuda-simt's
    // segment_parity tests; the device must agree with it exactly.
    let got = Simt::new(0).expect("CUDA init").round(&xs).unwrap();
    let want: Vec<i64> = xs.iter().map(|&x| round(x)).collect();
    assert_eq!(got, want);
    assert_eq!(&got[..6], &[1, -1, 2, -2, 3, -3]);
}

/// Snapping to 32 units of 1e-6 mm hides a fused multiply-add in the edge
/// lerp (none of 1.2M random edges changed a snapped point), so check the
/// kernel's unsnapped lerp bits: with contraction on, many differ.
#[test]
fn device_edge_lerp_is_unfused() {
    let mut s = 0x2545_f491_u32;
    let mut next = move || {
        s ^= s << 13;
        s ^= s >> 17;
        s ^= s << 5;
        s as f32 / u32::MAX as f32
    };
    let edges: Vec<([f32; 3], [f32; 3], f32)> = (0..10_000)
        .map(|_| {
            let a = [next() * 200.0 - 100.0, next() * 200.0 - 100.0, 0.0];
            let b = [next() * 200.0 - 100.0, next() * 200.0 - 100.0, 3.0];
            (a, b, 0.01 + next() * 2.98)
        })
        .collect();
    let got = Simt::new(0)
        .expect("CUDA init")
        .edge_crossing_bits(&edges)
        .unwrap();
    let bad = edges
        .iter()
        .zip(&got)
        .filter(|((a, b, z), g)| edge_ab_crossing_bits(*a, *b, *z) != **g)
        .count();
    assert_eq!(
        bad,
        0,
        "{bad} of {} lerps differ (FMA contraction?)",
        edges.len()
    );
}

#[test]
fn slice_mesh_on_cuda_matches_cpu_slice() {
    let mesh = TriangleMesh::cube(20.0);
    let settings = SliceSettings::default();
    let got = slice_mesh_on_cuda(&mut job(), &mesh, &settings, None, None, |_| {}).unwrap();
    let want = elysian_slicer::slice_mesh(&mesh, &settings).unwrap();
    assert_eq!(got.layers.len(), want.layers.len());
    for (g, w) in got.layers.iter().zip(&want.layers) {
        assert_eq!(g.z_mm, w.z_mm);
        assert_eq!(g.contours, w.contours, "z={}", w.z_mm);
    }
}
