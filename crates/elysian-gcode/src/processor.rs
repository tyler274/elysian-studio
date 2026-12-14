//! G-code processor: trapezoid time estimate and filament usage.
//!
//! Ports the C++ `GCodeProcessor::TimeBlock` kinematics (Marlin-style forward /
//! reverse look-ahead with XY jerk junctions) used to fill
//! `; model printing time` / `; total filament …` placeholders.

use std::collections::BTreeMap;

use elysian_config::SliceSettings;
use elysian_geom::calc_arc_length_mm;

const PREVIOUS_FEEDRATE_THRESHOLD: f64 = 1e-4;

/// Per-move extrusion / motion classification extracted from G-code.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MoveRole {
    OuterWall,
    InnerWall,
    OverhangWall,
    SparseInfill,
    SolidInfill,
    FloatingVerticalShell,
    TopSurface,
    BottomSurface,
    Bridge,
    GapInfill,
    Support,
    SupportInterface,
    SupportIroning,
    Skirt,
    Brim,
    PrimeTower,
    Ironing,
    Travel,
    Retract,
    Unretract,
    Wipe,
    Seam,
    Custom,
}

impl MoveRole {
    pub fn from_feature(name: &str) -> Self {
        match name.trim() {
            "Outer wall" => Self::OuterWall,
            "Inner wall" => Self::InnerWall,
            "Overhang wall" => Self::OverhangWall,
            "Sparse infill" => Self::SparseInfill,
            "Internal solid infill" => Self::SolidInfill,
            "Floating vertical shell" => Self::FloatingVerticalShell,
            "Top surface" => Self::TopSurface,
            "Bottom surface" => Self::BottomSurface,
            "Bridge" => Self::Bridge,
            "Gap infill" => Self::GapInfill,
            "Support" => Self::Support,
            "Support interface" => Self::SupportInterface,
            "Support ironing" => Self::SupportIroning,
            "Skirt" => Self::Skirt,
            "Brim" => Self::Brim,
            "Prime tower" => Self::PrimeTower,
            "Ironing" => Self::Ironing,
            _ => Self::Custom,
        }
    }

    pub fn is_extrusion(self) -> bool {
        !matches!(
            self,
            Self::Travel | Self::Retract | Self::Unretract | Self::Wipe | Self::Seam
        )
    }

    pub fn is_wall(self) -> bool {
        matches!(self, Self::OuterWall | Self::InnerWall | Self::OverhangWall)
    }
}

/// Structured G-code move with kinematics, feature, layer, fan, and tool metadata.
#[derive(Debug, Clone, PartialEq)]
pub struct ProcessedMove {
    pub from: [f32; 3],
    pub to: [f32; 3],
    pub role: MoveRole,
    pub speed_mm_s: f32,
    pub volumetric_flow_mm3_s: f32,
    pub layer_index: u32,
    pub layer_z: f32,
    pub layer_time_s: f32,
    pub fan_percent: u8,
    pub extruder_id: u8,
    pub filament_id: u8,
    pub line_width_mm: f32,
    pub layer_height_mm: f32,
    pub e_delta_mm: f32,
    pub time_s: f32,
}

#[derive(Debug, Clone, PartialEq)]
pub struct FilamentUsage {
    pub filament_id: u8,
    pub extruder_id: u8,
    pub length_mm: f64,
    pub volume_cm3: f64,
    pub weight_g: f64,
    pub cost: f64,
    pub flush_volume_mm3: f64,
    pub prime_tower_g: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ExtruderUsage {
    pub extruder_id: u8,
    pub time_s: f64,
    pub filament_mm: f64,
    pub filament_g: f64,
    pub move_count: usize,
}

#[derive(Debug, Clone, PartialEq)]
pub struct FeatureTime {
    pub role: MoveRole,
    pub time_s: f64,
    pub fraction: f32,
}

/// Complete structured G-code analysis for rich preview and slicer metadata.
#[derive(Debug, Clone, PartialEq)]
pub struct ProcessedToolpath {
    pub summary: ProcessorResult,
    pub moves: Vec<ProcessedMove>,
    pub layer_zs: Vec<f32>,
    pub layer_times_s: Vec<f32>,
    /// Exclusive end index in [`Self::moves`] for each layer (`layer_move_ends[layer]`).
    pub layer_move_ends: Vec<usize>,
    pub filament_usage: Vec<FilamentUsage>,
    pub extruder_usage: Vec<ExtruderUsage>,
    pub feature_times: Vec<FeatureTime>,
    pub toolchange_count: usize,
    pub total_flush_volume_mm3: f64,
    pub total_cost: f64,
}

impl ProcessedToolpath {
    /// Replace `;_GP_*` placeholders including multi-filament header stats.
    pub fn fill_placeholders(&self, gcode: &mut String, layer_count: usize) {
        self.summary.fill_placeholders(gcode, layer_count);
        let ids: Vec<String> = if self.filament_usage.is_empty() {
            vec!["1".into()]
        } else {
            self.filament_usage
                .iter()
                .map(|u| (u.filament_id as usize + 1).to_string())
                .collect()
        };
        let mm_list: Vec<String> = if self.filament_usage.is_empty() {
            vec![format!("{:.2}", self.summary.filament_mm)]
        } else {
            self.filament_usage
                .iter()
                .map(|u| format!("{:.2}", u.length_mm))
                .collect()
        };
        let g_list: Vec<String> = if self.filament_usage.is_empty() {
            vec![format!("{:.2}", self.summary.filament_g)]
        } else {
            self.filament_usage
                .iter()
                .map(|u| format!("{:.2}", u.weight_g))
                .collect()
        };
        let replacements = [
            (
                ";_GP_FILAMENT_IDS_PLACEHOLDER",
                format!("; filament: {}", ids.join(",")),
            ),
            (
                ";_GP_FILAMENT_PER_SLOT_LENGTH_PLACEHOLDER",
                format!("; filament used [mm] : {}", mm_list.join(", ")),
            ),
            (
                ";_GP_FILAMENT_PER_SLOT_WEIGHT_PLACEHOLDER",
                format!("; filament used [g] : {}", g_list.join(", ")),
            ),
        ];
        for (tag, value) in replacements {
            if gcode.contains(tag) {
                *gcode = gcode.replace(tag, &value);
            }
        }
    }

    pub fn footer_lines(&self) -> String {
        let mut out = self.summary.footer_lines();
        if self.filament_usage.len() > 1 {
            let mm_list: Vec<String> = self
                .filament_usage
                .iter()
                .map(|u| format!("{:.2}", u.length_mm))
                .collect();
            let g_list: Vec<String> = self
                .filament_usage
                .iter()
                .map(|u| format!("{:.2}", u.weight_g))
                .collect();
            out.push_str(&format!(
                "; filament used [mm] : {}\n; filament used [g] : {}\n; total filament used [g] : {:.2}\n",
                mm_list.join(", "),
                g_list.join(", "),
                self.summary.filament_g
            ));
        }
        if self.total_flush_volume_mm3 > 1e-6 {
            out.push_str(&format!(
                "; total flush volume [mm^3] : {:.2}\n",
                self.total_flush_volume_mm3
            ));
        }
        if self.toolchange_count > 0 {
            out.push_str(&format!(
                "; total filament change : {}\n",
                self.toolchange_count
            ));
        }
        out
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ProcessorResult {
    pub time_s: f64,
    pub filament_mm: f64,
    pub filament_cm3: f64,
    pub filament_g: f64,
    pub move_count: usize,
}

impl ProcessorResult {
    pub fn footer_lines(&self) -> String {
        let clock = format_time_dhms(self.time_s);
        format!(
            "; model printing time: {clock}; total estimated time: {clock}\n\
             ; total filament weight [g] : {:.2}\n\
             ; total filament volume [cm^3] : {:.2}\n\
             ; total filament length [mm] : {:.2}\n",
            self.filament_g, self.filament_cm3, self.filament_mm
        )
    }

    /// C++ `GCodeProcessor` replacement of `;_GP_*` tags after time estimation.
    pub fn fill_placeholders(&self, gcode: &mut String, layer_count: usize) {
        let clock = format_time_dhms(self.time_s);
        let minutes = ((self.time_s + 0.5) / 60.0) as i32;
        let replacements = [
            (
                ";_GP_ESTIMATED_PRINTING_TIME_PLACEHOLDER",
                format!("; model printing time: {clock}; total estimated time: {clock}"),
            ),
            (
                ";_GP_TOTAL_LAYER_NUMBER_PLACEHOLDER",
                format!("; total layer number: {layer_count}"),
            ),
            (
                ";_GP_FILAMENT_USED_LENGTH_PLACEHOLDER",
                format!("; total filament length [mm] : {:.2}", self.filament_mm),
            ),
            (
                ";_GP_FILAMENT_USED_VOLUME_PLACEHOLDER",
                format!("; total filament volume [cm^3] : {:.2}", self.filament_cm3),
            ),
            (
                ";_GP_FILAMENT_USED_WEIGHT_PLACEHOLDER",
                format!("; total filament weight [g] : {:.2}", self.filament_g),
            ),
            (
                ";_GP_FIRST_LINE_M73_PLACEHOLDER",
                format!("M73 P0 R{minutes}"),
            ),
            (";_GP_LAST_LINE_M73_PLACEHOLDER", "M73 P100 R0".to_string()),
        ];
        for (tag, value) in replacements {
            *gcode = gcode.replace(tag, &value);
        }
    }
}

/// C++ `Slic3r::get_time_dhms`.
pub fn format_time_dhms(mut time_s: f64) -> String {
    if !time_s.is_finite() || time_s < 0.0 {
        time_s = 0.0;
    }
    let days = (time_s / 86400.0) as i32;
    time_s -= f64::from(days) * 86400.0;
    let hours = (time_s / 3600.0) as i32;
    time_s -= f64::from(hours) * 3600.0;
    let minutes = (time_s / 60.0) as i32;
    time_s -= f64::from(minutes) * 60.0;
    if days > 0 {
        format!("{days}d {hours}h {minutes}m {}s", time_s as i32)
    } else if hours > 0 {
        format!("{hours}h {minutes}m {}s", time_s as i32)
    } else if minutes > 0 {
        format!("{minutes}m {}s", time_s as i32)
    } else if time_s > 1.0 {
        format!("{}s", time_s as i32)
    } else {
        format!("{time_s}s")
    }
}

/// Tracks per-extruder loaded `(filament_id, hotend_id)` state to match C++
/// `GCodeProcessor::process_filament_change` load / unload / switch timing.
#[derive(Default)]
struct ToolchangeTimer {
    current_extruder: Option<u8>,
    current_filament: Option<u8>,
    loaded_in_extruder: BTreeMap<u8, (u8, usize)>,
}

impl ToolchangeTimer {
    /// Record a tool selection and return the additional change duration (seconds).
    ///
    /// Matches C++ `GCodeProcessor::process_filament_change`:
    /// - Before the first layer (or on the initial filament selection), only records
    ///   state without charging mid-print swap overhead.
    /// - Switching physical extruders adds `machine_switch_extruder_time_s`.
    /// - Loading a different filament or Vortek hotend into the target extruder adds
    ///   `machine_unload_filament_time_s` (if another filament/hotend was mounted
    ///   there) plus `machine_load_filament_time_s` (and `machine_hotend_change_time_s`
    ///   when swapping hotend slots on the same extruder).
    fn on_select(
        &mut self,
        seen_layer: bool,
        next_fil: u8,
        next_ext: u8,
        next_hotend: usize,
        settings: &SliceSettings,
    ) -> f64 {
        let mut extra = 0.0;
        if seen_layer && self.current_filament.is_some() {
            let changed =
                self.current_filament != Some(next_fil) || self.current_extruder != Some(next_ext);
            if changed {
                if let Some(prev_ext) = self.current_extruder {
                    if prev_ext != next_ext {
                        extra += settings.machine_switch_extruder_time_s.max(0.0);
                    }
                }
                let prev_in_target = self.loaded_in_extruder.get(&next_ext).copied();
                if prev_in_target != Some((next_fil, next_hotend)) {
                    if let Some((_, prev_hotend)) = prev_in_target {
                        extra += settings.machine_unload_filament_time_s.max(0.0);
                        if prev_hotend != next_hotend {
                            extra += settings.machine_hotend_change_time_s.max(0.0);
                        }
                    }
                    extra += settings.machine_load_filament_time_s.max(0.0);
                }
            }
        }
        self.current_extruder = Some(next_ext);
        self.current_filament = Some(next_fil);
        self.loaded_in_extruder
            .insert(next_ext, (next_fil, next_hotend));
        extra
    }
}

/// Extract a virtual G-code move body from a `;VG1 ...` comment line
/// (C++ `GCodeProcessor::process_VG1`), returning `"G1 ..."` when matched.
fn virtual_g1_line(line: &str) -> Option<&str> {
    let trimmed = line.trim_start();
    let rest = trimmed
        .strip_prefix(";VG1")
        .or_else(|| trimmed.strip_prefix(";vg1"))?;
    if rest.is_empty() || rest.starts_with(char::is_whitespace) {
        Some(&trimmed[2..])
    } else {
        None
    }
}

pub fn process_gcode(gcode: &str, settings: &SliceSettings) -> ProcessorResult {
    let mut x = 0.0_f64;
    let mut y = 0.0_f64;
    let mut z = 0.0_f64;
    let mut e = 0.0_f64;
    let mut origin = [0.0_f64; 4];
    let mut relative_xyz = false;
    let mut relative_e = false;
    let mut completed_time_s = 0.0;
    let mut pending_dwell_s = 0.0;
    let mut move_count = 0;
    let mut f_mm_min = 0.0_f64;
    let mut filament_mm = 0.0_f64;
    let mut wiping = false;
    let mut flushing = false;
    let mut vflushing = false;
    let mut seen_layer = false;
    let mut pending_filament_comment = false;
    let mut tc_timer = ToolchangeTimer::default();
    let mut blocks = Vec::new();
    let mut prev_state: Option<PrevMove> = None;
    let mut print_accel = settings.default_acceleration_mm_s2.max(1.0);
    let mut travel_accel = settings.travel_acceleration_mm_s2.max(1.0);
    let mut retract_accel = settings.retract_acceleration_or_default().max(1.0);

    for line in gcode.lines() {
        if line.contains("CHANGE_LAYER") {
            seen_layer = true;
        }
        if line.contains("WIPE_START") {
            wiping = true;
        } else if line.contains("WIPE_END") {
            wiping = false;
        }
        let mut is_virtual_g1 = false;
        let effective_cmd_line = if let Some(vg1) = virtual_g1_line(line) {
            is_virtual_g1 = true;
            vg1.trim()
        } else {
            if let Some(note) = line.trim().strip_prefix(';').map(str::trim) {
                if note == "FLUSH_START" {
                    flushing = true;
                } else if note == "FLUSH_END" {
                    flushing = false;
                } else if note == "VFLUSH_START" {
                    vflushing = true;
                } else if note == "VFLUSH_END" {
                    vflushing = false;
                } else if let Some(val) = note.strip_prefix("FILAMENT_ID:") {
                    if let Ok(id) = val.trim().parse::<usize>() {
                        let next_fil = id.saturating_sub(1).min(255) as u8;
                        let next_ext = settings
                            .effective_filament_extruder_index(next_fil as usize)
                            .min(255) as u8;
                        let next_hotend = settings.filament_hotend_index(next_fil as usize);
                        let extra = tc_timer.on_select(
                            seen_layer,
                            next_fil,
                            next_ext,
                            next_hotend,
                            settings,
                        );
                        if extra > 0.0 {
                            pending_dwell_s += extra;
                            completed_time_s += synchronize_motion(
                                &mut blocks,
                                &mut prev_state,
                                &mut pending_dwell_s,
                            );
                        }
                        pending_filament_comment = true;
                    }
                }
            }
            strip_comment(line).trim()
        };
        let trimmed = effective_cmd_line;
        if trimmed.is_empty() {
            continue;
        }
        let upper = trimmed.to_ascii_uppercase();
        let command = upper.split_whitespace().next().unwrap_or("");
        match command {
            "G90" => relative_xyz = false,
            "G91" => relative_xyz = true,
            "M82" => relative_e = false,
            "M83" => relative_e = true,
            "G4" => {
                if let Some(seconds) =
                    parse_axis(&upper, b'S').or_else(|| parse_axis(&upper, b'P').map(|p| p * 0.001))
                {
                    pending_dwell_s += seconds.max(0.0);
                    completed_time_s +=
                        synchronize_motion(&mut blocks, &mut prev_state, &mut pending_dwell_s);
                }
            }
            "SYNC" => {
                if let Some(seconds) = parse_axis(&upper, b'T') {
                    if seconds.is_finite() && seconds > 0.0 {
                        pending_dwell_s += seconds;
                        completed_time_s +=
                            synchronize_motion(&mut blocks, &mut prev_state, &mut pending_dwell_s);
                    }
                }
                continue;
            }
            _ => {}
        }
        if let Some(t_str) = command.strip_prefix('T') {
            if !t_str.is_empty() && t_str.bytes().all(|b| b.is_ascii_digit()) {
                if pending_filament_comment {
                    pending_filament_comment = false;
                    continue;
                }
                if let Ok(t_val) = t_str.parse::<u32>() {
                    if t_val < 64 {
                        let next_fil = t_val as u8;
                        let next_ext = settings
                            .effective_filament_extruder_index(next_fil as usize)
                            .min(255) as u8;
                        let next_hotend = settings.filament_hotend_index(next_fil as usize);
                        let extra = tc_timer.on_select(
                            seen_layer,
                            next_fil,
                            next_ext,
                            next_hotend,
                            settings,
                        );
                        if extra > 0.0 {
                            pending_dwell_s += extra;
                            completed_time_s += synchronize_motion(
                                &mut blocks,
                                &mut prev_state,
                                &mut pending_dwell_s,
                            );
                        }
                    }
                }
                continue;
            }
        }
        if command == "M204" {
            apply_m204(
                &upper,
                &mut print_accel,
                &mut travel_accel,
                &mut retract_accel,
            );
            continue;
        }
        if command == "G28" {
            x = 0.0;
            y = 0.0;
            z = 0.0;
            prev_state = None;
            continue;
        }
        if command == "G92" {
            let mut any_found = false;
            for (i, (axis, position)) in [(b'X', x), (b'Y', y), (b'Z', z)].into_iter().enumerate() {
                if let Some(value) = parse_axis(&upper, axis) {
                    origin[i] = position - value;
                    any_found = true;
                }
            }
            if let Some(value) = parse_axis(&upper, b'E') {
                e = value;
                any_found = true;
            } else {
                completed_time_s +=
                    synchronize_motion(&mut blocks, &mut prev_state, &mut pending_dwell_s);
            }
            let has_unknown_axis = upper.split_whitespace().skip(1).any(|word| {
                let axis = word.as_bytes()[0];
                axis.is_ascii_uppercase()
                    && !matches!(axis, b'X' | b'Y' | b'Z' | b'E' | b'F' | b'I' | b'J' | b'P')
                    && word[1..].parse::<f64>().is_ok()
            });
            if !any_found && !has_unknown_axis {
                origin = [x, y, z, e];
            }
            continue;
        }
        let is_travel = command == "G0";
        let is_linear = is_travel || command == "G1";
        let is_arc = is_arc_cmd(&upper);
        if !is_linear && !is_arc {
            continue;
        }
        if let Some(v) = parse_axis(&upper, b'F') {
            f_mm_min = v.max(0.0);
        }
        let endpoint = |axis, position, offset, relative| {
            parse_axis(&upper, axis)
                .map(|value| value + if relative { position } else { offset })
                .unwrap_or(position)
        };
        let nx = endpoint(b'X', x, origin[0], relative_xyz);
        let ny = endpoint(b'Y', y, origin[1], relative_xyz);
        let nz = endpoint(b'Z', z, origin[2], relative_xyz);
        // C++ combines the global and extruder-local modes rather than overriding either.
        let ne = endpoint(b'E', e, origin[3], relative_xyz || relative_e);
        let dx = nx - x;
        let dy = ny - y;
        let dz = nz - z;
        let de = ne - e;
        let xyz = if is_arc {
            arc_move_length(&upper, x, y, nx, ny, dz)
        } else {
            (dx * dx + dy * dy + dz * dz).sqrt()
        };
        let e_only = xyz < 1e-9 && de.abs() > 1e-9;
        let distance = if e_only { de.abs() } else { xyz };
        if de > 0.0
            && !wiping
            && (xyz > 1e-9 || (seen_layer && (flushing || (is_virtual_g1 && vflushing))))
        {
            filament_mm += de;
        }
        x = nx;
        y = ny;
        z = nz;
        e = ne;
        if distance < 1e-9 {
            continue;
        }
        let cruise = f_mm_min / 60.0;
        if cruise <= 0.0 {
            continue;
        }
        let inv = 1.0 / distance;
        let dir = if e_only {
            [0.0, 0.0, 0.0]
        } else {
            [dx * inv, dy * inv, dz * inv]
        };
        let accel = if e_only {
            retract_accel
        } else if is_travel || parse_axis(&upper, b'E').is_none() {
            travel_accel
        } else {
            print_accel
        }
        .max(1.0);
        let block = build_block(
            distance,
            cruise,
            dir,
            [dx, dy, de],
            accel,
            settings,
            &mut prev_state,
        );
        blocks.push(block);
        if !is_virtual_g1 {
            move_count += 1;
        }
    }

    completed_time_s += synchronize_motion(&mut blocks, &mut prev_state, &mut pending_dwell_s);
    // Preserve existing lone-motion timing, but like C++ finalize, do not drain
    // pending dwell when calculate_time has fewer than two motion blocks.
    plan_blocks(&mut blocks);
    let time_s = completed_time_s + blocks.iter().map(TimeBlock::time).sum::<f64>();
    let filament_area = std::f64::consts::PI * (settings.filament_diameter_mm * 0.5).powi(2);
    let filament_cm3 = if filament_area > 0.0 {
        filament_mm * filament_area * 0.001
    } else {
        0.0
    };
    let filament_g = filament_cm3 * settings.filament_density_g_cm3;

    ProcessorResult {
        time_s,
        filament_mm,
        filament_cm3,
        filament_g,
        move_count,
    }
}

/// Process G-code into structured moves, layer timelines, and per-filament /
/// per-extruder (H2C L/R) / per-feature summary statistics for rich preview.
pub fn process_gcode_moves(gcode: &str, settings: &SliceSettings) -> ProcessedToolpath {
    let mut x = 0.0_f64;
    let mut y = 0.0_f64;
    let mut z = 0.0_f64;
    let mut e = 0.0_f64;
    let mut origin = [0.0_f64; 4];
    let mut relative_xyz = false;
    let mut relative_e = false;
    let mut completed_time_s = 0.0;
    let mut pending_dwell_s = 0.0;
    let mut move_count = 0usize;
    let mut f_mm_min = 0.0_f64;
    let mut filament_mm = 0.0_f64;
    let mut wiping = false;
    let mut flushing = false;
    let mut vflushing = false;
    let mut overhang_active = false;
    let mut current_feature = MoveRole::Custom;
    let mut line_width_mm = settings.line_width_mm.max(0.05) as f32;
    let mut layer_height_mm = settings.first_layer_height_mm.max(0.05) as f32;
    let mut layer_z = 0.0_f32;
    let mut layer_index = 0_u32;
    let mut seen_layer = false;
    let mut fan_percent = 0_u8;
    let mut filament_id: u8 = 0;
    let mut extruder_id: u8 = settings.effective_filament_extruder_index(0).min(255) as u8;
    let mut pending_filament_comment = false;
    let mut tc_timer = ToolchangeTimer::default();
    let mut toolchange_count = 0usize;
    let mut prev_was_non_extruding = true;

    let mut moves: Vec<ProcessedMove> = Vec::new();
    let mut layer_zs: Vec<f32> = Vec::new();
    let mut layer_move_ends: Vec<usize> = Vec::new();
    let mut blocks: Vec<TimeBlock> = Vec::new();
    let mut block_move_indices: Vec<usize> = Vec::new();
    let mut prev_state: Option<PrevMove> = None;

    let mut print_accel = settings.default_acceleration_mm_s2.max(1.0);
    let mut travel_accel = settings.travel_acceleration_mm_s2.max(1.0);
    let mut retract_accel = settings.retract_acceleration_or_default().max(1.0);

    let filament_area = std::f64::consts::PI * (settings.filament_diameter_mm * 0.5).powi(2);

    let mut flush_by_filament: BTreeMap<u8, f64> = BTreeMap::new();
    let mut filament_mm_by_slot: BTreeMap<u8, f64> = BTreeMap::new();
    let mut prime_tower_mm_by_slot: BTreeMap<u8, f64> = BTreeMap::new();
    let mut filament_extruder_seen: BTreeMap<u8, u8> = BTreeMap::new();

    for line in gcode.lines() {
        let trimmed_line = line.trim();
        let mut is_virtual_g1 = false;
        let trimmed = if let Some(vg1) = virtual_g1_line(line) {
            is_virtual_g1 = true;
            vg1.trim()
        } else {
            if let Some(rest) = trimmed_line.strip_prefix(';') {
                let note = rest.trim();
                if note == "CHANGE_LAYER" {
                    if seen_layer {
                        layer_move_ends.push(moves.len());
                        layer_index = layer_index.saturating_add(1);
                    } else {
                        seen_layer = true;
                    }
                    layer_zs.push(layer_z);
                    prev_was_non_extruding = true;
                } else if let Some(val) = note.strip_prefix("Z_HEIGHT:") {
                    if let Ok(v) = val.trim().parse::<f32>() {
                        layer_z = v;
                        if let Some(last) = layer_zs.last_mut() {
                            *last = v;
                        }
                    }
                } else if let Some(val) = note.strip_prefix("LAYER_HEIGHT:") {
                    if let Ok(v) = val.trim().parse::<f32>() {
                        if v > 1e-4 {
                            layer_height_mm = v;
                        }
                    }
                } else if let Some(val) = note.strip_prefix("FEATURE:") {
                    current_feature = MoveRole::from_feature(val);
                    overhang_active = current_feature == MoveRole::OverhangWall;
                } else if let Some(val) = note.strip_prefix("LINE_WIDTH:") {
                    if let Ok(v) = val.trim().parse::<f32>() {
                        if v > 1e-4 {
                            line_width_mm = v;
                        }
                    }
                } else if note.contains("WIPE_START") {
                    wiping = true;
                } else if note.contains("WIPE_END") {
                    wiping = false;
                } else if note == "FLUSH_START" {
                    flushing = true;
                } else if note == "FLUSH_END" {
                    flushing = false;
                } else if note == "VFLUSH_START" {
                    vflushing = true;
                } else if note == "VFLUSH_END" {
                    vflushing = false;
                } else if note.contains("_OVERHANG_FAN_START") {
                    overhang_active = true;
                } else if note.contains("_OVERHANG_FAN_END") {
                    overhang_active = false;
                } else if let Some(val) = note.strip_prefix("FILAMENT_ID:") {
                    if let Ok(id) = val.trim().parse::<usize>() {
                        let next_fil = id.saturating_sub(1).min(255) as u8;
                        let next_ext = settings
                            .effective_filament_extruder_index(next_fil as usize)
                            .min(255) as u8;
                        let prev_hotend = settings.filament_hotend_index(filament_id as usize);
                        let next_hotend = settings.filament_hotend_index(next_fil as usize);
                        if seen_layer && (next_fil != filament_id || next_ext != extruder_id) {
                            toolchange_count += 1;
                            if prev_hotend == next_hotend && next_fil != filament_id {
                                let fv = settings.flush_volume_mm3(
                                    i32::from(filament_id) + 1,
                                    i32::from(next_fil) + 1,
                                );
                                *flush_by_filament.entry(next_fil).or_insert(0.0) += fv;
                            }
                        }
                        let extra = tc_timer.on_select(
                            seen_layer,
                            next_fil,
                            next_ext,
                            next_hotend,
                            settings,
                        );
                        if extra > 0.0 {
                            pending_dwell_s += extra;
                            completed_time_s += synchronize_motion_indexed(
                                &mut blocks,
                                &mut block_move_indices,
                                &mut moves,
                                &mut prev_state,
                                &mut pending_dwell_s,
                            );
                        }
                        filament_id = next_fil;
                        extruder_id = next_ext;
                        pending_filament_comment = true;
                        prev_was_non_extruding = true;
                    }
                }
            } else {
                if line.contains("WIPE_START") {
                    wiping = true;
                } else if line.contains("WIPE_END") {
                    wiping = false;
                }
            }
            strip_comment(line).trim()
        };
        if trimmed.is_empty() {
            continue;
        }
        let upper = trimmed.to_ascii_uppercase();
        let command = upper.split_whitespace().next().unwrap_or("");
        match command {
            "G90" => {
                relative_xyz = false;
                continue;
            }
            "G91" => {
                relative_xyz = true;
                continue;
            }
            "M82" => {
                relative_e = false;
                continue;
            }
            "M83" => {
                relative_e = true;
                continue;
            }
            "M107" => {
                fan_percent = 0;
                continue;
            }
            "M106" => {
                // Part cooling fan (no P, P0 Marlin/RepRap, or P1 Bambu Lab) updates preview fan speed.
                let p = parse_axis(&upper, b'P').map(|v| v.round() as i32);
                if p.is_none() || p == Some(0) || p == Some(1) {
                    if let Some(s) = parse_axis(&upper, b'S') {
                        fan_percent = ((s / 255.0) * 100.0).round().clamp(0.0, 100.0) as u8;
                    }
                }
                continue;
            }
            "G4" => {
                if let Some(seconds) =
                    parse_axis(&upper, b'S').or_else(|| parse_axis(&upper, b'P').map(|p| p * 0.001))
                {
                    pending_dwell_s += seconds.max(0.0);
                    completed_time_s += synchronize_motion_indexed(
                        &mut blocks,
                        &mut block_move_indices,
                        &mut moves,
                        &mut prev_state,
                        &mut pending_dwell_s,
                    );
                }
                continue;
            }
            "SYNC" => {
                if let Some(seconds) = parse_axis(&upper, b'T') {
                    if seconds.is_finite() && seconds > 0.0 {
                        pending_dwell_s += seconds;
                        completed_time_s += synchronize_motion_indexed(
                            &mut blocks,
                            &mut block_move_indices,
                            &mut moves,
                            &mut prev_state,
                            &mut pending_dwell_s,
                        );
                    }
                }
                continue;
            }
            _ => {}
        }
        if let Some(t_str) = command.strip_prefix('T') {
            if !t_str.is_empty() && t_str.bytes().all(|b| b.is_ascii_digit()) {
                if pending_filament_comment {
                    pending_filament_comment = false;
                    continue;
                }
                if let Ok(t_val) = t_str.parse::<u32>() {
                    // Ignore Bambu unload sentinel (T255 / T1000).
                    // Bambu logical filament tool commands are 0-based (T0..T63).
                    if t_val < 64 {
                        let next_fil = t_val as u8;
                        let next_ext = settings
                            .effective_filament_extruder_index(next_fil as usize)
                            .min(255) as u8;
                        let prev_hotend = settings.filament_hotend_index(filament_id as usize);
                        let next_hotend = settings.filament_hotend_index(next_fil as usize);
                        if seen_layer && (next_fil != filament_id || next_ext != extruder_id) {
                            toolchange_count += 1;
                            if prev_hotend == next_hotend && next_fil != filament_id {
                                let fv = settings.flush_volume_mm3(
                                    i32::from(filament_id) + 1,
                                    i32::from(next_fil) + 1,
                                );
                                *flush_by_filament.entry(next_fil).or_insert(0.0) += fv;
                            }
                        }
                        let extra = tc_timer.on_select(
                            seen_layer,
                            next_fil,
                            next_ext,
                            next_hotend,
                            settings,
                        );
                        if extra > 0.0 {
                            pending_dwell_s += extra;
                            completed_time_s += synchronize_motion_indexed(
                                &mut blocks,
                                &mut block_move_indices,
                                &mut moves,
                                &mut prev_state,
                                &mut pending_dwell_s,
                            );
                        }
                        filament_id = next_fil;
                        extruder_id = next_ext;
                        prev_was_non_extruding = true;
                    }
                }
                continue;
            }
        }
        if command == "M204" {
            apply_m204(
                &upper,
                &mut print_accel,
                &mut travel_accel,
                &mut retract_accel,
            );
            continue;
        }
        if command == "G28" {
            x = 0.0;
            y = 0.0;
            z = 0.0;
            prev_state = None;
            prev_was_non_extruding = true;
            continue;
        }
        if command == "G92" {
            let mut any_found = false;
            for (i, (axis, position)) in [(b'X', x), (b'Y', y), (b'Z', z)].into_iter().enumerate() {
                if let Some(value) = parse_axis(&upper, axis) {
                    origin[i] = position - value;
                    any_found = true;
                }
            }
            if let Some(value) = parse_axis(&upper, b'E') {
                e = value;
                any_found = true;
            } else {
                completed_time_s += synchronize_motion_indexed(
                    &mut blocks,
                    &mut block_move_indices,
                    &mut moves,
                    &mut prev_state,
                    &mut pending_dwell_s,
                );
            }
            let has_unknown_axis = upper.split_whitespace().skip(1).any(|word| {
                let axis = word.as_bytes()[0];
                axis.is_ascii_uppercase()
                    && !matches!(axis, b'X' | b'Y' | b'Z' | b'E' | b'F' | b'I' | b'J' | b'P')
                    && word[1..].parse::<f64>().is_ok()
            });
            if !any_found && !has_unknown_axis {
                origin = [x, y, z, e];
            }
            continue;
        }

        let is_travel = command == "G0";
        let is_linear = is_travel || command == "G1";
        let is_arc = is_arc_cmd(&upper);
        if !is_linear && !is_arc {
            continue;
        }
        if let Some(v) = parse_axis(&upper, b'F') {
            f_mm_min = v.max(0.0);
        }
        let endpoint = |axis, position, offset, relative| {
            parse_axis(&upper, axis)
                .map(|value| value + if relative { position } else { offset })
                .unwrap_or(position)
        };
        let nx = endpoint(b'X', x, origin[0], relative_xyz);
        let ny = endpoint(b'Y', y, origin[1], relative_xyz);
        let nz = endpoint(b'Z', z, origin[2], relative_xyz);
        let ne = endpoint(b'E', e, origin[3], relative_xyz || relative_e);
        let dx = nx - x;
        let dy = ny - y;
        let dz = nz - z;
        let de = ne - e;
        let xyz = if is_arc {
            arc_move_length(&upper, x, y, nx, ny, dz)
        } else {
            (dx * dx + dy * dy + dz * dz).sqrt()
        };
        let e_only = xyz < 1e-9 && de.abs() > 1e-9;
        let distance = if e_only { de.abs() } else { xyz };
        let from_pt = [x as f32, y as f32, z as f32];
        let to_pt = [nx as f32, ny as f32, nz as f32];

        let is_wipe_move = wiping || line.contains(";_WIPE");
        let role = if is_wipe_move {
            MoveRole::Wipe
        } else if e_only {
            if de < 0.0 {
                MoveRole::Retract
            } else {
                MoveRole::Unretract
            }
        } else if is_travel || de <= 1e-9 {
            MoveRole::Travel
        } else if overhang_active && current_feature == MoveRole::OuterWall {
            MoveRole::OverhangWall
        } else {
            current_feature
        };

        if de > 0.0
            && !wiping
            && (xyz > 1e-9 || (seen_layer && (flushing || (is_virtual_g1 && vflushing))))
        {
            filament_mm += de;
            *filament_mm_by_slot.entry(filament_id).or_insert(0.0) += de;
            filament_extruder_seen
                .entry(filament_id)
                .or_insert(extruder_id);
            if !is_virtual_g1 && role == MoveRole::PrimeTower {
                *prime_tower_mm_by_slot.entry(filament_id).or_insert(0.0) += de;
            }
        }
        x = nx;
        y = ny;
        z = nz;
        e = ne;
        if distance < 1e-9 {
            continue;
        }
        let cruise = f_mm_min / 60.0;
        if cruise <= 0.0 {
            continue;
        }

        // Emit a zero-duration Seam marker at the start of a new wall loop.
        if !is_virtual_g1 && seen_layer && prev_was_non_extruding && role.is_wall() {
            moves.push(ProcessedMove {
                from: from_pt,
                to: from_pt,
                role: MoveRole::Seam,
                speed_mm_s: 0.0,
                volumetric_flow_mm3_s: 0.0,
                layer_index,
                layer_z: if layer_z > 0.0 { layer_z } else { from_pt[2] },
                layer_time_s: 0.0,
                fan_percent,
                extruder_id,
                filament_id,
                line_width_mm,
                layer_height_mm,
                e_delta_mm: 0.0,
                time_s: 0.0,
            });
        }
        if !is_virtual_g1 {
            prev_was_non_extruding = !role.is_extrusion();
        }

        let inv = 1.0 / distance;
        let dir = if e_only {
            [0.0, 0.0, 0.0]
        } else {
            [dx * inv, dy * inv, dz * inv]
        };
        let accel = if e_only {
            retract_accel
        } else if is_travel || parse_axis(&upper, b'E').is_none() {
            travel_accel
        } else {
            print_accel
        }
        .max(1.0);
        let block = build_block(
            distance,
            cruise,
            dir,
            [dx, dy, de],
            accel,
            settings,
            &mut prev_state,
        );
        blocks.push(block);
        if is_virtual_g1 {
            block_move_indices.push(usize::MAX);
        } else {
            let move_idx = moves.len();
            let approx_flow = if role.is_extrusion() && de > 0.0 && distance > 1e-9 {
                ((de * filament_area) / (distance / cruise)) as f32
            } else {
                0.0
            };
            moves.push(ProcessedMove {
                from: from_pt,
                to: to_pt,
                role,
                speed_mm_s: cruise as f32,
                volumetric_flow_mm3_s: approx_flow,
                layer_index,
                layer_z: if layer_z > 0.0 { layer_z } else { to_pt[2] },
                layer_time_s: 0.0,
                fan_percent,
                extruder_id,
                filament_id,
                line_width_mm,
                layer_height_mm,
                e_delta_mm: de as f32,
                time_s: 0.0,
            });
            block_move_indices.push(move_idx);
            move_count += 1;
        }
    }

    completed_time_s += synchronize_motion_indexed(
        &mut blocks,
        &mut block_move_indices,
        &mut moves,
        &mut prev_state,
        &mut pending_dwell_s,
    );
    plan_blocks(&mut blocks);
    let mut tail_time = 0.0;
    for (block, &idx) in blocks.iter().zip(&block_move_indices) {
        let dt = block.time();
        tail_time += dt;
        if let Some(m) = moves.get_mut(idx) {
            m.time_s = dt as f32;
            if m.role.is_extrusion() && m.e_delta_mm > 0.0 && dt > 1e-9 {
                m.volumetric_flow_mm3_s = ((f64::from(m.e_delta_mm) * filament_area) / dt) as f32;
            }
        }
    }
    let time_s = completed_time_s + tail_time;

    if seen_layer {
        layer_move_ends.push(moves.len());
    } else if !moves.is_empty() {
        layer_zs.push(moves.last().map(|m| m.layer_z).unwrap_or(0.0));
        layer_move_ends.push(moves.len());
    }

    // Compute per-layer durations and back-fill into every move of each layer.
    let mut layer_times_s = vec![0.0_f32; layer_zs.len()];
    let mut start = 0usize;
    for (li, &end) in layer_move_ends.iter().enumerate() {
        let sum: f32 = moves[start..end].iter().map(|m| m.time_s).sum();
        if let Some(slot) = layer_times_s.get_mut(li) {
            *slot = sum;
        }
        for m in &mut moves[start..end] {
            m.layer_time_s = sum;
        }
        start = end;
    }

    let filament_cm3 = if filament_area > 0.0 {
        filament_mm * filament_area * 0.001
    } else {
        0.0
    };
    let filament_g = filament_cm3 * settings.filament_density_g_cm3;

    // Aggregate per-filament usage.
    let mut all_filaments: Vec<u8> = filament_mm_by_slot
        .keys()
        .chain(flush_by_filament.keys())
        .copied()
        .collect();
    all_filaments.sort_unstable();
    all_filaments.dedup();
    if all_filaments.is_empty() && filament_mm > 0.0 {
        all_filaments.push(0);
    }
    let mut filament_usage = Vec::with_capacity(all_filaments.len());
    let mut total_flush_volume_mm3 = 0.0;
    let mut total_cost = 0.0;
    for fid in all_filaments {
        let len_mm = filament_mm_by_slot.get(&fid).copied().unwrap_or(0.0);
        let vol_cm3 = if filament_area > 0.0 {
            len_mm * filament_area * 0.001
        } else {
            0.0
        };
        let weight_g = vol_cm3 * settings.filament_density_g_cm3;
        let cost = (weight_g / 1000.0) * settings.filament_cost.max(0.0);
        let flush_mm3 = flush_by_filament.get(&fid).copied().unwrap_or(0.0);
        let pt_mm = prime_tower_mm_by_slot.get(&fid).copied().unwrap_or(0.0);
        let pt_g = if filament_area > 0.0 {
            pt_mm * filament_area * 0.001 * settings.filament_density_g_cm3
        } else {
            0.0
        };
        total_flush_volume_mm3 += flush_mm3;
        total_cost += cost;
        let ext = filament_extruder_seen
            .get(&fid)
            .copied()
            .unwrap_or_else(|| settings.filament_extruder_index(fid as usize).min(255) as u8);
        filament_usage.push(FilamentUsage {
            filament_id: fid,
            extruder_id: ext,
            length_mm: len_mm,
            volume_cm3: vol_cm3,
            weight_g,
            cost,
            flush_volume_mm3: flush_mm3,
            prime_tower_g: pt_g,
        });
    }

    // Aggregate per-extruder (H2C L/R) usage and per-feature time breakdown.
    let mut ext_map: BTreeMap<u8, (f64, f64, usize)> = BTreeMap::new();
    let mut feat_map: BTreeMap<usize, (MoveRole, f64)> = BTreeMap::new();
    for m in &moves {
        if m.role == MoveRole::Seam {
            continue;
        }
        let e_entry = ext_map.entry(m.extruder_id).or_insert((0.0, 0.0, 0));
        e_entry.0 += f64::from(m.time_s);
        if m.role.is_extrusion() && m.e_delta_mm > 0.0 {
            e_entry.1 += f64::from(m.e_delta_mm);
        }
        e_entry.2 += 1;

        let f_entry = feat_map.entry(m.role as usize).or_insert((m.role, 0.0));
        f_entry.1 += f64::from(m.time_s);
    }
    let extruder_usage: Vec<ExtruderUsage> = ext_map
        .into_iter()
        .map(|(eid, (t, f_mm, cnt))| {
            let g = if filament_area > 0.0 {
                f_mm * filament_area * 0.001 * settings.filament_density_g_cm3
            } else {
                0.0
            };
            ExtruderUsage {
                extruder_id: eid,
                time_s: t,
                filament_mm: f_mm,
                filament_g: g,
                move_count: cnt,
            }
        })
        .collect();
    let denom = time_s.max(1e-9);
    let mut feature_times: Vec<FeatureTime> = feat_map
        .into_values()
        .filter(|(_, t)| *t > 0.0)
        .map(|(role, t)| FeatureTime {
            role,
            time_s: t,
            fraction: (t / denom).clamp(0.0, 1.0) as f32,
        })
        .collect();
    feature_times.sort_by(|a, b| b.time_s.total_cmp(&a.time_s));

    ProcessedToolpath {
        summary: ProcessorResult {
            time_s,
            filament_mm,
            filament_cm3,
            filament_g,
            move_count,
        },
        moves,
        layer_zs,
        layer_times_s,
        layer_move_ends,
        filament_usage,
        extruder_usage,
        feature_times,
        toolchange_count,
        total_flush_volume_mm3,
        total_cost,
    }
}

fn synchronize_motion_indexed(
    blocks: &mut Vec<TimeBlock>,
    indices: &mut Vec<usize>,
    moves: &mut [ProcessedMove],
    prev_state: &mut Option<PrevMove>,
    pending_dwell_s: &mut f64,
) -> f64 {
    if blocks.len() < 2 {
        return 0.0;
    }
    plan_blocks(blocks);
    let mut sum = 0.0;
    for (block, &idx) in blocks.iter().zip(indices.iter()) {
        let dt = block.time();
        sum += dt;
        if let Some(m) = moves.get_mut(idx) {
            m.time_s = dt as f32;
        }
    }
    let time = sum + std::mem::take(pending_dwell_s);
    blocks.clear();
    indices.clear();
    *prev_state = None;
    time
}

fn synchronize_motion(
    blocks: &mut Vec<TimeBlock>,
    prev_state: &mut Option<PrevMove>,
    pending_dwell_s: &mut f64,
) -> f64 {
    // TimeMachine::calculate_time retains both lone blocks and additional time.
    if blocks.len() < 2 {
        return 0.0;
    }
    plan_blocks(blocks);
    // G4's additional times all have erNone, so C++ merges them into one sum.
    let time = blocks.iter().map(TimeBlock::time).sum::<f64>() + std::mem::take(pending_dwell_s);
    blocks.clear();
    *prev_state = None;
    time
}

fn strip_comment(line: &str) -> &str {
    match line.find(';') {
        Some(i) => &line[..i],
        None => line,
    }
}

fn is_arc_cmd(upper: &str) -> bool {
    matches!(upper.split_whitespace().next(), Some("G2" | "G3"))
}

/// C++ `GCodeProcessor::process_G2_G3` length. `P1` is a full XY circle.
fn arc_move_length(upper: &str, x: f64, y: f64, nx: f64, ny: f64, dz: f64) -> f64 {
    let i = parse_axis(upper, b'I').unwrap_or(0.0);
    let j = parse_axis(upper, b'J').unwrap_or(0.0);
    if i.abs() <= 1e-12 && j.abs() <= 1e-12 {
        let dx = nx - x;
        let dy = ny - y;
        return (dx * dx + dy * dy + dz * dz).sqrt();
    }
    if parse_axis(upper, b'P').is_some_and(|p| (p - 1.0).abs() < 1e-9) {
        2.0 * std::f64::consts::PI * (i * i + j * j).sqrt()
    } else {
        let is_ccw = matches!(upper.split_whitespace().next(), Some("G3"));
        let xy = calc_arc_length_mm((x, y), (nx, ny), (x + i, y + j), is_ccw);
        (xy * xy + dz * dz).sqrt()
    }
}

fn parse_axis(upper: &str, axis: u8) -> Option<f64> {
    let bytes = upper.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == axis && (i == 0 || bytes[i - 1].is_ascii_whitespace()) {
            let rest = &upper[i + 1..];
            let num: String = rest
                .chars()
                .take_while(|c| c.is_ascii_digit() || *c == '.' || *c == '-')
                .collect();
            if let Ok(v) = num.parse::<f64>() {
                return Some(v);
            }
        }
        i += 1;
    }
    None
}

fn apply_m204(upper: &str, print: &mut f64, travel: &mut f64, retract: &mut f64) {
    if let Some(s) = parse_axis(upper, b'S') {
        let v = s.max(1.0);
        *print = v;
        *travel = v;
        if let Some(t) = parse_axis(upper, b'T') {
            *retract = t.max(1.0);
        }
        return;
    }
    if let Some(p) = parse_axis(upper, b'P') {
        *print = p.max(1.0);
    }
    if let Some(r) = parse_axis(upper, b'R') {
        *retract = r.max(1.0);
    }
    if let Some(t) = parse_axis(upper, b'T') {
        *travel = t.max(1.0);
    }
}

#[derive(Clone, Copy)]
struct PrevMove {
    feedrate: f64,
    dir: [f64; 3],
    axis_feedrate: [f64; 3],
    safe_feedrate: f64,
}

struct TimeBlock {
    distance: f64,
    acceleration: f64,
    cruise: f64,
    entry: f64,
    exit: f64,
    max_entry: f64,
    safe: f64,
    nominal_length: bool,
}

impl TimeBlock {
    fn calculate_trapezoid(&self) -> (f64, f64, f64) {
        let mut cruise = self.cruise;
        let mut accelerate_until =
            estimated_acceleration_distance(self.entry, cruise, self.acceleration).max(0.0);
        let decelerate_distance =
            estimated_acceleration_distance(cruise, self.exit, -self.acceleration).max(0.0);
        let mut cruise_distance = self.distance - accelerate_until - decelerate_distance;
        if cruise_distance < 0.0 {
            accelerate_until =
                intersection_distance(self.entry, self.exit, self.acceleration, self.distance)
                    .clamp(0.0, self.distance);
            cruise_distance = 0.0;
            cruise = speed_from_distance(self.entry, accelerate_until, self.acceleration);
        }
        let decelerate_after = accelerate_until + cruise_distance;
        (accelerate_until, decelerate_after, cruise)
    }

    fn time(&self) -> f64 {
        let (accelerate_until, decelerate_after, cruise) = self.calculate_trapezoid();
        acceleration_time_from_distance(self.entry, accelerate_until, self.acceleration)
            + if cruise != 0.0 {
                (decelerate_after - accelerate_until) / cruise
            } else {
                0.0
            }
            + acceleration_time_from_distance(
                cruise,
                self.distance - decelerate_after,
                -self.acceleration,
            )
    }
}

fn build_block(
    distance: f64,
    cruise: f64,
    dir: [f64; 3],
    delta_xye: [f64; 3],
    acceleration: f64,
    settings: &SliceSettings,
    prev_state: &mut Option<PrevMove>,
) -> TimeBlock {
    let inv = 1.0 / distance;
    let axis_feedrate = [
        cruise * delta_xye[0] * inv,
        cruise * delta_xye[1] * inv,
        cruise * delta_xye[2] * inv,
    ];
    let abs_axis = [
        axis_feedrate[0].abs(),
        axis_feedrate[1].abs(),
        axis_feedrate[2].abs(),
    ];
    let mut safe = cruise;
    if abs_axis[0] > settings.xy_jerk_mm_s || abs_axis[1] > settings.xy_jerk_mm_s {
        safe = safe.min(settings.xy_jerk_mm_s);
    }
    if dir[2].abs() * cruise > settings.z_jerk_mm_s {
        safe = safe.min(settings.z_jerk_mm_s);
    }
    if abs_axis[2] > settings.e_jerk_mm_s {
        safe = safe.min(settings.e_jerk_mm_s);
    }

    let mut vmax_junction = safe;
    if let Some(prev) = prev_state
        .as_ref()
        .copied()
        .filter(|p| p.feedrate > PREVIOUS_FEEDRATE_THRESHOLD)
    {
        let prev_speed_larger = prev.feedrate > cruise;
        let smaller = if prev_speed_larger {
            cruise / prev.feedrate
        } else {
            prev.feedrate / cruise
        };
        vmax_junction = if prev_speed_larger {
            cruise
        } else {
            prev.feedrate
        };

        let mut v_factor = 1.0;
        let mut limited = false;
        let mut exit_v = [
            prev.feedrate * prev.dir[0],
            prev.feedrate * prev.dir[1],
            prev.feedrate * prev.dir[2],
        ];
        if prev_speed_larger {
            exit_v[0] *= smaller;
            exit_v[1] *= smaller;
            exit_v[2] *= smaller;
        }
        let entry_v = [cruise * dir[0], cruise * dir[1], cruise * dir[2]];
        let mut jerk_v = [
            (entry_v[0] - exit_v[0]).abs(),
            (entry_v[1] - exit_v[1]).abs(),
            (entry_v[2] - exit_v[2]).abs(),
        ];
        let max_jerk = [
            settings.xy_jerk_mm_s,
            settings.xy_jerk_mm_s,
            settings.z_jerk_mm_s,
        ];
        for i in 0..3 {
            if jerk_v[i] > max_jerk[i] && max_jerk[i] > 0.0 {
                v_factor *= max_jerk[i] / jerk_v[i];
                jerk_v[0] *= v_factor;
                jerk_v[1] *= v_factor;
                jerk_v[2] *= v_factor;
                limited = true;
            }
        }

        let mut v_exit_e = prev.axis_feedrate[2];
        let mut v_entry_e = axis_feedrate[2];
        if prev_speed_larger {
            v_exit_e *= smaller;
        }
        if limited {
            v_exit_e *= v_factor;
            v_entry_e *= v_factor;
        }
        let e_jerk = axis_jerk(v_exit_e, v_entry_e);
        if settings.e_jerk_mm_s > 0.0 && e_jerk > settings.e_jerk_mm_s {
            v_factor *= settings.e_jerk_mm_s / e_jerk;
            limited = true;
        }
        if limited {
            vmax_junction *= v_factor;
        }
        let threshold = vmax_junction * 0.99;
        if prev.safe_feedrate > threshold && safe > threshold {
            vmax_junction = safe;
        }
    }

    let v_allowable = max_allowable_speed(-acceleration, safe, distance);
    let entry = vmax_junction.min(v_allowable);
    *prev_state = Some(PrevMove {
        feedrate: cruise,
        dir,
        axis_feedrate,
        safe_feedrate: safe,
    });
    TimeBlock {
        distance,
        acceleration,
        cruise,
        entry,
        exit: safe,
        max_entry: vmax_junction,
        safe,
        nominal_length: cruise <= v_allowable,
    }
}

fn axis_jerk(v_exit: f64, v_entry: f64) -> f64 {
    if v_exit > v_entry {
        if v_entry > 0.0 || v_exit < 0.0 {
            v_exit - v_entry
        } else {
            v_exit.max(-v_entry)
        }
    } else if v_entry < 0.0 || v_exit > 0.0 {
        v_entry - v_exit
    } else {
        (-v_exit).max(v_entry)
    }
}

fn plan_blocks(blocks: &mut [TimeBlock]) {
    if blocks.is_empty() {
        return;
    }
    for i in 0..blocks.len().saturating_sub(1) {
        if !blocks[i].nominal_length && blocks[i].entry < blocks[i + 1].entry {
            let entry = blocks[i + 1].entry.min(max_allowable_speed(
                -blocks[i].acceleration,
                blocks[i].entry,
                blocks[i].distance,
            ));
            blocks[i + 1].entry = entry;
        }
    }
    for i in (1..blocks.len()).rev() {
        if (blocks[i - 1].entry - blocks[i - 1].max_entry).abs() > 1e-9 {
            blocks[i - 1].entry =
                if !blocks[i - 1].nominal_length && blocks[i - 1].max_entry > blocks[i].entry {
                    blocks[i - 1].max_entry.min(max_allowable_speed(
                        -blocks[i - 1].acceleration,
                        blocks[i].entry,
                        blocks[i - 1].distance,
                    ))
                } else {
                    blocks[i - 1].max_entry
                };
        }
    }
    for i in 0..blocks.len().saturating_sub(1) {
        blocks[i].exit = blocks[i + 1].entry;
    }
    if let Some(last) = blocks.last_mut() {
        last.exit = last.safe;
    }
}

fn estimated_acceleration_distance(initial: f64, target: f64, acceleration: f64) -> f64 {
    if acceleration == 0.0 {
        0.0
    } else {
        (target * target - initial * initial) / (2.0 * acceleration)
    }
}

fn intersection_distance(initial: f64, final_rate: f64, acceleration: f64, distance: f64) -> f64 {
    if acceleration == 0.0 {
        0.0
    } else {
        (2.0 * acceleration * distance - initial * initial + final_rate * final_rate)
            / (4.0 * acceleration)
    }
}

fn speed_from_distance(initial: f64, distance: f64, acceleration: f64) -> f64 {
    (initial * initial + 2.0 * acceleration * distance)
        .max(0.0)
        .sqrt()
}

fn max_allowable_speed(acceleration: f64, target: f64, distance: f64) -> f64 {
    (target * target - 2.0 * acceleration * distance)
        .max(0.0)
        .sqrt()
}

fn acceleration_time_from_distance(initial: f64, distance: f64, acceleration: f64) -> f64 {
    if acceleration == 0.0 {
        0.0
    } else {
        (speed_from_distance(initial, distance, acceleration) - initial) / acceleration
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_same_moves(actual: &str, expected: &str) {
        let settings = SliceSettings::default();
        let actual = process_gcode(actual, &settings);
        let expected = process_gcode(expected, &settings);
        assert_eq!(actual.move_count, expected.move_count);
        assert!(
            (actual.filament_mm - expected.filament_mm).abs() < 1e-9,
            "filament: {actual:?} != {expected:?}"
        );
        assert!(
            (actual.time_s - expected.time_s).abs() < 1e-9,
            "time: {actual:?} != {expected:?}"
        );
    }

    #[test]
    fn relative_modes_preserve_omitted_axes_and_mode_precedence() {
        assert_same_moves(
            "G1 X10 Y20 Z1 E1 F600\nG91\nM82\nG1 X5 E2\nG1 Y5\nG90\nG1 X20 E4\nM83\nG90\nG1 X25 E2\nM82\nG1 X30 E7\n",
            "G1 X10 Y20 Z1 E1 F600\nG1 X15 E3\nG1 Y25\nG1 X20 E4\nG1 X25 E6\nG1 X30 E7\n",
        );
    }

    #[test]
    fn relative_arc_endpoints_and_extrusion_match_absolute_moves() {
        assert_same_moves(
            "G1 X10 F600\nG91\nM83\nG3 X-10 Y10 I-10 J0 E1\nG3 X-10 Y-10 I0 J-10 E1\n",
            "G1 X10 F600\nG3 X0 Y10 I-10 J0 E1\nG3 X-10 Y0 I0 J-10 E2\n",
        );
    }

    #[test]
    fn bare_g92_resets_all_coordinate_origins() {
        assert_same_moves(
            "G1 X10 Y20 Z1 E2 F600\nG92\nG1 X5 E1\nG1 Y5 Z2 E2\n",
            "G1 X10 Y20 Z1 E2 F600\nG4 S0\nG1 X15 E3\nG1 Y25 Z3 E4\n",
        );
    }

    #[test]
    fn g92_e_sets_position_without_resetting_modes_or_xyz() {
        assert_same_moves(
            "G1 X10 Y20 E2 F600\nM83\nG92 X0 E0\nG1 X5 E1\nG91\nG92 Y0 E0\nG1 Y5 E2\n",
            "G1 X10 Y20 E2 F600\nG1 X15 E3\nG1 Y25 E5\n",
        );
        assert_same_moves(
            "G1 X10 E2 F600\nG92 A0 B0\nG1 X15 E3\n",
            "G1 X10 E2 F600\nG4 S0\nG1 X15 E3\n",
        );
    }

    #[test]
    fn command_tokens_do_not_turn_other_g_codes_into_linear_moves() {
        for command in ["G10", "G11", "G17", "G100", "G01", "G1.0", "G0X9"] {
            assert_same_moves(
                &format!("G1 X10 E1 F600\n{command} X99 E99 F60\nG1 X20 E2\n"),
                "G1 X10 E1 F600\nG1 X20 E2\n",
            );
        }
        assert_same_moves(" g1\tX10 E1 F600 ; comment\n", "G1 X10 E1 F600\n");
    }

    #[test]
    fn dwell_seconds_and_milliseconds_use_s_precedence() {
        let settings = SliceSettings::default();
        for (command, seconds) in [
            ("G4 S2", 2.0),
            ("G4 P1500", 1.5),
            ("G4 P9000 S2", 2.0),
            ("G4 S0 P9000", 0.0),
            ("G4", 0.0),
        ] {
            let segment = "G1 X10 F600\nG1 X20\n";
            let motion_time = process_gcode(segment, &settings).time_s;
            let result = process_gcode(&format!("{command}\n{segment}"), &settings);
            assert!(
                (result.time_s - motion_time - seconds).abs() < 1e-9,
                "{command}: {result:?}"
            );
            assert_eq!(result.move_count, 2);
        }
    }

    #[test]
    fn terminal_dwell_remains_buffered_without_two_pending_moves() {
        let settings = SliceSettings::default();
        for gcode in ["G4 S2\n", "G4 S2\nG4 S3\n"] {
            assert_eq!(process_gcode(gcode, &settings).time_s, 0.0);
        }
        let segment = "G1 X10 F6000\nG1 X20\n";
        let motion_time = process_gcode(segment, &settings).time_s;
        let result = process_gcode(&format!("{segment}G4 S2\nG4 S3\n"), &settings);
        assert!((result.time_s - motion_time - 2.0).abs() < 1e-9);

        // Lone-motion timing predates this patch; only check that it cannot drain dwell.
        let lone = "G1 X10 F6000\n";
        assert_same_moves(&format!("{lone}G4 S2\n"), lone);
    }

    #[test]
    fn buffered_dwell_drains_once_after_subsequent_motion() {
        let settings = SliceSettings::default();
        let segment = "G1 X10 F6000\nG1 X20\n";
        let motion_time = process_gcode(segment, &settings).time_s;
        for barrier in ["", "G4 S0\n", "G92 X20\n"] {
            let result = process_gcode(&format!("G4 S2\nG4 S3\n{segment}{barrier}"), &settings);
            assert!((result.time_s - motion_time - 5.0).abs() < 1e-9);
        }
        let result = process_gcode(
            &format!("{segment}G4 S2\nG4 S3\nG1 X30\nG1 X40\nG4 S4\n"),
            &settings,
        );
        assert!((result.time_s - 2.0 * motion_time - 9.0).abs() < 1e-9);
    }

    #[test]
    fn dwell_and_xyz_g92_synchronize_queued_motion() {
        let settings = SliceSettings::default();
        let segment = "G1 X10 F6000\nG1 X20\n";
        let expected = 2.0 * process_gcode(segment, &settings).time_s;
        for barrier in ["G4 S0", "G4 P0", "G92 X20"] {
            let result = process_gcode(&format!("{segment}{barrier}\nG1 X30\nG1 X40\n"), &settings);
            assert!(
                (result.time_s - expected).abs() < 1e-9,
                "{barrier}: {result:?}, expected {expected}"
            );
            assert_eq!(result.move_count, 4);
        }
        let result = process_gcode(&format!("{segment}G4 S2\nG1 X30\nG1 X40\n"), &settings);
        assert!((result.time_s - expected - 2.0).abs() < 1e-9);
        assert_same_moves(
            &format!("{segment}G4\nG92 E0\nG1 X30\nG1 X40\n"),
            &format!("{segment}G1 X30\nG1 X40\n"),
        );
    }

    #[test]
    fn synchronization_retains_a_single_pending_block_like_cpp() {
        let settings = SliceSettings::default();
        let uninterrupted = process_gcode("G1 X10 F6000\nG1 X20\n", &settings);
        let paused = process_gcode("G1 X10 F6000\nG4 S2\nG1 X20\n", &settings);
        assert!((paused.time_s - uninterrupted.time_s - 2.0).abs() < 1e-9);
        assert_eq!(paused.move_count, 2);
    }

    #[test]
    fn g92_e_preserves_the_origin_from_a_bare_g92() {
        assert_same_moves(
            "G1 X10 E2 F600\nG92\nG92 E0\nG1 X5 E1\n",
            "G1 X10 E2 F600\nG4 S0\nG1 X15 E5\n",
        );
    }

    #[test]
    fn time_dhms_matches_cpp_layout() {
        assert_eq!(format_time_dhms(3.0), "3s");
        assert_eq!(format_time_dhms(75.0), "1m 15s");
        assert_eq!(format_time_dhms(3661.0), "1h 1m 1s");
    }

    #[test]
    fn long_extrusion_is_mostly_cruise() {
        let settings = SliceSettings::default();
        let gcode = "G90\nG0 X0 Y0 F6000\nG1 X100 Y0 E2 F3000\n";
        let stats = process_gcode(gcode, &settings);
        assert_eq!(stats.move_count, 1);
        assert!((stats.filament_mm - 2.0).abs() < 1e-9);
        assert!(
            (stats.time_s - 2.0).abs() < 0.05,
            "expected ~2s cruise, got {}",
            stats.time_s
        );
        let area = std::f64::consts::PI * (1.75_f64 * 0.5).powi(2);
        assert!((stats.filament_cm3 - 2.0 * area * 0.001).abs() < 1e-9);
        assert!((stats.filament_g - stats.filament_cm3 * 1.24).abs() < 1e-9);
    }

    #[test]
    fn spiral_p1_counts_full_circle_time() {
        let settings = SliceSettings::default();
        let gcode = "G90\nG0 X0 Y0 F6000\nG17\nG2 Z0.400 I1.000 J0.000 P1 F600\n";
        let stats = process_gcode(gcode, &settings);
        let expect = 2.0 * std::f64::consts::PI / 10.0;
        assert_eq!(stats.move_count, 1);
        assert!(
            (stats.time_s - expect).abs() < 0.05,
            "expected ~{expect}s for 2π mm at 10 mm/s, got {}",
            stats.time_s
        );
    }

    #[test]
    fn extrusion_g3_uses_arc_length_not_chord() {
        let settings = SliceSettings::default();
        let gcode = "G90\nG92 X20 Y10\nG3 X10 Y20 I-10.000 J0.000 E1 F3000\n";
        let stats = process_gcode(gcode, &settings);
        let arc_mm = 10.0 * std::f64::consts::PI / 2.0;
        let expect = arc_mm / 50.0;
        assert_eq!(stats.move_count, 1);
        assert!(
            (stats.time_s - expect).abs() < 0.05,
            "expected ~{expect}s for quarter-circle, got {}",
            stats.time_s
        );
        assert!((stats.filament_mm - 1.0).abs() < 1e-9);
    }

    #[test]
    fn footer_uses_bambu_placeholders() {
        let stats = ProcessorResult {
            time_s: 75.0,
            filament_mm: 100.0,
            filament_cm3: 0.24,
            filament_g: 0.30,
            move_count: 1,
        };
        let footer = stats.footer_lines();
        assert!(footer.contains("; model printing time: 1m 15s; total estimated time: 1m 15s"));
        assert!(footer.contains("; total filament weight [g] : 0.30"));
        assert!(footer.contains("; total filament volume [cm^3] : 0.24"));
        assert!(footer.contains("; total filament length [mm] : 100.00"));
    }

    #[test]
    fn retract_e_only_counts_time() {
        let settings = SliceSettings {
            retract_acceleration_mm_s2: 1500.0,
            ..SliceSettings::default()
        };
        let gcode = "G90\nG1 E-30 F1800\n";
        let stats = process_gcode(gcode, &settings);
        assert_eq!(stats.move_count, 1);
        assert!(
            (0.8..1.3).contains(&stats.time_s),
            "30 mm retract at 30 mm/s should be ~1s, got {}",
            stats.time_s
        );
        assert!(stats.filament_mm.abs() < 1e-9);
    }

    #[test]
    fn m204_p_sets_print_acceleration() {
        let settings = SliceSettings::default();
        let fast = process_gcode("G90\nG1 X50 Y0 E1 F3000\n", &settings);
        let slow = process_gcode("G90\nM204 P50\nG1 X50 Y0 E1 F3000\n", &settings);
        assert!(
            slow.time_s > fast.time_s + 0.2,
            "print accel 50 should stretch trapezoid vs 10000 (fast {}s slow {}s)",
            fast.time_s,
            slow.time_s
        );
        assert!((fast.filament_mm - slow.filament_mm).abs() < 1e-9);
    }
}
