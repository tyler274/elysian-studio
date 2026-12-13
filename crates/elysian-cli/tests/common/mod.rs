//! Shared C++ Bambu Studio CLI helpers for golden tests.
#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::process::Command;

use elysian_config::{bbl_oracle_paths, BblOraclePaths, SliceSettings};
use elysian_gcode::{write_gcode, GcodeReport};
use elysian_geom::TriangleMesh;
use elysian_model::{Model, ModelVolume};
use elysian_slicer::{slice_mesh, slice_volumes};

pub fn require_oracle() -> bool {
    matches!(
        std::env::var("BAMBU_STUDIO_REQUIRE_ORACLE").as_deref(),
        Ok("1") | Ok("true") | Ok("TRUE") | Ok("yes")
    )
}

pub fn tests_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests")
}

/// The sole `.3mf` in `tests/<dir>/`.
pub fn scene_3mf(dir: &str) -> PathBuf {
    let folder = tests_dir().join(dir);
    let mut found: Vec<_> = std::fs::read_dir(&folder)
        .unwrap_or_else(|err| panic!("read {}: {err}", folder.display()))
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("3mf"))
        .collect();
    found.sort();
    assert_eq!(
        found.len(),
        1,
        "expected one .3mf in {} (found {found:?})",
        folder.display()
    );
    found.remove(0)
}

pub fn find_gcode(outdir: &Path) -> Option<PathBuf> {
    find_gcode_for_plate(outdir, 1)
}

mod oracle;
pub use oracle::{find_gcode_for_plate, OracleRunDir};

pub fn find_bambu_studio() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("BAMBU_STUDIO") {
        let path = PathBuf::from(p);
        if path.is_file() {
            return Some(path);
        }
    }
    for name in ["bambu-studio", "BambuStudio", "bambu-studio-bin"] {
        if let Ok(out) = Command::new("which").arg(name).output() {
            if out.status.success() {
                let path = String::from_utf8_lossy(&out.stdout).trim().to_string();
                if !path.is_empty() {
                    return Some(PathBuf::from(path));
                }
            }
        }
    }
    let mut candidate_roots = Vec::new();
    if let Ok(dir) = std::env::var("BAMBU_STUDIO_DIR") {
        candidate_roots.push(PathBuf::from(dir));
    }
    if let Some(workspace_parent) = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .and_then(Path::parent)
    {
        candidate_roots.push(workspace_parent.join("BambuStudio"));
    }
    for root in candidate_roots {
        for rel in [
            "build/src/bambu-studio",
            "build/src/BambuStudio",
            "build-release/src/bambu-studio",
        ] {
            let candidate = root.join(rel);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

pub fn bambu_studio_or_skip() -> Option<PathBuf> {
    match find_bambu_studio() {
        Some(bin) => Some(bin),
        None => {
            if require_oracle() {
                panic!(
                    "BAMBU_STUDIO_REQUIRE_ORACLE=1 but no C++ bambu-studio CLI was found. Set BAMBU_STUDIO or install Bambu Studio."
                );
            }
            eprintln!(
                "skipping C++ oracle: bambu-studio not on PATH (set BAMBU_STUDIO_REQUIRE_ORACLE=1 to fail)"
            );
            None
        }
    }
}

pub fn bbl_oracle_paths_or_skip() -> Option<BblOraclePaths> {
    if let Some(paths) = bbl_oracle_paths() {
        return Some(paths);
    }
    if require_oracle() {
        panic!(
            "BAMBU_STUDIO_REQUIRE_ORACLE=1 but upstream BambuStudio profiles were not found; set BAMBU_STUDIO_RESOURCES or check out ../BambuStudio"
        );
    }
    eprintln!(
        "skipping C++ oracle: upstream BambuStudio profiles not found (set BAMBU_STUDIO_RESOURCES or BAMBU_STUDIO_REQUIRE_ORACLE=1 to fail)"
    );
    None
}

/// Universal G-code safety, syntax, and placeholder invariants enforced on every golden test.
pub fn assert_golden_invariants(label: &str, gcode: &str, report: &GcodeReport) {
    report.validation.assert_valid();
    assert_eq!(
        report.unexpanded_placeholders, 0,
        "[{label}] executable G-code leaked {} unexpanded placeholder(s): {:?}",
        report.unexpanded_placeholders, report.unexpanded_placeholder_lines
    );
    assert!(
        !gcode.contains(";_EXTRUDE_SET_SPEED") && !gcode.contains(";_EXTERNAL_PERIMETER"),
        "[{label}] internal cooling markers leaked into final G-code"
    );
    assert_eq!(
        report.wipe_count, report.wipe_end_count,
        "[{label}] unbalanced WIPE_START ({}) vs WIPE_END ({})",
        report.wipe_count, report.wipe_end_count
    );
    assert_eq!(
        report.m620_count, report.m621_count,
        "[{label}] unbalanced M620 S ({}) vs M621 ({})",
        report.m620_count, report.m621_count
    );
    assert!(
        report.total_extruded_mm > 0.0,
        "[{label}] G-code must extrude positive filament length, got {}",
        report.total_extruded_mm
    );
}

/// Two-sided ratio check for weight / print-time parity against the C++ oracle.
pub fn assert_ratio_in_bounds(
    label: &str,
    metric: &str,
    rs: f64,
    cpp: f64,
    min_ratio: f64,
    max_ratio: f64,
) {
    let ratio = rs / cpp.max(1e-6);
    assert!(
        (min_ratio..=max_ratio).contains(&ratio),
        "[{label}] {metric} diverged: rust={rs:.2} cpp={cpp:.2} (ratio={ratio:.3}, allowed {min_ratio:.2}..={max_ratio:.2})"
    );
}

pub fn rust_slice_plate(
    model: &Model,
    settings: &SliceSettings,
    plate: usize,
) -> Result<String, String> {
    let plate_n = plate + 1;
    let mut volumes = model.world_volumes_for_plate(plate);
    if volumes.is_empty() {
        return Err(format!("plate {plate_n} has no volumes"));
    }
    ensure_on_bed_volumes(&mut volumes);
    let object_settings = elysian_model::agreed_object_settings(&volumes, settings);
    let sliced = if volumes.iter().any(ModelVolume::needs_volume_slice) {
        slice_volumes(&volumes, settings).map_err(|e| e.to_string())?
    } else {
        let mut mesh = model
            .mesh_for_plate(plate)
            .ok_or_else(|| format!("plate {plate_n} mesh missing"))?;
        ensure_on_bed_mesh(&mut mesh);
        slice_mesh(&mesh, &object_settings).map_err(|e| e.to_string())?
    };
    write_gcode(settings, &sliced).map_err(|e| e.to_string())
}

pub fn ensure_on_bed_mesh(mesh: &mut TriangleMesh) {
    if let Some(aabb) = mesh.aabb() {
        if aabb.min.z.abs() > 1e-4 {
            let dz = -aabb.min.z;
            for v in &mut mesh.vertices {
                v.z += dz;
            }
        }
    }
}

pub fn ensure_on_bed_volumes(volumes: &mut [ModelVolume]) {
    let min_z = volumes
        .iter()
        .filter_map(|v| v.mesh.aabb())
        .map(|a| a.min.z)
        .fold(f32::INFINITY, f32::min);
    if min_z.is_finite() && min_z.abs() > 1e-4 {
        let dz = -min_z;
        for vol in volumes {
            for v in &mut vol.mesh.vertices {
                v.z += dz;
            }
        }
    }
}

pub fn run_cpp_slice_3mf(
    bin: &Path,
    outdir: &Path,
    datadir: &Path,
    input: &Path,
    plate: u32,
) -> Result<String, String> {
    run_cpp_slice_3mf_with_args(bin, outdir, datadir, input, plate, &[])
}

pub fn run_cpp_slice_3mf_with_args(
    bin: &Path,
    outdir: &Path,
    datadir: &Path,
    input: &Path,
    plate: u32,
    extra_args: &[&str],
) -> Result<String, String> {
    let _ = std::fs::create_dir_all(outdir);
    if let Ok(entries) = std::fs::read_dir(outdir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) == Some("gcode") {
                let _ = std::fs::remove_file(path);
            }
        }
    }

    let mut cmd = Command::new(bin);
    cmd.arg(format!("--datadir={}", datadir.display()))
        .arg("--debug=0")
        .arg(format!("--slice={plate}"))
        .arg(format!("--outputdir={}", outdir.display()))
        .arg("--ensure-on-bed")
        .arg("--no-check");
    for arg in extra_args {
        cmd.arg(arg);
    }
    let output = cmd
        .arg(input)
        .output()
        .map_err(|err| format!("failed to spawn {}: {err}", bin.display()))?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let captured = format!(
        "status={:?}\n--- stdout ---\n{stdout}\n--- stderr ---\n{stderr}",
        output.status.code()
    );

    if !output.status.success() {
        return Err(format!(
            "{} --slice={plate} failed: {captured}",
            bin.display()
        ));
    }

    let gcode_path = find_gcode_for_plate(outdir, plate).ok_or_else(|| {
        format!(
            "{} succeeded but missing plate_{plate}.gcode under {}. {captured}",
            bin.display(),
            outdir.display()
        )
    })?;

    std::fs::read_to_string(&gcode_path)
        .map_err(|err| format!("failed to read {}: {err}. {captured}", gcode_path.display()))
}
