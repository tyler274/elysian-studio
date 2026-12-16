//! Dedicated oracle harness unit tests & real `elysian-cli` binary E2E tests.
//!
//! Moving the 5 harness unit tests here eliminates 5x duplicate execution across
//! every `golden_*.rs` integration test binary.

mod common;

use elysian_alloc as _;
use std::path::PathBuf;
use std::process::Command;

use elysian_gcode::parse_gcode;
use elysian_geom::TriangleMesh;
use elysian_io::write_stl;
use elysian_protocol::{md5_hex, plates_from_slice_info, read_3mf_entry};

use common::{
    assert_golden_invariants, find_gcode_for_plate, run_cpp_slice_3mf, scene_3mf, OracleRunDir,
};

#[test]
fn missing_requested_plate_does_not_use_another_gcode() {
    let run = OracleRunDir::new("missing-plate-regression");
    std::fs::write(run.path().join("plate_1.gcode"), "wrong plate").unwrap();
    assert_eq!(find_gcode_for_plate(run.path(), 2), None);
    std::fs::write(run.path().join("arbitrary.gcode"), "also wrong").unwrap();
    assert_eq!(find_gcode_for_plate(run.path(), 3), None);
}

#[test]
fn requested_plate_is_selected_exactly() {
    let run = OracleRunDir::new("exact-plate-regression");
    for plate in [1, 2, 3, 12] {
        std::fs::write(run.path().join(format!("plate_{plate}.gcode")), "G1").unwrap();
    }
    assert_eq!(
        find_gcode_for_plate(run.path(), 2),
        Some(run.path().join("plate_2.gcode"))
    );
    std::fs::create_dir(run.path().join("plate_4.gcode")).unwrap();
    assert_eq!(find_gcode_for_plate(run.path(), 4), None);
}

#[test]
fn repeated_run_names_have_isolated_directories() {
    let first = OracleRunDir::new("isolation-regression");
    std::fs::write(first.path().join("plate_1.gcode"), "first run").unwrap();
    let second = OracleRunDir::new("isolation-regression");
    assert_ne!(first.path(), second.path());
    assert_eq!(find_gcode_for_plate(second.path(), 1), None);
    let second_path = second.path().to_path_buf();
    drop(second);
    assert!(!second_path.exists());
    assert!(first.path().join("plate_1.gcode").is_file());
}

#[test]
fn failed_run_retains_artifacts_for_diagnosis() {
    let mut path = PathBuf::new();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let run = OracleRunDir::new("failure-regression");
        path = run.path().to_path_buf();
        std::fs::write(path.join("evidence.gcode"), "failure evidence").unwrap();
        panic!("simulated comparator failure");
    }));
    assert!(result.is_err());
    assert_eq!(
        std::fs::read_to_string(path.join("evidence.gcode")).unwrap(),
        "failure evidence"
    );
    std::fs::remove_dir_all(path).unwrap();
}

#[cfg(unix)]
#[test]
fn successful_oracle_with_wrong_plate_is_rejected() {
    use std::os::unix::fs::PermissionsExt;

    let run = OracleRunDir::new("wrong-plate-command");
    let bin = run.path().join("fake-oracle");
    std::fs::write(
        &bin,
        "#!/bin/sh\nfor arg in \"$@\"; do\ncase \"$arg\" in\n--outputdir=*) out=${arg#--outputdir=};;\nesac\ndone\nprintf 'wrong plate' > \"$out/plate_1.gcode\"\n",
    )
    .unwrap();
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o700)).unwrap();
    let result = run_cpp_slice_3mf(
        &bin,
        &run.path().join("out"),
        &run.path().join("data"),
        &run.path().join("input.3mf"),
        2,
    );
    let error = result.expect_err("successful exit must not validate the wrong plate");
    assert!(error.contains("plate_2.gcode"), "{error}");
}

fn verify_gcode_3mf_package(archive_bytes: &[u8], plate_idx: u32, label: &str) -> String {
    let gcode_entry = format!("Metadata/plate_{plate_idx}.gcode");
    let md5_entry = format!("Metadata/plate_{plate_idx}.gcode.md5");

    let gcode_bytes = read_3mf_entry(archive_bytes, &gcode_entry)
        .expect("read gcode entry from .gcode.3mf")
        .unwrap_or_else(|| panic!("[{label}] missing {gcode_entry} in .gcode.3mf"));
    let md5_bytes = read_3mf_entry(archive_bytes, &md5_entry)
        .expect("read md5 entry from .gcode.3mf")
        .unwrap_or_else(|| panic!("[{label}] missing {md5_entry} in .gcode.3mf"));
    let expected_md5 = md5_hex(&gcode_bytes);
    let actual_md5 = String::from_utf8(md5_bytes).expect("utf8 md5");
    assert!(
        actual_md5.trim().eq_ignore_ascii_case(&expected_md5),
        "[{label}] {md5_entry} mismatch: archive={actual_md5:?} computed={expected_md5:?}"
    );

    let slice_info_bytes = read_3mf_entry(archive_bytes, "Metadata/slice_info.config")
        .expect("read slice_info.config")
        .unwrap_or_else(|| panic!("[{label}] missing Metadata/slice_info.config"));
    let slice_info_xml = String::from_utf8(slice_info_bytes).expect("utf8 slice_info.config");
    let plates = plates_from_slice_info(&slice_info_xml);
    assert!(
        plates.contains(&plate_idx),
        "[{label}] slice_info.config missing plate {plate_idx}: {slice_info_xml}"
    );
    assert!(
        slice_info_xml.contains("key=\"prediction\"") && slice_info_xml.contains("key=\"weight\""),
        "[{label}] slice_info.config missing prediction/weight metadata: {slice_info_xml}"
    );

    let project_settings = read_3mf_entry(archive_bytes, "Metadata/project_settings.config")
        .expect("read project_settings.config")
        .unwrap_or_else(|| panic!("[{label}] missing Metadata/project_settings.config"));
    assert!(
        !project_settings.is_empty(),
        "[{label}] Metadata/project_settings.config must not be empty"
    );

    let gcode = String::from_utf8(gcode_bytes).expect("utf8 gcode");
    let report = parse_gcode(&gcode);
    assert_golden_invariants(label, &gcode, &report);
    gcode
}

#[test]
fn cli_binary_slices_stl_to_gcode_and_gcode_3mf() {
    let run = OracleRunDir::new("cli-e2e-stl");
    let stl = run.path().join("cube_20mm.stl");
    let gcode_out = run.path().join("cube.gcode");
    let pkg_out = run.path().join("cube.gcode.3mf");
    write_stl(&stl, &TriangleMesh::cube(20.0)).expect("write stl");

    let output = Command::new(env!("CARGO_BIN_EXE_elysian-cli"))
        .arg("slice")
        .arg(&stl)
        .arg("--cpu")
        .arg("--output")
        .arg(&gcode_out)
        .arg("--export-gcode-3mf")
        .arg(&pkg_out)
        .arg("--stats")
        .output()
        .expect("spawn elysian-cli");

    assert!(
        output.status.success(),
        "elysian-cli slice failed: status={:?}\nstdout={}\nstderr={}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );

    let disk_gcode = std::fs::read_to_string(&gcode_out).expect("read output gcode");
    let pkg_bytes = std::fs::read(&pkg_out).expect("read output .gcode.3mf");
    let packed_gcode = verify_gcode_3mf_package(&pkg_bytes, 1, "cli-e2e-stl");
    assert_eq!(
        disk_gcode, packed_gcode,
        "packed Metadata/plate_1.gcode must match --output G-code byte-for-byte"
    );

    let report = parse_gcode(&disk_gcode);
    assert!(
        (95..=105).contains(&report.layer_changes),
        "expected ~100 layers for 20mm cube, got {}",
        report.layer_changes
    );
    assert!(
        (report.z_max - 20.0).abs() <= 0.25,
        "expected z_max ~20mm, got {}",
        report.z_max
    );
}

#[cfg(not(feature = "cuda"))]
#[test]
fn cli_binary_cuda_without_feature_fails_and_writes_nothing() {
    let run = OracleRunDir::new("cli-e2e-cuda-not-built");
    let stl = run.path().join("cube_10mm.stl");
    write_stl(&stl, &TriangleMesh::cube(10.0)).expect("write stl");

    for (flag, label) in [("--cuda", "CUDA SIMT"), ("--cuda=tile", "CUDA Tile")] {
        let gcode_out = run.path().join("cube.gcode");
        let pkg_out = run.path().join("cube.gcode.3mf");
        let output = Command::new(env!("CARGO_BIN_EXE_elysian-cli"))
            .arg("slice")
            .arg(&stl)
            .arg(flag)
            .arg("--output")
            .arg(&gcode_out)
            .arg("--export-gcode-3mf")
            .arg(&pkg_out)
            .output()
            .expect("spawn elysian-cli");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1), "{flag}: {stderr}");
        assert!(
            stderr.contains(&format!(
                "error: {label} required (--cuda) but unavailable: this build has no CUDA support; rebuild with `--features cuda` via scripts/cuda-env.sh"
            )),
            "{flag}: {stderr}"
        );
        assert!(!gcode_out.exists(), "{flag} wrote G-code");
        assert!(!pkg_out.exists(), "{flag} wrote .gcode.3mf");
    }
}

#[test]
fn cli_binary_slices_multiplate_3mf_plates_to_gcode_3mf() {
    let path = scene_3mf("eous");
    let run = OracleRunDir::new("cli-e2e-multiplate");

    for plate in [2u32, 3u32] {
        let pkg_out = run.path().join(format!("eous_p{plate}.gcode.3mf"));
        let output = Command::new(env!("CARGO_BIN_EXE_elysian-cli"))
            .arg("slice")
            .arg(&path)
            .arg("--cpu")
            .arg("--plate")
            .arg(plate.to_string())
            .arg("--export-gcode-3mf")
            .arg(&pkg_out)
            .output()
            .expect("spawn elysian-cli on multi-plate 3mf");

        assert!(
            output.status.success(),
            "elysian-cli slice --plate {plate} failed: status={:?}\nstdout={}\nstderr={}",
            output.status.code(),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );

        let pkg_bytes = std::fs::read(&pkg_out).expect("read plate .gcode.3mf");
        let label = format!("cli-e2e-eous-p{plate}");
        let gcode = verify_gcode_3mf_package(&pkg_bytes, plate, &label);
        let report = parse_gcode(&gcode);
        assert!(
            report.layer_changes >= 20,
            "[{label}] expected >=20 layers, got {}",
            report.layer_changes
        );
        assert!(
            !report.features.contains("Support"),
            "[{label}] chassis plate override enable_support=0 must hold through CLI binary"
        );
    }
}
