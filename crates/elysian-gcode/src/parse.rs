//! Read G-code comments and moves for tests and the C++ golden oracle.

use std::collections::{BTreeMap, BTreeSet};

const MAX_DIAGNOSTIC_SAMPLES: usize = 20;

/// Count layer-change comments without double-counting `; CHANGE_LAYER` + `;LAYER:`.
pub fn layer_stats(gcode: &str) -> LayerStats {
    let report = parse_gcode(gcode);
    LayerStats {
        layer_comments: report.layer_changes,
        unique_z: report.unique_z,
    }
}

#[derive(Debug, Clone, Copy)]
pub struct LayerStats {
    pub layer_comments: usize,
    pub unique_z: usize,
}

/// Strict G-code syntax and safety validation findings.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GcodeValidation {
    pub non_finite_coords: Vec<String>,
    pub non_positive_feedrates: Vec<String>,
    pub unbalanced_wipes: Vec<String>,
    pub unbalanced_m620: Vec<String>,
    pub e_mode_inconsistencies: Vec<String>,
}

impl GcodeValidation {
    /// Returns `true` when zero syntax or safety violations were found.
    pub fn is_valid(&self) -> bool {
        self.non_finite_coords.is_empty()
            && self.non_positive_feedrates.is_empty()
            && self.unbalanced_wipes.is_empty()
            && self.unbalanced_m620.is_empty()
            && self.e_mode_inconsistencies.is_empty()
    }

    /// Panics with a diagnostic summary if any validation invariant failed.
    pub fn assert_valid(&self) {
        assert!(
            self.is_valid(),
            "G-code syntax/safety validation failed:\n\
             - non_finite_coords ({}): {:?}\n\
             - non_positive_feedrates ({}): {:?}\n\
             - unbalanced_wipes ({}): {:?}\n\
             - unbalanced_m620 ({}): {:?}\n\
             - e_mode_inconsistencies ({}): {:?}",
            self.non_finite_coords.len(),
            self.non_finite_coords,
            self.non_positive_feedrates.len(),
            self.non_positive_feedrates,
            self.unbalanced_wipes.len(),
            self.unbalanced_wipes,
            self.unbalanced_m620.len(),
            self.unbalanced_m620,
            self.e_mode_inconsistencies.len(),
            self.e_mode_inconsistencies,
        );
    }
}

/// Validate G-code syntax and safety invariants (finite coords, positive `F`,
/// balanced `WIPE_START`/`WIPE_END`, balanced `M620`/`M621`, `M82`/`M83` mode consistency).
pub fn validate_gcode(gcode: &str) -> GcodeValidation {
    parse_gcode(gcode).validation
}

/// Structured view of G-code for comparing the rewrite to C++ Bambu Studio.
#[derive(Debug, Clone)]
pub struct GcodeReport {
    pub layer_changes: usize,
    pub unique_z: usize,
    pub z_min: f64,
    pub z_max: f64,
    pub max_e: f64,
    pub total_extruded_mm: f64,
    pub total_layer_number: Option<u32>,
    pub features: BTreeSet<String>,
    pub estimated_seconds: Option<f64>,
    pub filament_g: Option<f64>,
    pub filament_weights_g: Vec<f64>,
    pub filament_lengths_mm: Vec<f64>,
    pub total_filament_mm: Option<f64>,
    pub wipe_count: usize,
    pub wipe_end_count: usize,
    pub retraction_count: usize,
    pub z_hop_count: usize,
    pub m106_count: usize,
    pub m107_count: usize,
    pub m204_count: usize,
    pub toolchange_commands: usize,
    pub m620_count: usize,
    pub m621_count: usize,
    pub object_layer_count: usize,
    pub support_only_layer_count: usize,
    pub unexpanded_placeholders: usize,
    pub unexpanded_placeholder_lines: Vec<String>,
    pub validation: GcodeValidation,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExtrusionMode {
    Absolute,
    Relative,
}

pub fn parse_gcode(gcode: &str) -> GcodeReport {
    let mut change_layer = 0usize;
    let mut layer_colon = 0usize;
    let mut layer_z = Vec::new();
    let mut pending_layer_z: Option<f64> = None;
    let mut in_layer_header = false;
    let mut current_layer_z: Option<f64> = None;
    let mut current_layer_has_object = false;
    let mut current_layer_has_support = false;
    let mut in_layer = false;
    let mut object_layer_count = 0usize;
    let mut support_only_layer_count = 0usize;

    let mut max_e = 0.0_f64;
    let mut total_extruded_mm = 0.0_f64;
    let mut current_e = 0.0_f64;
    let mut e_mode = ExtrusionMode::Absolute;
    let mut need_g92_after_m82 = false;
    let mut in_retract = false;

    let mut current_z = 0.0_f64;
    let mut z_lifted_in_layer = false;
    let mut z_hop_count = 0usize;
    let mut in_toolchange_block = false;

    let mut features = BTreeSet::new();
    let mut total_layer_number = None;
    let mut max_z_height = None;
    let mut estimated_seconds = None;
    let mut filament_g = None;
    let mut filament_weights_g: Vec<f64> = Vec::new();
    let mut filament_lengths_mm: Vec<f64> = Vec::new();
    let mut total_filament_mm = None;

    let mut wipe_count = 0usize;
    let mut wipe_end_count = 0usize;
    let mut wipe_depth = 0usize;
    let mut retraction_count = 0usize;
    let mut m106_count = 0usize;
    let mut m107_count = 0usize;
    let mut m204_count = 0usize;
    let mut toolchange_commands = 0usize;
    let mut m620_count = 0usize;
    let mut m621_count = 0usize;
    let mut m620_depth = 0usize;
    let mut unexpanded_placeholders = 0usize;
    let mut unexpanded_placeholder_lines = Vec::new();
    let mut validation = GcodeValidation::default();

    let mut in_exec = false;
    let mut seen_exec_marker = false;

    let flush_layer_kind =
        |has_obj: &mut bool, has_sup: &mut bool, obj_cnt: &mut usize, sup_cnt: &mut usize| {
            if *has_obj {
                *obj_cnt += 1;
            } else if *has_sup {
                *sup_cnt += 1;
            }
            *has_obj = false;
            *has_sup = false;
        };

    for (line_idx, line) in gcode.lines().enumerate() {
        let line_no = line_idx + 1;
        let trimmed = line.trim();
        if trimmed == "; EXECUTABLE_BLOCK_START" {
            in_exec = true;
            seen_exec_marker = true;
            continue;
        }
        if trimmed == "; EXECUTABLE_BLOCK_END" {
            in_exec = false;
            continue;
        }
        if trimmed == "; WIPE_START" {
            wipe_count += 1;
            if wipe_depth > 0 {
                push_capped(
                    &mut validation.unbalanced_wipes,
                    format!("line {line_no}: nested `; WIPE_START`"),
                );
            }
            wipe_depth += 1;
            continue;
        }
        if trimmed == "; WIPE_END" {
            wipe_end_count += 1;
            if wipe_depth == 0 {
                push_capped(
                    &mut validation.unbalanced_wipes,
                    format!("line {line_no}: stray `; WIPE_END` without `; WIPE_START`"),
                );
            } else {
                wipe_depth -= 1;
            }
            continue;
        }

        let exec_active = in_exec || !seen_exec_marker;
        if exec_active && !trimmed.is_empty() && !trimmed.starts_with(';') {
            let (cmd, inline_comment) = match trimmed.split_once(';') {
                Some((c, comment)) => (c.trim(), comment.trim()),
                None => (trimmed, ""),
            };
            if !cmd.is_empty() {
                let placeholder_hits = count_unexpanded_placeholders(cmd);
                if placeholder_hits > 0 {
                    unexpanded_placeholders += placeholder_hits;
                    push_capped(
                        &mut unexpanded_placeholder_lines,
                        format!("line {line_no}: {cmd}"),
                    );
                }

                let mut tokens = cmd.split_whitespace();
                let first_tok = tokens.next().unwrap_or("");
                let rest_tokens: Vec<&str> = tokens.collect();

                // Check for contradictory M82 + M83 on the same line.
                let has_m82 = first_tok == "M82" || rest_tokens.contains(&"M82");
                let has_m83 = first_tok == "M83" || rest_tokens.contains(&"M83");
                if has_m82 && has_m83 {
                    push_capped(
                        &mut validation.e_mode_inconsistencies,
                        format!("line {line_no}: both M82 and M83 on one line: {cmd}"),
                    );
                }

                match first_tok {
                    "M82" => {
                        if e_mode == ExtrusionMode::Relative {
                            need_g92_after_m82 = true;
                        }
                        e_mode = ExtrusionMode::Absolute;
                    }
                    "M83" => {
                        e_mode = ExtrusionMode::Relative;
                        need_g92_after_m82 = false;
                    }
                    "G92" => {
                        let upper = cmd.to_ascii_uppercase();
                        if let Some(e_val) = parse_axis(&upper, b'E') {
                            current_e = e_val;
                            in_retract = false;
                            need_g92_after_m82 = false;
                        }
                        validate_numeric_tokens(&rest_tokens, false, line_no, cmd, &mut validation);
                    }
                    "G10" => {
                        if !in_retract {
                            retraction_count += 1;
                            in_retract = true;
                        }
                    }
                    "G11" => {
                        in_retract = false;
                    }
                    "M106" => m106_count += 1,
                    "M107" => m107_count += 1,
                    "M204" => {
                        m204_count += 1;
                        validate_numeric_tokens(&rest_tokens, false, line_no, cmd, &mut validation);
                    }
                    "M620" => {
                        // Filament-change start brackets have an `S...` parameter
                        // (`M620 S0A`, `M620 S255`, `M620 S65535`). Single-shot config
                        // commands like `M620 M`, `M620 N`, `M620 T0`, `M620 D0`,
                        // `M620 O1` are not toolchange brackets.
                        let is_bracket = rest_tokens.iter().any(|t| t.starts_with('S'));
                        if is_bracket {
                            m620_count += 1;
                            if m620_depth > 0 {
                                push_capped(
                                    &mut validation.unbalanced_m620,
                                    format!("line {line_no}: nested M620 S bracket: {cmd}"),
                                );
                            }
                            m620_depth += 1;
                            in_toolchange_block = true;
                        }
                    }
                    "M621" => {
                        m621_count += 1;
                        if m620_depth == 0 {
                            push_capped(
                                &mut validation.unbalanced_m620,
                                format!("line {line_no}: stray M621 without M620 S: {cmd}"),
                            );
                        } else {
                            m620_depth -= 1;
                            if m620_depth == 0 {
                                in_toolchange_block = false;
                            }
                        }
                    }
                    "G0" | "G1" | "G2" | "G3" => {
                        validate_numeric_tokens(&rest_tokens, true, line_no, cmd, &mut validation);
                        let upper = cmd.to_ascii_uppercase();
                        if let Some(z_val) = parse_axis(&upper, b'Z') {
                            if !in_layer_header && !in_toolchange_block && in_layer {
                                let explicit_lift = inline_comment.contains("lift Z");
                                if explicit_lift
                                    || (current_layer_z.is_some_and(|lz| z_val > lz + 1e-3)
                                        && z_val > current_z + 1e-4
                                        && !z_lifted_in_layer)
                                {
                                    z_hop_count += 1;
                                    z_lifted_in_layer = true;
                                } else if current_layer_z.is_some_and(|lz| z_val <= lz + 1e-3) {
                                    z_lifted_in_layer = false;
                                }
                            } else {
                                z_lifted_in_layer = false;
                            }
                            current_z = z_val;
                        }
                        if let Some(e_val) = parse_axis(&upper, b'E') {
                            if e_val > max_e {
                                max_e = e_val;
                            }
                            if e_mode == ExtrusionMode::Absolute && need_g92_after_m82 {
                                push_capped(
                                    &mut validation.e_mode_inconsistencies,
                                    format!(
                                        "line {line_no}: extrude in M82 mode after M83 without G92 E reset: {cmd}"
                                    ),
                                );
                                need_g92_after_m82 = false;
                            }
                            let delta_e = match e_mode {
                                ExtrusionMode::Relative => e_val,
                                ExtrusionMode::Absolute => {
                                    let d = e_val - current_e;
                                    current_e = e_val;
                                    d
                                }
                            };
                            if delta_e > 1e-9 {
                                total_extruded_mm += delta_e;
                                in_retract = false;
                            } else if delta_e < -1e-6 && !in_retract {
                                retraction_count += 1;
                                in_retract = true;
                            }
                        }
                    }
                    other => {
                        if let Some(rest) = other.strip_prefix('T') {
                            if !rest.is_empty()
                                && rest.bytes().all(|b| b.is_ascii_digit())
                                && rest.parse::<u32>().is_ok_and(|n| n < 64)
                            {
                                toolchange_commands += 1;
                            }
                        } else if matches!(other, "M104" | "M109" | "M140" | "M190") {
                            validate_numeric_tokens(
                                &rest_tokens,
                                false,
                                line_no,
                                cmd,
                                &mut validation,
                            );
                        } else {
                            // Catch NaN/inf even on vendor M-codes or SYNC lines.
                            for tok in &rest_tokens {
                                if token_has_non_finite_literal(tok) {
                                    push_capped(
                                        &mut validation.non_finite_coords,
                                        format!(
                                            "line {line_no}: non-finite token `{tok}` in `{cmd}`"
                                        ),
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }

        if trimmed.starts_with("; CHANGE_LAYER") || trimmed == ";CHANGE_LAYER" {
            if in_layer {
                flush_layer_kind(
                    &mut current_layer_has_object,
                    &mut current_layer_has_support,
                    &mut object_layer_count,
                    &mut support_only_layer_count,
                );
            }
            if let Some(z) = pending_layer_z.take() {
                layer_z.push(z);
            }
            change_layer += 1;
            in_layer = true;
            in_layer_header = true;
            z_lifted_in_layer = false;
            continue;
        }
        if trimmed.starts_with(";LAYER:") {
            if change_layer == 0 {
                if in_layer {
                    flush_layer_kind(
                        &mut current_layer_has_object,
                        &mut current_layer_has_support,
                        &mut object_layer_count,
                        &mut support_only_layer_count,
                    );
                }
                in_layer = true;
                if pending_layer_z.is_none() && !in_layer_header {
                    in_layer_header = true;
                }
            }
            layer_colon += 1;
        }
        if let Some(rest) = trimmed.strip_prefix("; Z_HEIGHT:") {
            if let Ok(z) = rest.trim().parse::<f64>() {
                current_layer_z = Some(z);
                if in_layer_header && pending_layer_z.is_none() {
                    pending_layer_z = Some(z);
                }
            }
        }
        if let Some(rest) = trimmed.strip_prefix("; total layer number:") {
            if let Ok(n) = rest.trim().parse::<u32>() {
                total_layer_number = Some(n);
            }
        }
        if let Some(rest) = trimmed.strip_prefix("; max_z_height:") {
            if let Ok(z) = rest.trim().parse::<f64>() {
                max_z_height = Some(z);
            }
        }
        if let Some(rest) = trimmed.strip_prefix("; model printing time:") {
            if let Some((clock, _)) = rest.split_once(';') {
                estimated_seconds = parse_time_dhms(clock.trim());
            }
        }
        if let Some(rest) = trimmed
            .strip_prefix("; total filament weight [g]")
            .or_else(|| trimmed.strip_prefix("; total filament used [g]"))
        {
            let vals = parse_csv_f64(rest);
            if !vals.is_empty() {
                filament_g = Some(vals.iter().sum());
            }
        }
        if let Some(rest) = trimmed.strip_prefix("; filament used [g]") {
            let vals = parse_csv_f64(rest);
            if !vals.is_empty() {
                if filament_g.is_none() {
                    filament_g = Some(vals.iter().sum());
                }
                filament_weights_g = vals;
            }
        }
        if let Some(rest) = trimmed.strip_prefix("; filament used [mm]") {
            let vals = parse_csv_f64(rest);
            if !vals.is_empty() {
                if total_filament_mm.is_none() {
                    total_filament_mm = Some(vals.iter().sum());
                }
                filament_lengths_mm = vals;
            }
        }
        if let Some(rest) = trimmed.strip_prefix("; total filament length [mm]") {
            let vals = parse_csv_f64(rest);
            if !vals.is_empty() {
                total_filament_mm = Some(vals.iter().sum());
            }
        }
        if let Some(rest) = trimmed
            .strip_prefix("; FEATURE:")
            .or_else(|| trimmed.strip_prefix(";FEATURE:"))
        {
            if let Some(z) = pending_layer_z.take() {
                layer_z.push(z);
                current_layer_z = Some(z);
            }
            in_layer_header = false;
            let feat = rest.trim();
            if is_object_feature(feat) {
                current_layer_has_object = true;
            } else if is_support_feature(feat) {
                current_layer_has_support = true;
            }
            features.insert(feat.to_string());
        }
        if in_layer_header {
            if let Some(z) = parse_g1_z(trimmed) {
                pending_layer_z = Some(z);
                current_layer_z = Some(z);
            }
        }
    }

    if in_layer {
        flush_layer_kind(
            &mut current_layer_has_object,
            &mut current_layer_has_support,
            &mut object_layer_count,
            &mut support_only_layer_count,
        );
    }
    if let Some(z) = pending_layer_z {
        layer_z.push(z);
    }
    if wipe_depth > 0 {
        push_capped(
            &mut validation.unbalanced_wipes,
            format!("EOF: {wipe_depth} unclosed `; WIPE_START` block(s)"),
        );
    }
    if m620_depth > 0 {
        push_capped(
            &mut validation.unbalanced_m620,
            format!("EOF: {m620_depth} unclosed `M620 S` toolchange block(s)"),
        );
    }

    let layer_changes = if change_layer > 0 {
        change_layer
    } else {
        layer_colon
    };
    let z_min = layer_z.iter().copied().fold(f64::INFINITY, f64::min);
    let z_max =
        max_z_height.unwrap_or_else(|| layer_z.iter().copied().fold(f64::NEG_INFINITY, f64::max));
    GcodeReport {
        layer_changes,
        unique_z: layer_z.len(),
        z_min: if z_min.is_finite() { z_min } else { 0.0 },
        z_max: if z_max.is_finite() { z_max } else { 0.0 },
        max_e,
        total_extruded_mm,
        total_layer_number,
        features,
        estimated_seconds,
        filament_g,
        filament_weights_g,
        filament_lengths_mm,
        total_filament_mm,
        wipe_count,
        wipe_end_count,
        retraction_count,
        z_hop_count,
        m106_count,
        m107_count,
        m204_count,
        toolchange_commands,
        m620_count,
        m621_count,
        object_layer_count,
        support_only_layer_count,
        unexpanded_placeholders,
        unexpanded_placeholder_lines,
        validation,
    }
}

fn push_capped(vec: &mut Vec<String>, msg: String) {
    if vec.len() < MAX_DIAGNOSTIC_SAMPLES {
        vec.push(msg);
    }
}

/// Regex-free scan of an executable (non-comment) G-code command for ANY
/// unexpanded `[A-Za-z_...]` or `{...}` placeholder.
fn count_unexpanded_placeholders(cmd: &str) -> usize {
    let bytes = cmd.as_bytes();
    let mut i = 0;
    let mut count = 0;
    while i < bytes.len() {
        if bytes[i] == b'[' {
            if i + 1 < bytes.len() && (bytes[i + 1].is_ascii_alphabetic() || bytes[i + 1] == b'_') {
                count += 1;
                // Advance past balanced nested `[...]` expression.
                let mut depth = 1usize;
                i += 1;
                while i < bytes.len() && depth > 0 {
                    if bytes[i] == b'[' {
                        depth += 1;
                    } else if bytes[i] == b']' {
                        depth -= 1;
                    }
                    i += 1;
                }
                continue;
            }
        } else if bytes[i] == b'{' {
            count += 1;
            let mut depth = 1usize;
            i += 1;
            while i < bytes.len() && depth > 0 {
                if bytes[i] == b'{' {
                    depth += 1;
                } else if bytes[i] == b'}' {
                    depth -= 1;
                }
                i += 1;
            }
            continue;
        }
        i += 1;
    }
    count
}

fn token_has_non_finite_literal(tok: &str) -> bool {
    let lower = tok.to_ascii_lowercase();
    let val = if lower.len() > 1 && lower.as_bytes()[0].is_ascii_alphabetic() {
        &lower[1..]
    } else {
        lower.as_str()
    };
    matches!(
        val,
        "nan" | "-nan" | "+nan" | "inf" | "-inf" | "+inf" | "infinity" | "-infinity" | "+infinity"
    )
}

fn validate_numeric_tokens(
    tokens: &[&str],
    is_motion: bool,
    line_no: usize,
    cmd: &str,
    validation: &mut GcodeValidation,
) {
    for tok in tokens {
        if token_has_non_finite_literal(tok) {
            push_capped(
                &mut validation.non_finite_coords,
                format!("line {line_no}: non-finite coordinate `{tok}` in `{cmd}`"),
            );
            continue;
        }
        let bytes = tok.as_bytes();
        if bytes.len() < 2 {
            continue;
        }
        let axis = bytes[0].to_ascii_uppercase();
        if !matches!(
            axis,
            b'X' | b'Y' | b'Z' | b'E' | b'F' | b'I' | b'J' | b'R' | b'S' | b'P'
        ) {
            continue;
        }
        let num_str = &tok[1..];
        if let Ok(v) = num_str.parse::<f64>() {
            if !v.is_finite() {
                push_capped(
                    &mut validation.non_finite_coords,
                    format!("line {line_no}: non-finite value `{tok}` in `{cmd}`"),
                );
            } else if is_motion && axis == b'F' && v <= 0.0 {
                push_capped(
                    &mut validation.non_positive_feedrates,
                    format!("line {line_no}: non-positive feedrate `{tok}` in `{cmd}`"),
                );
            }
        }
    }
}

fn parse_csv_f64(rest: &str) -> Vec<f64> {
    let value = rest.trim().trim_start_matches([':', '=']).trim();
    value
        .split(',')
        .filter_map(|part| part.trim().parse::<f64>().ok())
        .collect()
}

fn is_object_feature(feature: &str) -> bool {
    matches!(
        feature,
        "Outer wall"
            | "Inner wall"
            | "Overhang wall"
            | "Sparse infill"
            | "Internal solid infill"
            | "Top surface"
            | "Bottom surface"
            | "Bridge"
            | "Gap infill"
            | "Floating vertical shell"
            | "Ironing"
            | "Skirt"
            | "Brim"
    )
}

fn is_support_feature(feature: &str) -> bool {
    matches!(
        feature,
        "Support" | "Support interface" | "Support transition" | "Support ironing"
    )
}

/// Key/value pairs from C++ `; CONFIG_BLOCK` comments (`; wall_loops = 2`).
pub fn parse_config_comments(gcode: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for line in gcode.lines() {
        let trimmed = line.trim();
        let Some(rest) = trimmed.strip_prefix("; ") else {
            continue;
        };
        if rest.starts_with("FEATURE:") || rest.starts_with("CHANGE_LAYER") {
            continue;
        }
        let Some((key, value)) = rest.split_once(" = ") else {
            continue;
        };
        if key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            out.insert(key.to_string(), value.to_string());
        }
    }
    out
}

/// Compare rewrite G-code to C++ Bambu Studio on geometry-level signals.
pub fn assert_matches_cpp(ours: &GcodeReport, cpp: &GcodeReport) {
    ours.validation.assert_valid();
    assert_eq!(
        ours.unexpanded_placeholders, 0,
        "rewrite G-code leaked {} unexpanded placeholder(s): {:?}",
        ours.unexpanded_placeholders, ours.unexpanded_placeholder_lines
    );
    let cpp_layers = cpp
        .total_layer_number
        .map(|n| n as usize)
        .unwrap_or(cpp.layer_changes);
    let delta = ours.layer_changes.abs_diff(cpp_layers);
    assert!(
        delta <= 2,
        "layer count diverged: rust={} cpp={} (CHANGE_LAYER={}, header={:?}) ours={ours:?} cpp={cpp:?}",
        ours.layer_changes,
        cpp_layers,
        cpp.layer_changes,
        cpp.total_layer_number
    );
    assert!(
        (ours.z_max - cpp.z_max).abs() <= 0.3,
        "max Z diverged: rust={} cpp={}",
        ours.z_max,
        cpp.z_max
    );
    for role in [
        "Outer wall",
        "Inner wall",
        "Sparse infill",
        "Bottom surface",
        "Top surface",
        "Internal solid infill",
    ] {
        assert!(
            ours.features.contains(role),
            "rewrite missing FEATURE {role}: {:?}",
            ours.features
        );
        assert!(
            cpp.features.contains(role),
            "C++ Bambu Studio missing FEATURE {role}: {:?}",
            cpp.features
        );
    }
    assert!(
        ours.total_extruded_mm > 0.0 && ours.max_e > 0.0,
        "rewrite G-code has no extrusion (total_extruded_mm={}, max_e={})",
        ours.total_extruded_mm,
        ours.max_e
    );
    assert!(
        cpp.total_extruded_mm > 0.0
            || cpp.max_e > 0.0
            || cpp.features.iter().any(|f| f != "Custom" && f != "Travel"),
        "C++ G-code has no extrusion (total_extruded_mm={}, max_e={}, features={:?})",
        cpp.total_extruded_mm,
        cpp.max_e,
        cpp.features
    );
}

/// Geometry-level C++ compare with caller-chosen FEATURE roles and slop.
pub fn assert_matches_cpp_with(
    ours: &GcodeReport,
    cpp: &GcodeReport,
    required_roles: &[&str],
    layer_slop: usize,
    z_slop_mm: f64,
) {
    ours.validation.assert_valid();
    assert_eq!(
        ours.unexpanded_placeholders, 0,
        "rewrite G-code leaked {} unexpanded placeholder(s): {:?}",
        ours.unexpanded_placeholders, ours.unexpanded_placeholder_lines
    );
    let cpp_layers = cpp
        .total_layer_number
        .map(|n| n as usize)
        .unwrap_or(cpp.layer_changes);
    let delta = ours.layer_changes.abs_diff(cpp_layers);
    assert!(
        delta <= layer_slop,
        "layer count diverged: rust={} cpp={} (CHANGE_LAYER={}, header={:?}, slop={layer_slop}) ours={ours:?} cpp={cpp:?}",
        ours.layer_changes,
        cpp_layers,
        cpp.layer_changes,
        cpp.total_layer_number
    );
    assert!(
        (ours.z_max - cpp.z_max).abs() <= z_slop_mm,
        "max Z diverged: rust={} cpp={} (slop={z_slop_mm})",
        ours.z_max,
        cpp.z_max
    );
    for role in required_roles {
        if cpp.features.contains(*role) {
            assert!(
                ours.features.contains(*role),
                "rewrite missing FEATURE {role} (C++ has it): rust={:?} cpp={:?}",
                ours.features,
                cpp.features
            );
        }
    }
    assert!(
        ours.total_extruded_mm > 0.0 && ours.max_e > 0.0,
        "rewrite G-code has no extrusion (total_extruded_mm={}, max_e={})",
        ours.total_extruded_mm,
        ours.max_e
    );
    assert!(
        cpp.total_extruded_mm > 0.0
            || cpp.max_e > 0.0
            || cpp.features.iter().any(|f| f != "Custom" && f != "Travel"),
        "C++ G-code has no extrusion (total_extruded_mm={}, max_e={}, features={:?})",
        cpp.total_extruded_mm,
        cpp.max_e,
        cpp.features
    );
}

pub(crate) fn parse_axis(upper: &str, axis: u8) -> Option<f64> {
    let bytes = upper.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == axis && (i == 0 || bytes[i - 1].is_ascii_whitespace()) {
            let rest = &upper[i + 1..];
            let num: String = rest
                .chars()
                .take_while(|c| c.is_ascii_digit() || *c == '.' || *c == '-' || *c == '+')
                .collect();
            if let Ok(v) = num.parse::<f64>() {
                return Some(v);
            }
        }
        i += 1;
    }
    None
}

fn parse_axis_g1(line: &str, axis: u8) -> Option<f64> {
    let upper = line.to_ascii_uppercase();
    if !(upper.starts_with("G1")
        || upper.starts_with("G0")
        || upper.starts_with("G2")
        || upper.starts_with("G3"))
    {
        return None;
    }
    parse_axis(&upper, axis)
}

fn parse_g1_z(line: &str) -> Option<f64> {
    parse_axis_g1(line, b'Z')
}

fn parse_time_dhms(text: &str) -> Option<f64> {
    let mut total = 0.0_f64;
    let mut found = false;
    for token in text.split_whitespace() {
        if let Some(n) = token.strip_suffix('d') {
            total += n.parse::<f64>().ok()? * 86400.0;
            found = true;
        } else if let Some(n) = token.strip_suffix('h') {
            total += n.parse::<f64>().ok()? * 3600.0;
            found = true;
        } else if let Some(n) = token.strip_suffix('m') {
            total += n.parse::<f64>().ok()? * 60.0;
            found = true;
        } else if let Some(n) = token.strip_suffix('s') {
            total += n.parse::<f64>().ok()?;
            found = true;
        }
    }
    found.then_some(total)
}
