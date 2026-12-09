//! Golden cube: rewrite G-code vs upstream C++ Bambu Studio CLI.

mod common;

use elysian_alloc as _;
use std::path::Path;
use std::process::Command;

use elysian_config::{
    bbl_oracle_paths, load_bbl_process, overlay_bbl_profile, write_flattened_bbl_profile,
    SliceSettings,
};
use elysian_gcode::{
    assert_matches_cpp, layer_stats, parse_config_comments, parse_gcode, write_gcode,
};
use elysian_geom::TriangleMesh;
use elysian_io::write_stl;
use elysian_slicer::slice_mesh;

use common::{find_bambu_studio, find_gcode, require_oracle};

#[test]
fn cube_gcode_layer_count() {
    let mesh = TriangleMesh::cube(20.0);
    let settings = SliceSettings::default();
    let sliced = slice_mesh(&mesh, &settings).expect("slice");
    let gcode = write_gcode(&settings, &sliced).expect("gcode");
    let stats = layer_stats(&gcode);
    assert!(
        (90..=105).contains(&stats.layer_comments),
        "unexpected layer comments: {stats:?}\n{}",
        &gcode[..gcode.len().min(800)]
    );
    assert!(gcode.contains("G1 X"), "missing extrusion moves");
    assert!(gcode.contains("; CHANGE_LAYER"));
}

#[test]
fn cube_matches_cpp_bambu_studio() {
    let Some(bin) = find_bambu_studio() else {
        if require_oracle() {
            panic!(
                "BAMBU_STUDIO_REQUIRE_ORACLE=1 but no C++ bambu-studio CLI was found. Set BAMBU_STUDIO or install Bambu Studio."
            );
        }
        eprintln!("skipping C++ oracle: bambu-studio not on PATH (set BAMBU_STUDIO_REQUIRE_ORACLE=1 to fail)");
        return;
    };

    let profiles = bbl_oracle_paths().unwrap_or_else(|| {
        panic!(
            "upstream BambuStudio profiles not found; set BAMBU_STUDIO_RESOURCES or keep ../BambuStudio checked out"
        );
    });

    let run = common::OracleRunDir::new("cube");
    let dir = run.path();
    let cpp_dir = dir.join("cpp_out");
    let cpp_data = dir.join("cpp_data");
    let flat_dir = dir.join("flat");
    let _ = std::fs::create_dir_all(&cpp_dir);
    let _ = std::fs::create_dir_all(&cpp_data);
    let _ = std::fs::create_dir_all(&flat_dir);

    let stl = dir.join("cube_20mm.stl");
    write_stl(&stl, &TriangleMesh::cube(20.0)).expect("write stl");

    let process_flat = flat_dir.join("process.json");
    let machine_flat = flat_dir.join("machine.json");
    let filament_flat = flat_dir.join("filament.json");
    write_flattened_bbl_profile(&profiles.process, &process_flat).expect("flatten process");
    write_flattened_bbl_profile(&profiles.machine, &machine_flat).expect("flatten machine");
    write_flattened_bbl_profile(&profiles.filament, &filament_flat).expect("flatten filament");

    let mut settings = load_bbl_process(&profiles.process).expect("load BBL process");
    overlay_bbl_profile(&mut settings, &profiles.machine).expect("overlay machine");
    overlay_bbl_profile(&mut settings, &profiles.filament).expect("overlay filament");
    assert_eq!(settings.wall_loops, 2);
    assert!((settings.infill_density - 0.15).abs() < 1e-9);
    let sliced = slice_mesh(&TriangleMesh::cube(20.0), &settings).expect("rust slice");
    let ours_gcode = write_gcode(&settings, &sliced).expect("rust gcode");
    std::fs::write(dir.join("cube_rs.gcode"), &ours_gcode).unwrap();

    let cpp_gcode = run_cpp_slice(
        &bin,
        &cpp_dir,
        &cpp_data,
        &stl,
        &machine_flat,
        &process_flat,
        &filament_flat,
    )
    .unwrap_or_else(|err| {
        panic!(
            "C++ Bambu Studio oracle failed using {}:\n{err}",
            bin.display()
        )
    });

    let ours = parse_gcode(&ours_gcode);
    let cpp = parse_gcode(&cpp_gcode);
    let cpp_cfg = parse_config_comments(&cpp_gcode);

    assert_eq!(
        cpp_cfg.get("layer_height").map(String::as_str),
        Some("0.2"),
        "C++ did not apply flattened BBL process (layer_height): {cpp_cfg:?}"
    );
    assert_eq!(
        cpp_cfg.get("wall_loops").map(String::as_str),
        Some("2"),
        "C++ wall_loops: {cpp_cfg:?}"
    );
    let density = cpp_cfg
        .get("sparse_infill_density")
        .map(String::as_str)
        .unwrap_or("");
    assert!(
        density.contains("15"),
        "C++ sparse_infill_density should be 15% after flatten, got {density:?}"
    );
    assert_eq!(
        cpp_cfg.get("top_shell_layers").map(String::as_str),
        Some("5"),
        "C++ top_shell_layers: {cpp_cfg:?}"
    );
    assert_eq!(
        cpp_cfg.get("skirt_loops").map(String::as_str),
        Some("0"),
        "C++ skirt_loops: {cpp_cfg:?}"
    );

    eprintln!(
        "[golden_cube] RS: layers={} time={:?}s weight={:?}g wipes={} m204={} tc={} | CPP: layers={:?} time={:?}s weight={:?}g wipes={} m204={}",
        ours.layer_changes,
        ours.estimated_seconds,
        ours.filament_g,
        ours.wipe_count,
        ours.m204_count,
        ours.toolchange_commands,
        cpp.total_layer_number,
        cpp.estimated_seconds,
        cpp.filament_g,
        cpp.wipe_count,
        cpp.m204_count,
    );

    assert_matches_cpp(&ours, &cpp);
    assert_eq!(
        ours.unexpanded_placeholders, 0,
        "executable G-code must not contain unexpanded placeholders"
    );
    assert!(
        !ours.features.contains("Brim") && !cpp.features.contains("Brim"),
        "stable 20mm PLA cube should omit AutoBrim like C++ Bambu Studio: ours={:?} cpp={:?}",
        ours.features,
        cpp.features
    );
    assert!(
        ours.wipe_count <= 400,
        "20mm cube wipes should stay near C++ ({}), got {}",
        cpp.wipe_count,
        ours.wipe_count
    );
    if let (Some(rs_g), Some(cpp_g)) = (ours.filament_g, cpp.filament_g) {
        let ratio = rs_g / cpp_g.max(1e-6);
        assert!(
            (0.75..=1.25).contains(&ratio),
            "20mm cube weight diverged: rust={rs_g:.2}g cpp={cpp_g:.2}g (ratio={ratio:.2})"
        );
    }
    if let (Some(rs_s), Some(cpp_s)) = (ours.estimated_seconds, cpp.estimated_seconds) {
        let ratio = rs_s / cpp_s.max(1.0);
        assert!(
            ratio <= 1.65,
            "20mm cube print time diverged: rust={rs_s:.0}s cpp={cpp_s:.0}s (ratio={ratio:.2})"
        );
    }
}

fn run_cpp_slice(
    bin: &Path,
    outdir: &Path,
    datadir: &Path,
    input: &Path,
    machine: &Path,
    process: &Path,
    filament: &Path,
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

    let load_settings = format!("{};{}", machine.display(), process.display());
    let output = Command::new(bin)
        .arg(format!("--datadir={}", datadir.display()))
        .arg("--debug=0")
        .arg("--slice=0")
        .arg(format!("--outputdir={}", outdir.display()))
        .arg("--load-settings")
        .arg(&load_settings)
        .arg("--load-filaments")
        .arg(filament.as_os_str())
        .arg("--ensure-on-bed")
        .arg("--no-check")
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
        return Err(format!("{} --slice=0 failed: {captured}", bin.display()));
    }

    let gcode_path = find_gcode(outdir).ok_or_else(|| {
        format!(
            "{} succeeded but missing plate_1.gcode under {}. {captured}",
            bin.display(),
            outdir.display()
        )
    })?;

    std::fs::read_to_string(&gcode_path)
        .map_err(|err| format!("failed to read {}: {err}. {captured}", gcode_path.display()))
}
