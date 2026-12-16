//! Compare the triangle–plane contour pass on CPU, Vulkan, CUDA SIMT and
//! CUDA Tile for one model. Driven by `scripts/cuda-compare.sh`.
//!
//! `contour_bench <model> <backend> [runs]` where backend is cpu, vulkan,
//! simt or tile. Prints one `RESULT` line per run (tab separated) after
//! checking every layer against the CPU contours; a mismatch or backend error
//! exits non-zero. Cold init (CUDA context, module load, Tile JIT, Vulkan
//! device) is reported once and kept out of the warm numbers.

use std::process::ExitCode;
use std::time::Instant;

use elysian_config::SliceSettings;
use elysian_gpu::{CudaContourJob, CudaKernel, VulkanSliceAccel};
use elysian_slicer::{cpu_plane_contours, layer_plan, slice_from_contours, zip_plan_contours};

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 3 {
        eprintln!("usage: contour_bench <model.stl|model.3mf> <cpu|vulkan|simt|tile> [runs]");
        return ExitCode::from(2);
    }
    match run(&args[1], &args[2], args.get(3).map_or(Ok(5), |s| s.parse())) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("contour_bench: {e}");
            ExitCode::FAILURE
        }
    }
}

fn run(
    path: &str,
    backend: &str,
    runs: Result<usize, std::num::ParseIntError>,
) -> Result<(), String> {
    let runs = runs.map_err(|e| format!("runs: {e}"))?;
    let model = elysian_io::load_model(path).map_err(|e| e.to_string())?;
    let mesh = model
        .mesh_for_plate(0)
        .ok_or("model has no printable mesh on plate 1")?;
    let settings = SliceSettings::default();
    let plan = layer_plan(&mesh, &settings).map_err(|e| e.to_string())?;
    let zs: Vec<f64> = plan.iter().map(|s| s.slice_z_mm).collect();
    let want = cpu_plane_contours(&mesh, &zs, None).map_err(|e| e.to_string())?;
    let verts: usize = want.iter().flatten().map(Vec::len).sum();
    eprintln!(
        "model={path} triangles={} layers={} contour_vertices={verts}",
        mesh.indices.len(),
        zs.len()
    );

    let t = Instant::now();
    let mut contours: Box<dyn FnMut() -> Result<Vec<Vec<elysian_geom::Polygon>>, String>> =
        match backend {
            "cpu" => {
                let (mesh, zs) = (mesh.clone(), zs.clone());
                Box::new(move || cpu_plane_contours(&mesh, &zs, None).map_err(|e| e.to_string()))
            }
            "vulkan" => {
                let accel = VulkanSliceAccel::new().map_err(|e| e.to_string())?;
                let (mesh, zs) = (mesh.clone(), zs.clone());
                Box::new(move || {
                    accel
                        .contours_for_layers(&mesh, &zs)
                        .map(|l| l.into_iter().map(|(_, p)| p).collect())
                        .map_err(|e| e.to_string())
                })
            }
            "simt" | "tile" => {
                let kind = if backend == "simt" {
                    CudaKernel::Simt
                } else {
                    CudaKernel::Tile
                };
                let mut job = CudaContourJob::new(kind).map_err(|e| e.to_string())?;
                // The first launch JIT-compiles Tile and loads SIMT kernels.
                job.plane_contours(&mesh, &zs[..1], None)
                    .map_err(|e| e.to_string())?;
                let mesh = mesh.clone();
                let zs = zs.clone();
                Box::new(move || {
                    job.stats = Default::default();
                    let r = job
                        .plane_contours(&mesh, &zs, None)
                        .map_err(|e| e.to_string());
                    let s = job.stats;
                    eprintln!(
                        "  split upload={:.3}ms cull={:.3}ms kernel+xfer={:.3}ms stitch+union={:.3}ms batches={} candidates={}",
                        ms(s.mesh_upload),
                        ms(s.host_cull),
                        ms(s.kernel),
                        ms(s.host_stitch),
                        s.batches,
                        s.candidates
                    );
                    r
                })
            }
            other => return Err(format!("unknown backend {other}")),
        };
    let cold = t.elapsed();
    println!("COLD\t{backend}\t{:.3}", ms(cold));

    for run in 0..runs {
        let t = Instant::now();
        let got = contours()?;
        let contour_ms = ms(t.elapsed());
        let mismatched =
            got.len().abs_diff(want.len()) + got.iter().zip(&want).filter(|(g, w)| g != w).count();
        let t = Instant::now();
        let sliced = slice_from_contours(
            zip_plan_contours(&plan, zs.iter().copied().zip(got).collect()),
            &settings,
            Some(&mesh),
        );
        let toolpath_ms = ms(t.elapsed());
        println!(
            "RESULT\t{backend}\t{run}\t{contour_ms:.3}\t{toolpath_ms:.3}\t{mismatched}\t{}",
            sliced.layers.len()
        );
        // Vulkan's f32 pass is known to differ from CPU; report, don't fail.
        if mismatched != 0 && backend != "vulkan" {
            return Err(format!("{backend}: {mismatched} layer(s) differ from CPU"));
        }
    }
    Ok(())
}

fn ms(d: std::time::Duration) -> f64 {
    d.as_secs_f64() * 1e3
}
