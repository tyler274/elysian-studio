//! Bit parity of the Tile contour kernel with the CPU slicer on CUDA device 0.
//! Fails (never skips) when CUDA or the JIT is unavailable.
//!
//! `CARGO_OXIDE_BIN=/tmp/cudars/bin/bin scripts/cuda-env.sh cargo oxide test
//! --device-codegen-crate elysian_cuda_simt -- -p elysian-gpu --features cuda
//! --test cuda_tile_parity -- --nocapture`
#![cfg(feature = "cuda")]

use std::sync::{Mutex, Once};
use std::time::Instant;

use elysian_config::SliceSettings;
use elysian_geom::TriangleMesh;
use elysian_gpu::cuda::tile_kernel;
use elysian_gpu::{Candidate, ContourKernel, CpuReferenceKernel, CudaContourJob, CudaKernel};
use elysian_slicer::{cpu_plane_contours, layer_plan, LayerHeightProfile};
use glam::Vec3;

/// One kernel launch at a time: the machine and the device are shared.
static GPU: Mutex<()> = Mutex::new(());
static COLD: Once = Once::new();

fn job() -> CudaContourJob {
    let t = Instant::now();
    let job = CudaContourJob::new(CudaKernel::Tile).expect("Tile kernel init (CUDA + JIT)");
    COLD.call_once(|| eprintln!("cuda-tile cold init (JIT + warm-up): {:?}", t.elapsed()));
    job
}

fn assert_contours_match(job: &mut CudaContourJob, mesh: &TriangleMesh, zs: &[f64], what: &str) {
    let want = cpu_plane_contours(mesh, zs, None).expect("cpu contours");
    let got = job.plane_contours(mesh, zs, None).expect("tile contours");
    assert_eq!(got.len(), zs.len(), "{what}: layer count");
    for (i, (g, w)) in got.iter().zip(&want).enumerate() {
        assert_eq!(g, w, "{what}: layer {i} at z={}", zs[i]);
    }
    assert!(
        want.iter().any(|l| !l.is_empty()),
        "{what}: the case must produce contours"
    );
}

fn plan_zs(mesh: &TriangleMesh) -> Vec<f64> {
    layer_plan(mesh, &SliceSettings::default())
        .expect("layer plan")
        .iter()
        .map(|l| l.slice_z_mm)
        .collect()
}

fn vertex_zs(mesh: &TriangleMesh) -> Vec<f64> {
    let mut zs: Vec<f64> = mesh.vertices.iter().map(|v| f64::from(v.z)).collect();
    zs.sort_by(f64::total_cmp);
    zs.dedup();
    zs
}

/// Deterministic xorshift so the dense case needs no extra dependency.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn unit(&mut self) -> f32 {
        (self.next() >> 40) as f32 / (1u64 << 24) as f32
    }

    /// Odd multiples of 1/128 put `x * 1e6` exactly on a `.5` rounding tie;
    /// multiples of 1/4 put the scaled value exactly on a snap tie.
    fn coord(&mut self, span: f32) -> f32 {
        let v = (self.unit() - 0.5) * 2.0 * span;
        match self.next() % 3 {
            0 => (v * 128.0).round() / 128.0,
            1 => (v * 4.0).round() / 4.0,
            _ => v,
        }
    }
}

/// Triangles with shared, on-plane and coplanar vertices on a coarse Z grid,
/// so every hit-list shape (0..6 hits, all dedup paths) occurs.
fn soup(n: usize, seed: u64) -> TriangleMesh {
    let mut rng = Rng(seed);
    let mut mesh = TriangleMesh::default();
    for t in 0..n as u32 {
        let flat = rng.next().is_multiple_of(5);
        let z0 = (rng.next() % 9) as f32 * 0.25;
        for _ in 0..3 {
            let z = if flat {
                z0
            } else {
                (rng.next() % 9) as f32 * 0.25
                    + if rng.next().is_multiple_of(4) {
                        rng.unit()
                    } else {
                        0.0
                    }
            };
            let v = match rng.next() % 6 {
                // Repeated vertex: degenerate edges and duplicate hits.
                0 if !mesh.vertices.is_empty() => *mesh.vertices.last().unwrap(),
                _ => Vec3::new(rng.coord(150.0), rng.coord(150.0), z),
            };
            mesh.vertices.push(v);
        }
        mesh.indices.push([3 * t, 3 * t + 1, 3 * t + 2]);
    }
    mesh
}

fn soup_zs() -> Vec<f64> {
    let mut zs: Vec<f64> = (0..=8).map(|i| i as f64 * 0.25).collect();
    zs.extend((0..40).map(|i| i as f64 * 0.0537 + 0.003));
    zs
}

fn tetrahedron() -> TriangleMesh {
    TriangleMesh {
        vertices: vec![
            Vec3::new(0.0, 0.0, 0.0),
            Vec3::new(13.7, 1.3, 0.4),
            Vec3::new(4.1, 11.9, 2.2),
            Vec3::new(5.3, 4.7, 9.6),
        ],
        indices: vec![[0, 2, 1], [0, 1, 3], [1, 2, 3], [2, 0, 3]],
    }
}

#[test]
fn per_candidate_matches_cpu_reference() {
    let _gpu = GPU.lock().unwrap_or_else(|e| e.into_inner());
    let mesh = soup(5000, 0x9e37_79b9_7f4a_7c15);
    let mut tile = tile_kernel().expect("Tile kernel init (CUDA + JIT)");
    let mut cpu = CpuReferenceKernel::default();
    tile.load_mesh(&mesh).unwrap();
    cpu.load_mesh(&mesh).unwrap();
    let zs = soup_zs();
    let batch: Vec<Candidate> = (0..mesh.indices.len() as u32)
        .flat_map(|tri| zs.iter().map(move |&z| Candidate { tri, z: z as f32 }))
        .collect();
    let (mut got, mut want) = (Vec::new(), Vec::new());
    // Sizes around the 128-lane tile and the 16-lane pad, including 1.
    for chunk in [1, 15, 16, 17, 127, 128, 129, 777, 1000, batch.len()] {
        got.clear();
        want.clear();
        for part in batch.chunks(chunk).take(4) {
            tile.segments(part, &mut got).unwrap();
            cpu.segments(part, &mut want).unwrap();
        }
        assert_eq!(got.len(), want.len());
        let bad: Vec<_> = got
            .iter()
            .zip(&want)
            .enumerate()
            .filter(|(_, (g, w))| g != w)
            .take(5)
            .collect();
        assert!(bad.is_empty(), "chunk {chunk}: mismatches {bad:?}");
    }
    let hits = want.iter().filter(|w| w.is_some()).count();
    assert!(
        hits > 1000 && hits < want.len(),
        "coverage: {hits}/{}",
        want.len()
    );
}

#[test]
fn rounding_and_snap_ties() {
    let _gpu = GPU.lock().unwrap_or_else(|e| e.into_inner());
    let mut tile = tile_kernel().expect("Tile kernel init (CUDA + JIT)");
    let mut cpu = CpuReferenceKernel::default();
    let mut mesh = TriangleMesh::default();
    // Vertical triangles whose on-plane vertex sits on round/snap ties of
    // both signs; z = 0 picks the vertex verbatim.
    for (i, k) in (-600i32..600).enumerate() {
        let x = k as f32 / 128.0;
        let y = -k as f32 / 4.0;
        let i = 3 * i as u32;
        mesh.vertices.extend([
            Vec3::new(x, y, 0.0),
            Vec3::new(x + 1.0, y, 1.0),
            Vec3::new(-x, y + 3.0, -1.0),
        ]);
        mesh.indices.push([i, i + 1, i + 2]);
    }
    tile.load_mesh(&mesh).unwrap();
    cpu.load_mesh(&mesh).unwrap();
    let batch: Vec<Candidate> = (0..mesh.indices.len() as u32)
        .flat_map(|tri| [0.0f32, 0.5, -0.5].map(|z| Candidate { tri, z }))
        .collect();
    let (mut got, mut want) = (Vec::new(), Vec::new());
    tile.segments(&batch, &mut got).unwrap();
    cpu.segments(&batch, &mut want).unwrap();
    assert!(want.iter().all(Option::is_some));
    assert_eq!(got, want);
}

#[test]
fn out_of_range_mesh_is_an_error() {
    let _gpu = GPU.lock().unwrap_or_else(|e| e.into_inner());
    let mut tile = tile_kernel().expect("Tile kernel init (CUDA + JIT)");
    let mut mesh = TriangleMesh::cube(1.0);
    mesh.vertices[0].x = 1.0e13;
    assert!(tile.load_mesh(&mesh).is_err());
    mesh.vertices[0].x = f32::NAN;
    assert!(tile.load_mesh(&mesh).is_err());
    let mut mesh = TriangleMesh::cube(1.0);
    mesh.indices[0][0] = 99;
    assert!(tile.load_mesh(&mesh).is_err());
    tile.load_mesh(&TriangleMesh::cube(1.0)).unwrap();
    let mut out = Vec::new();
    assert!(tile
        .segments(&[Candidate { tri: 12, z: 0.5 }], &mut out)
        .is_err());
}

#[test]
fn cube_layers_faces_and_vertices() {
    let _gpu = GPU.lock().unwrap_or_else(|e| e.into_inner());
    let mut job = job();
    let cube = TriangleMesh::cube(20.0);
    let mut zs = plan_zs(&cube);
    zs.extend([0.0, 20.0, 10.0, 0.1, 19.9]);
    zs.extend(vertex_zs(&cube));
    assert_contours_match(&mut job, &cube, &zs, "cube");
}

#[test]
fn sloped_tetrahedron_vertex_on_plane() {
    let _gpu = GPU.lock().unwrap_or_else(|e| e.into_inner());
    let mut job = job();
    let tet = tetrahedron();
    let mut zs = vertex_zs(&tet);
    zs.extend(plan_zs(&tet));
    assert_contours_match(&mut job, &tet, &zs, "tetrahedron");
}

#[test]
fn bridge_tab_and_golden_stl() {
    let _gpu = GPU.lock().unwrap_or_else(|e| e.into_inner());
    let mut job = job();
    let bridge = TriangleMesh::bridge_beam(5.0, 10.0, 12.0, 2.0);
    let mut zs = plan_zs(&bridge);
    zs.extend(vertex_zs(&bridge));
    assert_contours_match(&mut job, &bridge, &zs, "bridge_beam");

    let tab = TriangleMesh::cube_with_tab(20.0, 6.0, 4.0, 3.0, 5.0);
    let mut zs = plan_zs(&tab);
    zs.extend(vertex_zs(&tab));
    assert_contours_match(&mut job, &tab, &zs, "cube_with_tab");

    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../tests/golden/cube_20mm.stl"
    );
    let stl = elysian_io::load_stl(path).expect("golden STL");
    let mut zs = plan_zs(&stl);
    zs.extend(vertex_zs(&stl));
    assert_contours_match(&mut job, &stl, &zs, "cube_20mm.stl");
}

#[test]
fn partial_tiles_and_adaptive_layers() {
    let _gpu = GPU.lock().unwrap_or_else(|e| e.into_inner());
    let mesh = soup(3000, 7);
    let zs = soup_zs();
    for batch in [777, 1000, 128, 1] {
        let mut job = job().with_batch(batch);
        let want = cpu_plane_contours(&mesh, &zs, None).unwrap();
        let got = job.plane_contours(&mesh, &zs, None).unwrap();
        assert_eq!(got, want, "batch {batch}");
        assert!(job.stats.batches > 1, "batch {batch} must split the work");
    }

    let tet = tetrahedron();
    let settings = SliceSettings::default();
    let profile = LayerHeightProfile::adaptive_for_mesh(&tet, &settings, 0.0, 1.0);
    let zs: Vec<f64> = elysian_slicer::layer_plan_with_profile(&tet, &settings, &profile)
        .unwrap()
        .iter()
        .map(|l| l.slice_z_mm)
        .collect();
    assert_ne!(zs, plan_zs(&tet), "adaptive profile must change the planes");
    assert_contours_match(&mut job().with_batch(777), &tet, &zs, "adaptive");
}

#[test]
fn slice_mesh_on_cuda_matches_cpu_slice() {
    let _gpu = GPU.lock().unwrap_or_else(|e| e.into_inner());
    let mut job = job();
    let cube = TriangleMesh::cube(20.0);
    let settings = SliceSettings::default();
    let got = elysian_gpu::slice_mesh_on_cuda(&mut job, &cube, &settings, None, None, |_| {})
        .expect("cuda slice");
    let want = elysian_slicer::slice_mesh(&cube, &settings).expect("cpu slice");
    assert_eq!(got.layers.len(), want.layers.len());
    for (g, w) in got.layers.iter().zip(&want.layers) {
        assert_eq!(g.z_mm, w.z_mm);
        assert_eq!(g.contours, w.contours, "layer {}", w.index);
    }
}
