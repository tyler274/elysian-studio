//! Comprehensive 8-fixture `.3mf` feature test corpus + C++ Bambu Studio differential suite.
//!
//! Fixtures live in `tests/corpus/` (compact, deterministic, <100 KB each):
//! 1. `arachne_thin_walls.3mf`      — Arachne variable-width thin walls, stepped fins, 0.9 mm ring, elephant foot
//! 2. `modifiers_and_negatives.3mf` — Modifier volume (80% gyroid, 4 walls), negative slot, support blocker/enforcer
//! 3. `by_object_sequence.3mf`      — 4 objects (8/11/14/20 mm) with `print_sequence = "by object"` + between-object G-code
//! 4. `h2c_dual_nozzle_vortek.3mf`  — Bambu Lab H2C 0.4 dual-nozzle 4-filament bridge + Support for PLA interface + wipe tower
//! 5. `bridges_overhangs_ironing.3mf` — Ironing, fuzzy skin, scarf seam + G2/G3 arcs, 25 mm bridge + 55° overhang
//! 6. `multiplate_adaptive_lh.3mf`  — 3-plate: adaptive LH dome + brim/skirt, 3-layer raft + support + lightning, painted cube
//! 7. `infill_patterns_matrix.3mf`  — 8 holed coupons covering 8 sparse infill patterns + `M900` pressure advance
//! 8. `roundtrip_project_meta.3mf`  — Rich metadata, 4 custom filament slots, non-destructive transform, PNG thumbnail round-trip

mod common;

use elysian_alloc as _;
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;

use elysian_config::{
    BrimType, FuzzySkinType, InfillPattern, IroningType, SeamScarfType, SliceSettings,
    WallGenerator,
};
use elysian_gcode::{parse_gcode, write_gcode, write_gcode_for_objects};
use elysian_io::{load_3mf, load_project_3mf, load_project_3mf_bytes, write_project_3mf_bytes};
use elysian_model::{
    decode_bambu_paint_color, Instance, Model, ModelVolume, TrianglePaint, VolumeType,
};
use elysian_protocol::read_3mf_entry;
use elysian_slicer::{
    check_print_path_conflicts, slice_mesh_with_profile, slice_objects_parallel, slice_volumes,
    slice_volumes_with_profile, LayerHeightKnot as SlicerKnot, LayerHeightProfile as SlicerProfile,
};

use common::{
    assert_golden_invariants, bambu_studio_or_skip, run_cpp_slice_3mf, tests_dir, OracleRunDir,
};

const CORPUS_FILES: &[&str] = &[
    "arachne_thin_walls.3mf",
    "modifiers_and_negatives.3mf",
    "by_object_sequence.3mf",
    "h2c_dual_nozzle_vortek.3mf",
    "bridges_overhangs_ironing.3mf",
    "multiplate_adaptive_lh.3mf",
    "infill_patterns_matrix.3mf",
    "roundtrip_project_meta.3mf",
];

fn corpus_path(name: &str) -> PathBuf {
    tests_dir().join("corpus").join(name)
}

/// Shift all volumes in Z so the lowest `ModelPart` sits at `z = 0.0` (matching C++
/// Bambu Studio, where a `Negative` / `Modifier` / support volume extending below Z=0
/// must NOT lift the printable body off the bed!).
fn ensure_on_bed_model_parts(volumes: &mut [ModelVolume]) {
    let min_z = volumes
        .iter()
        .filter(|v| v.volume_type.is_model_part())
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

fn world_volumes_by_object_for_plate(model: &Model, plate: usize) -> Vec<Vec<ModelVolume>> {
    let mut out = Vec::new();
    for oi in model.plate_object_indices(plate) {
        let Some(obj) = model.objects.get(oi) else {
            continue;
        };
        let volumes = obj.volumes_or_mesh();
        let instances = if obj.instances.is_empty() {
            vec![Instance::default()]
        } else {
            obj.instances.clone()
        };
        for inst in instances {
            let mut inst_vols = Vec::new();
            for mut vol in volumes.clone() {
                if vol.hidden {
                    continue;
                }
                vol.mesh = inst.apply_to_mesh(&vol.mesh);
                inst_vols.push(vol);
            }
            if inst_vols.iter().any(|v| v.volume_type.is_model_part()) {
                ensure_on_bed_model_parts(&mut inst_vols);
                out.push(inst_vols);
            }
        }
    }
    out
}

fn slicer_profile_from_model(model: &Model, plate: usize) -> Option<SlicerProfile> {
    let p = model.plates.get(plate)?;
    for &oi in &p.object_indices {
        if let Some(obj) = model.objects.get(oi) {
            if let Some(prof) = obj.layer_height_profile() {
                let knots = prof
                    .knots
                    .into_iter()
                    .map(|k| SlicerKnot {
                        z_mm: k.z_mm,
                        height_mm: k.height_mm,
                    })
                    .collect();
                return Some(SlicerProfile::from_knots(knots));
            }
        }
    }
    None
}

fn rust_slice_corpus_plate(
    model: &Model,
    settings: &SliceSettings,
    plate: usize,
) -> Result<String, String> {
    if settings.print_sequence_by_object() {
        let per_object = world_volumes_by_object_for_plate(model, plate);
        if per_object.is_empty() {
            return Err(format!("plate {} has no printable objects", plate + 1));
        }
        let cancel = AtomicBool::new(false);
        let results = slice_objects_parallel(&per_object, settings, &cancel, |_| {})
            .map_err(|e| e.to_string())?;
        if results.len() > 1 {
            check_print_path_conflicts(&results).map_err(|e| e.to_string())?;
        }
        return write_gcode_for_objects(settings, &results).map_err(|e| e.to_string());
    }
    if let Some(profile) = slicer_profile_from_model(model, plate) {
        let mut volumes = model.world_volumes_for_plate(plate);
        if volumes.is_empty() {
            return Err(format!("plate {} has no volumes", plate + 1));
        }
        ensure_on_bed_model_parts(&mut volumes);
        let object_settings = elysian_model::agreed_object_settings(&volumes, settings);
        let sliced = if volumes.iter().any(ModelVolume::needs_volume_slice) {
            slice_volumes_with_profile(&volumes, settings, &profile).map_err(|e| e.to_string())?
        } else {
            let mut mesh = model
                .mesh_for_plate(plate)
                .ok_or_else(|| format!("plate {} mesh missing", plate + 1))?;
            common::ensure_on_bed_mesh(&mut mesh);
            slice_mesh_with_profile(&mesh, &object_settings, &profile).map_err(|e| e.to_string())?
        };
        return write_gcode(settings, &sliced).map_err(|e| e.to_string());
    }
    let mut volumes = model.world_volumes_for_plate(plate);
    if volumes.is_empty() {
        return Err(format!("plate {} has no volumes", plate + 1));
    }
    ensure_on_bed_model_parts(&mut volumes);
    let object_settings = elysian_model::agreed_object_settings(&volumes, settings);
    let sliced = if volumes.iter().any(ModelVolume::needs_volume_slice) {
        slice_volumes(&volumes, settings).map_err(|e| e.to_string())?
    } else {
        let mut mesh = model
            .mesh_for_plate(plate)
            .ok_or_else(|| format!("plate {} mesh missing", plate + 1))?;
        common::ensure_on_bed_mesh(&mut mesh);
        elysian_slicer::slice_mesh(&mesh, &object_settings).map_err(|e| e.to_string())?
    };
    write_gcode(settings, &sliced).map_err(|e| e.to_string())
}

fn count_arc_commands(gcode: &str) -> usize {
    gcode
        .lines()
        .filter(|l| {
            let t = l.trim_start();
            t.starts_with("G2 ") || t.starts_with("G3 ")
        })
        .count()
}

fn count_m900_commands(gcode: &str) -> usize {
    gcode
        .lines()
        .filter(|l| l.trim_start().starts_with("M900 "))
        .count()
}

/// Extract sequence of Z heights at `; Z_HEIGHT:` comments in executable G-code.
fn extract_z_sequence(gcode: &str) -> Vec<f64> {
    let exec = gcode
        .split("; EXECUTABLE_BLOCK_START")
        .nth(1)
        .unwrap_or(gcode);
    let mut zs = Vec::new();
    for line in exec.lines() {
        if let Some(rest) = line.trim().strip_prefix("; Z_HEIGHT:") {
            if let Ok(z) = rest.trim().parse::<f64>() {
                zs.push(z);
            }
        }
    }
    zs
}

fn distinct_layer_heights(gcode: &str) -> BTreeSet<i64> {
    let exec = gcode
        .split("; EXECUTABLE_BLOCK_START")
        .nth(1)
        .unwrap_or(gcode);
    let mut set = BTreeSet::new();
    for line in exec.lines() {
        if let Some(rest) = line.trim().strip_prefix("; LAYER_HEIGHT:") {
            if let Ok(h) = rest.trim().parse::<f64>() {
                if h > 0.01 && h < 0.35 {
                    set.insert((h * 1000.0).round() as i64);
                }
            }
        }
    }
    set
}

/// Count extrusion segments (`G1 X.. Y.. E>0`) whose line segment comes within
/// `radius_mm` of `(cx, cy)` inside `z_min..=z_max`.
fn count_hole_crossings(
    gcode: &str,
    centers: &[(f64, f64)],
    radius_mm: f64,
    z_min: f64,
    z_max: f64,
) -> usize {
    let exec = gcode
        .split("; EXECUTABLE_BLOCK_START")
        .nth(1)
        .unwrap_or(gcode);
    let mut cur_x = 0.0f64;
    let mut cur_y = 0.0f64;
    let mut cur_z = 0.0f64;
    let mut in_sparse_infill = false;
    let mut crossings = 0usize;
    let r2 = radius_mm * radius_mm;

    for raw in exec.lines() {
        let line = raw.split(';').next().unwrap_or("").trim();
        if let Some(feat) = raw.trim().strip_prefix("; FEATURE:") {
            in_sparse_infill = feat.trim() == "Sparse infill";
            continue;
        }
        if !line.starts_with("G1 ") && !line.starts_with("G0 ") {
            continue;
        }
        let mut nx = cur_x;
        let mut ny = cur_y;
        let mut nz = cur_z;
        let mut e_val: Option<f64> = None;
        for tok in line.split_whitespace().skip(1) {
            if let Some(v) = tok.strip_prefix('X').and_then(|s| s.parse::<f64>().ok()) {
                nx = v;
            } else if let Some(v) = tok.strip_prefix('Y').and_then(|s| s.parse::<f64>().ok()) {
                ny = v;
            } else if let Some(v) = tok.strip_prefix('Z').and_then(|s| s.parse::<f64>().ok()) {
                nz = v;
            } else if let Some(v) = tok.strip_prefix('E').and_then(|s| s.parse::<f64>().ok()) {
                e_val = Some(v);
            }
        }
        if in_sparse_infill
            && line.starts_with("G1 ")
            && e_val.is_some_and(|e| e > 0.0)
            && cur_z >= z_min
            && cur_z <= z_max
        {
            let dx = nx - cur_x;
            let dy = ny - cur_y;
            let len2 = dx * dx + dy * dy;
            for &(cx, cy) in centers {
                let dist2 = if len2 <= 1e-12 {
                    (cur_x - cx).powi(2) + (cur_y - cy).powi(2)
                } else {
                    let t = (((cx - cur_x) * dx + (cy - cur_y) * dy) / len2).clamp(0.0, 1.0);
                    let px = cur_x + t * dx;
                    let py = cur_y + t * dy;
                    (px - cx).powi(2) + (py - cy).powi(2)
                };
                if dist2 < r2 {
                    crossings += 1;
                }
            }
        }
        cur_x = nx;
        cur_y = ny;
        cur_z = nz;
    }
    crossings
}

// ============================================================================
// Always-On Hermetic Corpus Tests (CI-safe, no C++ bambu-studio required)
// ============================================================================

#[test]
fn corpus_hygiene_and_compact_sizes() {
    for &name in CORPUS_FILES {
        let path = corpus_path(name);
        assert!(path.is_file(), "missing corpus fixture {}", path.display());
        let bytes = std::fs::read(&path).expect("read fixture bytes");
        assert!(
            bytes.len() < 100 * 1024,
            "{name} exceeds 100 KB compact budget: {} bytes",
            bytes.len()
        );
        for required in [
            "3D/3dmodel.model",
            "3D/Objects/object_1.model",
            "Metadata/project_settings.config",
            "Metadata/model_settings.config",
            "Metadata/plate_1.png",
        ] {
            let entry = read_3mf_entry(&bytes, required)
                .unwrap_or_else(|e| panic!("{name}: read {required}: {e}"));
            assert!(
                entry.is_some_and(|b| !b.is_empty()),
                "{name} missing or empty {required}"
            );
        }
        let png = read_3mf_entry(&bytes, "Metadata/plate_1.png")
            .unwrap()
            .unwrap();
        assert!(
            png.starts_with(b"\x89PNG\r\n\x1a\n"),
            "{name}: Metadata/plate_1.png is not a valid PNG"
        );
    }
}

#[test]
fn corpus_1_arachne_thin_walls() {
    let model = load_3mf(corpus_path("arachne_thin_walls.3mf")).expect("load arachne");
    assert_eq!(
        model.objects.len(),
        3,
        "expected stepped_fins, thin_ring, small_island"
    );
    let settings = model.settings.as_ref().expect("project settings");
    assert_eq!(settings.wall_generator, WallGenerator::Arachne);
    assert!(settings.detect_thin_wall, "detect_thin_wall should be on");
    assert!(
        settings.precise_outer_wall,
        "precise_outer_wall should be on"
    );
    assert!(
        (settings.elephant_foot_mm - 0.15).abs() < 1e-6,
        "elefant_foot_compensation={}",
        settings.elephant_foot_mm
    );

    let gcode = rust_slice_corpus_plate(&model, settings, 0).expect("slice arachne");
    let report = parse_gcode(&gcode);
    assert_golden_invariants("corpus_1_arachne_thin_walls", &gcode, &report);
    assert!(
        (58..=62).contains(&report.layer_changes),
        "expected ~60 layers for 12mm fins, got {}",
        report.layer_changes
    );
    assert!(
        (report.z_max - 12.0).abs() <= 0.25,
        "expected z_max ~12.0mm, got {}",
        report.z_max
    );
    for feat in ["Outer wall", "Inner wall", "Top surface", "Bottom surface"] {
        assert!(
            report.features.contains(feat),
            "arachne_thin_walls missing {feat}: {:?}",
            report.features
        );
    }
}

#[test]
fn corpus_2_modifiers_and_negatives() {
    let model = load_3mf(corpus_path("modifiers_and_negatives.3mf")).expect("load modifiers");
    assert_eq!(model.objects.len(), 1);
    let vols = &model.objects[0].volumes;
    assert_eq!(
        vols.len(),
        5,
        "expected base + modifier + negative + blocker + enforcer"
    );
    let types: Vec<VolumeType> = vols.iter().map(|v| v.volume_type).collect();
    for expected in [
        VolumeType::ModelPart,
        VolumeType::Modifier,
        VolumeType::Negative,
        VolumeType::SupportBlocker,
        VolumeType::SupportEnforcer,
    ] {
        assert!(
            types.contains(&expected),
            "missing volume subtype {expected:?}: {types:?}"
        );
    }
    let modifier = vols
        .iter()
        .find(|v| v.volume_type == VolumeType::Modifier)
        .expect("modifier volume");
    assert_eq!(
        modifier
            .config
            .get("sparse_infill_density")
            .map(String::as_str),
        Some("80%")
    );
    assert_eq!(
        modifier.config.get("wall_loops").map(String::as_str),
        Some("4")
    );
    assert_eq!(
        modifier
            .config
            .get("sparse_infill_pattern")
            .map(String::as_str),
        Some("gyroid")
    );

    let settings = model.settings.as_ref().expect("project settings");
    let mut full_vols = model.world_volumes_for_plate(0);
    ensure_on_bed_model_parts(&mut full_vols);

    // Slice full assembly
    let full_sliced = slice_volumes(&full_vols, settings).expect("slice full modifiers");
    let full_gcode = write_gcode(settings, &full_sliced).expect("write full gcode");
    let full_report = parse_gcode(&full_gcode);
    assert_golden_invariants(
        "corpus_2_modifiers_and_negatives",
        &full_gcode,
        &full_report,
    );
    assert!(
        full_report.features.contains("Support"),
        "expected Support on +X enforced overhang: {:?}",
        full_report.features
    );

    // Ablation checks: negative reduces extrusion weight; modifier increases extrusion weight!
    let mut no_support = settings.clone();
    no_support.enable_support = false;
    let base_only: Vec<ModelVolume> = full_vols
        .iter()
        .filter(|v| v.volume_type == VolumeType::ModelPart)
        .cloned()
        .collect();
    let base_plus_neg: Vec<ModelVolume> = full_vols
        .iter()
        .filter(|v| matches!(v.volume_type, VolumeType::ModelPart | VolumeType::Negative))
        .cloned()
        .collect();
    let base_plus_mod: Vec<ModelVolume> = full_vols
        .iter()
        .filter(|v| matches!(v.volume_type, VolumeType::ModelPart | VolumeType::Modifier))
        .cloned()
        .collect();

    let base_gcode = write_gcode(
        &no_support,
        &slice_volumes(&base_only, &no_support).unwrap(),
    )
    .unwrap();
    let neg_gcode = write_gcode(
        &no_support,
        &slice_volumes(&base_plus_neg, &no_support).unwrap(),
    )
    .unwrap();
    let mod_gcode = write_gcode(
        &no_support,
        &slice_volumes(&base_plus_mod, &no_support).unwrap(),
    )
    .unwrap();
    let base_e = parse_gcode(&base_gcode).total_extruded_mm;
    let neg_e = parse_gcode(&neg_gcode).total_extruded_mm;
    let mod_e = parse_gcode(&mod_gcode).total_extruded_mm;

    assert!(
        neg_e < base_e,
        "negative volume cutout must reduce extrusion: base={base_e:.1}mm neg={neg_e:.1}mm"
    );
    assert_eq!(
        count_hole_crossings(&neg_gcode, &[(158.0, 160.0)], 5.0, 0.5, 14.5),
        0,
        "negative cylindrical cutout must leave zero sparse infill inside the bore"
    );
    assert!(
        mod_e > base_e * 1.10,
        "80% gyroid + 4-wall modifier must increase extrusion: base={base_e:.1}mm mod={mod_e:.1}mm"
    );
}

#[test]
fn corpus_3_by_object_sequence() {
    let model = load_3mf(corpus_path("by_object_sequence.3mf")).expect("load by_object");
    assert_eq!(model.objects.len(), 4, "expected 4 sequential objects");
    let settings = model.settings.as_ref().expect("project settings");
    assert!(
        settings.print_sequence_by_object(),
        "expected print_sequence = by object, got {:?}",
        settings.print_sequence
    );

    let per_object = world_volumes_by_object_for_plate(&model, 0);
    assert_eq!(per_object.len(), 4);
    let cancel = AtomicBool::new(false);
    let results = slice_objects_parallel(&per_object, settings, &cancel, |_| {})
        .expect("parallel by-object slice");
    check_print_path_conflicts(&results).expect("well-spaced H2C objects must have zero conflicts");

    // Test both default writer (uses settings.printing_by_object_gcode if supported) and explicit options
    let gcode_default = write_gcode_for_objects(settings, &results).expect("write by-object gcode");
    let report = parse_gcode(&gcode_default);
    assert_golden_invariants("corpus_3_by_object_sequence", &gcode_default, &report);

    // Total layers across 8mm (40) + 11mm (55) + 14mm (70) + 20mm (100) = 265
    assert!(
        (260..=270).contains(&report.layer_changes),
        "expected ~265 sequential layers, got {}",
        report.layer_changes
    );

    // Verify shorter-first ordering & 3 Z-resets!
    let zs = extract_z_sequence(&gcode_default);
    let mut peaks = Vec::new();
    for w in zs.windows(2) {
        if w[1] + 1.0 < w[0] {
            peaks.push(w[0]);
        }
    }
    if let Some(&last) = zs.last() {
        peaks.push(last);
    }
    assert_eq!(
        peaks.len(),
        4,
        "expected 4 sequential object Z-runs (3 resets), got peaks={peaks:?}"
    );
    for pair in peaks.windows(2) {
        assert!(
            pair[0] <= pair[1] + 0.05,
            "by-object sequence must print shorter objects first: peaks={peaks:?}"
        );
    }
    for (got, want) in peaks.iter().zip([8.0, 11.0, 14.0, 20.0]) {
        assert!(
            (got - want).abs() <= 0.25,
            "object peak Z mismatch: got={got} want={want} (all peaks={peaks:?})"
        );
    }

    // Verify project_settings.config `printing_by_object_gcode` is parsed AND emitted
    // automatically by `write_gcode_for_objects` between all 4 objects (3 transitions)!
    assert!(
        settings
            .printing_by_object_gcode
            .contains("; BETWEEN_OBJECTS_MARKER"),
        "expected printing_by_object_gcode parsed from project_settings.config, got {:?}",
        settings.printing_by_object_gcode
    );
    let exec_part = gcode_default
        .split("; EXECUTABLE_BLOCK_START")
        .nth(1)
        .unwrap_or(&gcode_default);
    let marker_count = exec_part.matches("; BETWEEN_OBJECTS_MARKER").count();
    assert_eq!(
        marker_count, 3,
        "expected 3 automatic printing_by_object_gcode transitions between 4 objects, got {marker_count}"
    );
}

#[test]
fn corpus_4_h2c_dual_nozzle_vortek() {
    let model = load_3mf(corpus_path("h2c_dual_nozzle_vortek.3mf")).expect("load h2c_dual");
    let settings = model.settings.as_ref().expect("project settings");
    assert_eq!(settings.nozzle_count(), 2, "H2C must report 2 nozzles");
    assert_eq!(
        settings.filament_count, 4,
        "expected 4 configured filaments"
    );
    assert!(settings.enable_support);
    assert_eq!(settings.support_interface_filament, 2);
    assert!(settings.enable_prime_tower);
    assert!(settings.flush_into_infill);

    let gcode = rust_slice_corpus_plate(&model, settings, 0).expect("slice h2c_dual");
    let report = parse_gcode(&gcode);
    assert_golden_invariants("corpus_4_h2c_dual_nozzle_vortek", &gcode, &report);

    assert!(
        (86..=94).contains(&report.layer_changes),
        "expected ~90 layers for 18mm Vortek assembly, got {}",
        report.layer_changes
    );
    assert!(
        (report.z_max - 18.0).abs() <= 0.3,
        "expected z_max ~18mm, got {}",
        report.z_max
    );
    for feat in ["Outer wall", "Support", "Support interface", "Prime tower"] {
        assert!(
            report.features.contains(feat),
            "h2c_dual missing feature {feat}: {:?}",
            report.features
        );
    }
    let active_filaments = report
        .filament_weights_g
        .iter()
        .filter(|&&g| g > 0.01)
        .count();
    assert!(
        active_filaments >= 3,
        "H2C 4-filament Vortek assembly should extrude >=3 distinct filaments, got {:?}",
        report.filament_weights_g
    );

    // Verify H2C dual-nozzle slice_info.config `<nozzle>` metadata via real CLI --export-gcode-3mf
    let run = OracleRunDir::new("h2c-vortek-pkg");
    let pkg_path = run.path().join("h2c_vortek.gcode.3mf");
    let cli_out = std::process::Command::new(env!("CARGO_BIN_EXE_elysian-cli"))
        .arg("slice")
        .arg(corpus_path("h2c_dual_nozzle_vortek.3mf"))
        .arg("--cpu")
        .arg("--export-gcode-3mf")
        .arg(&pkg_path)
        .output()
        .expect("spawn elysian-cli for H2C .gcode.3mf");
    assert!(
        cli_out.status.success(),
        "elysian-cli --export-gcode-3mf failed: {}",
        String::from_utf8_lossy(&cli_out.stderr)
    );
    let pkg = std::fs::read(&pkg_path).expect("read .gcode.3mf");
    let slice_info = String::from_utf8(
        read_3mf_entry(&pkg, "Metadata/slice_info.config")
            .unwrap()
            .expect("slice_info.config"),
    )
    .unwrap();
    assert!(
        slice_info.contains("O1C2") && slice_info.contains("nozzle"),
        "H2C slice_info.config missing O1C2 / nozzle metadata: {slice_info}"
    );
}

#[test]
fn corpus_5_bridges_overhangs_ironing() {
    let model = load_3mf(corpus_path("bridges_overhangs_ironing.3mf")).expect("load bridges");
    assert_eq!(model.objects.len(), 4, "expected 4 feature parts");
    let settings = model.settings.as_ref().expect("project settings");
    assert!(
        settings.enable_arc_fitting,
        "enable_arc_fitting should be on"
    );

    // Verify per-object overrides parsed cleanly
    let find_obj = |name: &str| {
        model
            .objects
            .iter()
            .find(|o| o.name == name)
            .unwrap_or_else(|| panic!("missing object {name}"))
    };
    assert_eq!(
        find_obj("part_a_ironing").volumes[0]
            .config
            .get("ironing_type")
            .and_then(|s| IroningType::from_name(s)),
        Some(IroningType::TopSurfaces)
    );
    assert_eq!(
        find_obj("part_b_fuzzy_skin").volumes[0]
            .config
            .get("fuzzy_skin")
            .and_then(|s| FuzzySkinType::from_name(s)),
        Some(FuzzySkinType::External)
    );
    assert_eq!(
        find_obj("part_c_scarf_arc_cyl").volumes[0]
            .config
            .get("seam_slope_type")
            .and_then(|s| SeamScarfType::from_name(s)),
        Some(SeamScarfType::All)
    );

    let gcode = rust_slice_corpus_plate(&model, settings, 0).expect("slice bridges");
    let report = parse_gcode(&gcode);
    assert_golden_invariants("corpus_5_bridges_overhangs_ironing", &gcode, &report);

    assert!(
        (60..=64).contains(&report.layer_changes),
        "expected ~62 layers for 12.4mm bridge/overhang, got {}",
        report.layer_changes
    );
    for feat in ["Top surface", "Ironing", "Bridge", "Overhang wall"] {
        assert!(
            report.features.contains(feat),
            "bridges_overhangs_ironing missing feature {feat}: {:?}",
            report.features
        );
    }
    let arcs = count_arc_commands(&gcode);
    assert!(
        arcs >= 50,
        "curved cylinder with enable_arc_fitting=1 must emit G2/G3 arcs, got {arcs}"
    );
}

#[test]
fn corpus_6_multiplate_adaptive_lh() {
    let model = load_3mf(corpus_path("multiplate_adaptive_lh.3mf")).expect("load multiplate");
    assert_eq!(model.plates.len(), 3, "expected 3 plates");
    let settings = model.settings.as_ref().expect("project settings");
    assert_eq!(settings.skirt_height, 2);
    assert_eq!(settings.skirt_loops, 2);

    // ---- Plate 1: Adaptive LH Dome + Outer+Inner Brim + 2-layer Skirt ----
    let dome_obj = &model.objects[0];
    let dome_profile = dome_obj
        .layer_height_profile()
        .expect("Plate 1 dome must carry layer_height_profile");
    assert!(
        dome_profile.knots.len() >= 4,
        "expected >=4 adaptive LH knots, got {}",
        dome_profile.knots.len()
    );
    assert_eq!(
        dome_obj.volumes[0]
            .config
            .get("brim_type")
            .and_then(|s| BrimType::from_name(s)),
        Some(BrimType::OuterAndInner)
    );
    let p1_gcode = rust_slice_corpus_plate(&model, settings, 0).expect("slice plate 1");
    let p1_report = parse_gcode(&p1_gcode);
    assert_golden_invariants("corpus_6_plate_1_adaptive_dome", &p1_gcode, &p1_report);
    let p1_heights = distinct_layer_heights(&p1_gcode);
    assert!(
        p1_heights.len() >= 4,
        "Plate 1 adaptive dome must emit multiple distinct variable layer heights, got {p1_heights:?}"
    );
    assert!(
        p1_report.layer_changes > 75,
        "Plate 1 adaptive dome (0.24->0.08mm) should have >75 layers (uniform 0.2mm is 70), got {}",
        p1_report.layer_changes
    );
    assert!(
        p1_report.features.contains("Brim"),
        "Plate 1 missing Brim: {:?}",
        p1_report.features
    );
    assert!(
        p1_report.features.contains("Skirt"),
        "Plate 1 missing Skirt: {:?}",
        p1_report.features
    );
    assert!(
        !p1_report.features.contains("Prime tower"),
        "Plate 1 (single-filament dome) must NOT emit a prime tower: {:?}",
        p1_report.features
    );

    // Verify canonical Bambu Studio `Metadata/layer_heights_profile.txt` is present and round-trips
    let raw_bytes = std::fs::read(corpus_path("multiplate_adaptive_lh.3mf")).unwrap();
    let lhp_entry = read_3mf_entry(&raw_bytes, "Metadata/layer_heights_profile.txt")
        .unwrap()
        .expect("multiplate_adaptive_lh.3mf must include Metadata/layer_heights_profile.txt");
    assert!(
        String::from_utf8_lossy(&lhp_entry).contains("object_id=1|"),
        "Metadata/layer_heights_profile.txt missing object_id=1|"
    );
    let saved_mp = write_project_3mf_bytes(&model, &Default::default(), &[], None).unwrap();
    let saved_lhp = read_3mf_entry(&saved_mp, "Metadata/layer_heights_profile.txt")
        .unwrap()
        .expect("write_project_3mf_bytes must emit Metadata/layer_heights_profile.txt");
    assert!(
        String::from_utf8_lossy(&saved_lhp).contains("object_id=1|"),
        "round-tripped Metadata/layer_heights_profile.txt missing object_id=1|"
    );

    // ---- Plate 2: 3-Layer Raft + Classic Normal Supports + Gap infill + Lightning ----
    let p2_obj = &model.objects[1];
    assert_eq!(
        p2_obj.volumes[0]
            .config
            .get("raft_layers")
            .map(String::as_str),
        Some("3")
    );
    assert_eq!(
        p2_obj.volumes[0]
            .config
            .get("sparse_infill_pattern")
            .and_then(|s| InfillPattern::from_name(s)),
        Some(InfillPattern::Lightning)
    );
    let p2_gcode = rust_slice_corpus_plate(&model, settings, 1).expect("slice plate 2");
    let p2_report = parse_gcode(&p2_gcode);
    assert_golden_invariants("corpus_6_plate_2_raft_support", &p2_gcode, &p2_report);
    assert!(
        p2_report.z_max > 18.2,
        "Plate 2 3-layer raft must lift 18mm bracket above 18.2mm, got z_max={}",
        p2_report.z_max
    );
    for feat in ["Support", "Support interface"] {
        assert!(
            p2_report.features.contains(feat),
            "Plate 2 missing {feat}: {:?}",
            p2_report.features
        );
    }
    assert!(
        !p2_report.features.contains("Prime tower"),
        "Plate 2 (single-filament bracket) must NOT emit a prime tower: {:?}",
        p2_report.features
    );

    // ---- Plate 3: Painted Cube (paint_color, paint_supports, paint_seam) ----
    let p3_vol = &model.objects[2].volumes[0];
    let paint_slots: BTreeSet<u8> = p3_vol
        .triangle_color
        .iter()
        .filter_map(|hex| decode_bambu_paint_color(hex))
        .collect();
    assert_eq!(
        paint_slots,
        BTreeSet::from([1, 2, 3]),
        "Plate 3 painted cube must decode paint_color slots 1/2/3 from 4/8/0C, got {paint_slots:?}"
    );
    assert!(
        p3_vol.triangle_support.contains(&TrianglePaint::Enforcer)
            && p3_vol.triangle_support.contains(&TrianglePaint::Blocker),
        "Plate 3 must carry both paint_supports Enforcer and Blocker"
    );
    assert!(
        p3_vol.triangle_seam.contains(&TrianglePaint::Enforcer)
            && p3_vol.triangle_seam.contains(&TrianglePaint::Blocker),
        "Plate 3 must carry both paint_seam Enforcer and Blocker"
    );

    let p3_gcode = rust_slice_corpus_plate(&model, settings, 2).expect("slice plate 3");
    let p3_report = parse_gcode(&p3_gcode);
    assert_golden_invariants("corpus_6_plate_3_painted_cube", &p3_gcode, &p3_report);
    assert!(
        (95..=105).contains(&p3_report.layer_changes),
        "Plate 3 20mm painted cube should have ~100 layers, got {}",
        p3_report.layer_changes
    );
    let p3_active_fils = p3_report
        .filament_weights_g
        .iter()
        .filter(|&&g| g > 0.05)
        .count();
    assert!(
        p3_active_fils >= 2,
        "Plate 3 painted cube should extrude multiple filaments, got {:?}",
        p3_report.filament_weights_g
    );
}

#[test]
fn corpus_7_infill_patterns_matrix() {
    let model = load_3mf(corpus_path("infill_patterns_matrix.3mf")).expect("load infill matrix");
    assert_eq!(model.objects.len(), 8, "expected 8 infill coupon objects");
    let settings = model.settings.as_ref().expect("project settings");
    assert!(
        settings.enable_pressure_advance && settings.pressure_advance > 0.0,
        "expected pressure advance enabled"
    );

    let parsed_patterns: Vec<InfillPattern> = model
        .objects
        .iter()
        .filter_map(|o| {
            o.volumes[0]
                .config
                .get("sparse_infill_pattern")
                .and_then(|s| InfillPattern::from_name(s))
        })
        .collect();
    for expected in [
        InfillPattern::Gyroid,
        InfillPattern::Grid,
        InfillPattern::Rectilinear,
        InfillPattern::Cubic,
        InfillPattern::Triangles,
        InfillPattern::Honeycomb,
        InfillPattern::CrossHatch,
        InfillPattern::AdaptiveCubic,
    ] {
        assert!(
            parsed_patterns.contains(&expected),
            "infill matrix missing pattern {expected:?}: {parsed_patterns:?}"
        );
    }

    let gcode = rust_slice_corpus_plate(&model, settings, 0).expect("slice infill matrix");
    let report = parse_gcode(&gcode);
    assert_golden_invariants("corpus_7_infill_patterns_matrix", &gcode, &report);
    assert!(
        (38..=42).contains(&report.layer_changes),
        "expected ~40 layers for 8mm coupons, got {}",
        report.layer_changes
    );
    assert!(
        report.features.contains("Sparse infill"),
        "expected Sparse infill feature"
    );
    assert!(
        count_m900_commands(&gcode) >= 1,
        "enable_pressure_advance=1 must emit M900 command"
    );

    // Verify ZERO sparse infill extrusion segments cross any of the 8 central holes (R=3.0mm; check inner R=2.0mm)
    let centers = [
        (105.0, 135.0),
        (145.0, 135.0),
        (185.0, 135.0),
        (225.0, 135.0),
        (105.0, 185.0),
        (145.0, 185.0),
        (185.0, 185.0),
        (225.0, 185.0),
    ];
    let hole_crossings = count_hole_crossings(&gcode, &centers, 2.0, 0.5, 7.5);
    assert_eq!(
        hole_crossings, 0,
        "sparse infill must never extrude across central coupon holes (found {hole_crossings} crossing segments)"
    );
}

#[test]
fn corpus_8_roundtrip_project_meta() {
    let path = corpus_path("roundtrip_project_meta.3mf");
    let loaded = load_project_3mf(&path).expect("load roundtrip project");

    // Verify rich metadata
    assert_eq!(loaded.meta.title, "Elysian Round-Trip Reference Project");
    assert_eq!(loaded.meta.author, "Elysian Corpus Team");
    assert_eq!(loaded.meta.license, "Apache-2.0");
    assert!(loaded.meta.description.contains("lossless 3MF metadata"));
    assert!(loaded.meta.notes.contains("30deg Z rotation"));

    // Verify 4 custom filament slots
    assert_eq!(loaded.filament_slots.len(), 4);
    let colors: Vec<&str> = loaded
        .filament_slots
        .iter()
        .map(|s| s.color.as_str())
        .collect();
    assert_eq!(colors, vec!["#E63946", "#2A9D8F", "#E9C46A", "#264653"]);

    // Verify PNG thumbnail
    let thumb = loaded
        .thumbnail_png
        .as_ref()
        .expect("Metadata/plate_1.png thumbnail");
    assert!(thumb.starts_with(b"\x89PNG\r\n\x1a\n"));

    // Verify non-destructive transform (non-identity rotation + scale + translation)
    let orig_aabb = loaded
        .model
        .mesh_for_plate(0)
        .expect("plate 1 mesh")
        .aabb()
        .expect("aabb");
    assert!(
        (orig_aabb.size().z - 12.0).abs() < 0.05,
        "L-block height should be 12mm, got {}",
        orig_aabb.size().z
    );
    // Unrotated unscaled width is 20x12; with 1.15x XY scale and 30° rotation, X/Y span > 22mm
    assert!(
        orig_aabb.size().x > 21.0 && orig_aabb.size().y > 18.0,
        "expected rotated+scaled XY extent > 21x18, got {:?}",
        orig_aabb.size()
    );

    // Lossless Load -> Save -> Reload round-trip!
    let saved_bytes = write_project_3mf_bytes(
        &loaded.model,
        &loaded.meta,
        &loaded.filament_slots,
        loaded.thumbnail_png.as_deref(),
    )
    .expect("write project 3mf");
    let reloaded = load_project_3mf_bytes(&saved_bytes).expect("reload project 3mf");

    assert_eq!(
        reloaded.meta, loaded.meta,
        "ProjectMeta3mf must round-trip losslessly"
    );
    assert_eq!(
        reloaded.filament_slots, loaded.filament_slots,
        "4 filament slots must round-trip losslessly"
    );
    assert_eq!(
        reloaded.thumbnail_png, loaded.thumbnail_png,
        "PNG thumbnail must round-trip byte-for-byte"
    );
    let reloaded_aabb = reloaded
        .model
        .mesh_for_plate(0)
        .expect("reloaded plate 1 mesh")
        .aabb()
        .expect("reloaded aabb");
    assert!(
        (reloaded_aabb.min - orig_aabb.min).length() < 0.05
            && (reloaded_aabb.max - orig_aabb.max).length() < 0.05,
        "world AABB must survive round-trip: orig={orig_aabb:?} reloaded={reloaded_aabb:?}"
    );

    // Slice reloaded model cleanly
    let settings = reloaded.model.settings.as_ref().expect("reloaded settings");
    let gcode = rust_slice_corpus_plate(&reloaded.model, settings, 0).expect("slice reloaded");
    let report = parse_gcode(&gcode);
    assert_golden_invariants("corpus_8_roundtrip_project_meta", &gcode, &report);
    assert!((58..=62).contains(&report.layer_changes));
}

// ============================================================================
// Head-to-Head C++ Bambu Studio Differential Comparison (all 8 fixtures / 10 plates)
// ============================================================================

struct DiffCase {
    label: &'static str,
    file: &'static str,
    plate: u32,
    layer_slop: usize,
    z_slop: f64,
    wt_lo: f64,
    wt_hi: f64,
    time_lo: f64,
    time_hi: f64,
    required_features: &'static [&'static str],
}

fn check_diff_case(bin: &std::path::Path, case: &DiffCase) -> Result<(), String> {
    let path = corpus_path(case.file);
    let model = load_3mf(&path).map_err(|e| format!("[{}] load: {e}", case.label))?;
    let settings = model
        .settings
        .clone()
        .ok_or_else(|| format!("[{}] missing settings", case.label))?;
    let plate_zero = (case.plate - 1) as usize;

    let rs_gcode = rust_slice_corpus_plate(&model, &settings, plate_zero)
        .map_err(|e| format!("[{}] rust slice failed: {e}", case.label))?;
    let run = OracleRunDir::new(case.label);
    let cpp_dir = run.path().join("cpp_out");
    let cpp_data = run.path().join("cpp_data");
    let _ = std::fs::create_dir_all(&cpp_dir);
    let _ = std::fs::create_dir_all(&cpp_data);
    std::fs::write(run.path().join("rs.gcode"), &rs_gcode).unwrap();

    let cpp_gcode = run_cpp_slice_3mf(bin, &cpp_dir, &cpp_data, &path, case.plate)
        .map_err(|e| format!("[{}] C++ Bambu Studio failed:\n{e}", case.label))?;

    let rs = parse_gcode(&rs_gcode);
    let cpp = parse_gcode(&cpp_gcode);

    let cpp_layers = cpp
        .total_layer_number
        .map(|n| n as usize)
        .unwrap_or(cpp.layer_changes);
    eprintln!(
        "[diff {:<26}] RS: L={:<3} Z={:<5.2} wt={:<6.2}g t={:<6.0}s w={:<3} tc={:<3} m620={}/{} unexp={} | CPP: L={:<3} Z={:<5.2} wt={:<6.2}g t={:<6.0}s w={:<3} tc={:<3} m620={}/{}",
        case.label,
        rs.layer_changes,
        rs.z_max,
        rs.filament_g.unwrap_or(0.0),
        rs.estimated_seconds.unwrap_or(0.0),
        rs.wipe_count,
        rs.toolchange_commands,
        rs.m620_count,
        rs.m621_count,
        rs.unexpanded_placeholders,
        cpp_layers,
        cpp.z_max,
        cpp.filament_g.unwrap_or(0.0),
        cpp.estimated_seconds.unwrap_or(0.0),
        cpp.wipe_count,
        cpp.toolchange_commands,
        cpp.m620_count,
        cpp.m621_count,
    );

    assert_golden_invariants(case.label, &rs_gcode, &rs);

    let mut errs = Vec::new();
    let layer_diff = rs.layer_changes.abs_diff(cpp_layers);
    if layer_diff > case.layer_slop {
        errs.push(format!(
            "[{}] layer count diverged: rs={} cpp={} (diff={} > slop={})",
            case.label, rs.layer_changes, cpp_layers, layer_diff, case.layer_slop
        ));
    }
    if (rs.z_max - cpp.z_max).abs() > case.z_slop {
        errs.push(format!(
            "[{}] z_max diverged: rs={:.2} cpp={:.2} (slop={:.2})",
            case.label, rs.z_max, cpp.z_max, case.z_slop
        ));
    }
    if let (Some(rs_g), Some(cpp_g)) = (rs.filament_g, cpp.filament_g) {
        if cpp_g > 0.05 {
            let ratio = rs_g / cpp_g.max(1e-6);
            if !(case.wt_lo..=case.wt_hi).contains(&ratio) {
                errs.push(format!(
                    "[{}] weight [g] diverged: rust={rs_g:.2} cpp={cpp_g:.2} (ratio={ratio:.3}, allowed {:.2}..={:.2})",
                    case.label, case.wt_lo, case.wt_hi
                ));
            }
        }
    }
    if let (Some(rs_s), Some(cpp_s)) = (rs.estimated_seconds, cpp.estimated_seconds) {
        if cpp_s > 10.0 {
            let ratio = rs_s / cpp_s.max(1e-6);
            if !(case.time_lo..=case.time_hi).contains(&ratio) {
                errs.push(format!(
                    "[{}] time [s] diverged: rust={rs_s:.2} cpp={cpp_s:.2} (ratio={ratio:.3}, allowed {:.2}..={:.2})",
                    case.label, case.time_lo, case.time_hi
                ));
            }
        }
    }
    for &feat in case.required_features {
        if cpp.features.contains(feat) && !rs.features.contains(feat) {
            errs.push(format!(
                "[{}] C++ emitted feature {feat:?} but Rust did not (RS={:?}, CPP={:?})",
                case.label, rs.features, cpp.features
            ));
        }
    }
    if errs.is_empty() {
        Ok(())
    } else {
        Err(errs.join("\n"))
    }
}

#[test]
fn corpus_diff_all_8_against_cpp_bambu_studio() {
    let Some(bin) = bambu_studio_or_skip() else {
        return;
    };

    let cases = [
        DiffCase {
            label: "1_arachne_thin_walls",
            file: "arachne_thin_walls.3mf",
            plate: 1,
            layer_slop: 2,
            z_slop: 0.4,
            wt_lo: 0.65,
            wt_hi: 1.45,
            time_lo: 0.50,
            time_hi: 1.60,
            required_features: &["Outer wall", "Inner wall", "Top surface", "Bottom surface"],
        },
        DiffCase {
            label: "2_modifiers_and_negatives",
            file: "modifiers_and_negatives.3mf",
            plate: 1,
            layer_slop: 35, // C++ independent_support_layer_height adds intermediate support layers
            z_slop: 0.4,
            wt_lo: 0.70,
            wt_hi: 1.35,
            time_lo: 0.50,
            time_hi: 1.50,
            required_features: &[
                "Outer wall",
                "Sparse infill",
                "Support",
                "Support interface",
            ],
        },
        DiffCase {
            label: "3_by_object_sequence",
            file: "by_object_sequence.3mf",
            plate: 1,
            layer_slop: 8,
            z_slop: 0.4,
            wt_lo: 0.80,
            wt_hi: 1.25,
            time_lo: 0.55,
            time_hi: 1.50,
            required_features: &["Outer wall", "Inner wall", "Sparse infill", "Top surface"],
        },
        DiffCase {
            label: "4_h2c_dual_nozzle_vortek",
            file: "h2c_dual_nozzle_vortek.3mf",
            plate: 1,
            layer_slop: 6,
            z_slop: 0.4,
            wt_lo: 0.65,
            wt_hi: 1.45,
            time_lo: 0.45,
            time_hi: 1.60,
            required_features: &["Outer wall", "Support", "Support interface", "Prime tower"],
        },
        DiffCase {
            label: "5_bridges_overhangs_iron",
            file: "bridges_overhangs_ironing.3mf",
            plate: 1,
            layer_slop: 3,
            z_slop: 0.4,
            wt_lo: 0.75,
            wt_hi: 1.30,
            time_lo: 0.50,
            time_hi: 1.50,
            required_features: &[
                "Outer wall",
                "Top surface",
                "Ironing",
                "Bridge",
                "Overhang wall",
            ],
        },
        DiffCase {
            label: "6_multiplate_p1_adaptive",
            file: "multiplate_adaptive_lh.3mf",
            plate: 1,
            layer_slop: 5,
            z_slop: 0.4,
            wt_lo: 0.80,
            wt_hi: 1.25,
            time_lo: 0.70,
            time_hi: 1.35,
            required_features: &["Outer wall", "Brim", "Skirt"],
        },
        DiffCase {
            label: "6_multiplate_p2_raft_sup",
            file: "multiplate_adaptive_lh.3mf",
            plate: 2,
            layer_slop: 45, // C++ independent support layers
            z_slop: 0.8,
            wt_lo: 0.75,
            wt_hi: 1.25,
            time_lo: 0.70,
            time_hi: 1.35,
            required_features: &["Outer wall", "Support", "Support interface"],
        },
        DiffCase {
            label: "6_multiplate_p3_painted",
            file: "multiplate_adaptive_lh.3mf",
            plate: 3,
            layer_slop: 5,
            z_slop: 0.4,
            wt_lo: 0.70,
            wt_hi: 1.30,
            time_lo: 0.65,
            time_hi: 1.35,
            required_features: &["Outer wall", "Prime tower"],
        },
        DiffCase {
            label: "7_infill_patterns_matrix",
            file: "infill_patterns_matrix.3mf",
            plate: 1,
            layer_slop: 3,
            z_slop: 0.4,
            wt_lo: 0.75,
            wt_hi: 1.30,
            time_lo: 0.50,
            time_hi: 1.55,
            required_features: &["Outer wall", "Inner wall", "Sparse infill", "Top surface"],
        },
        DiffCase {
            label: "8_roundtrip_project_meta",
            file: "roundtrip_project_meta.3mf",
            plate: 1,
            layer_slop: 3,
            z_slop: 0.4,
            wt_lo: 0.80,
            wt_hi: 1.25,
            time_lo: 0.50,
            time_hi: 1.55,
            required_features: &["Outer wall", "Inner wall", "Sparse infill", "Top surface"],
        },
    ];

    let mut failures = Vec::new();
    for case in &cases {
        if let Err(err) = check_diff_case(&bin, case) {
            failures.push(err);
        }
    }
    assert!(
        failures.is_empty(),
        "C++ Bambu Studio differential mismatches:\n{}",
        failures.join("\n")
    );
}
