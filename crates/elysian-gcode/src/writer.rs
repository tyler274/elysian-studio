//! Orchestrate one G-code export: envelope, per-layer roles, cooling, placeholders.

use std::fmt::Write as _;

use elysian_config::{
    expand_placeholders, Flow, FlowRole, PlaceholderContext, PrintAccel, SliceSettings,
    WallSequence,
};
use elysian_geom::{offset_polygons, Polygon, Polyline};
use elysian_slicer::{Layer, RegionFills, SliceResult};

use crate::envelope::first_layer_print_box;
use crate::motion::{lift_overhangs_in_window, Writer};
use crate::paths::{overhang_rings, Extrude};
use crate::processor::ProcessedToolpath;
use crate::GcodeError;

/// Optional overrides for G-code generation (H2C toolchange templates, origin, by-object G-code).
#[derive(Debug, Clone, Default)]
pub struct GcodeOptions<'a> {
    /// Custom `change_filament_gcode` template expanded on every toolchange.
    /// When `None` or empty, falls back to standard `T{t}` + optional standby `M104`.
    pub change_filament_gcode: Option<&'a str>,
    /// XY coordinate translation applied to emitted G-code (`GCode::set_origin`).
    pub origin_xy: (f64, f64),
    /// Custom G-code template emitted between sequential objects when
    /// `print_sequence = "by object"` (`complete_objects`).
    pub between_objects_gcode: Option<&'a str>,
}

/// Placeholder context values for [`expand_change_filament_gcode`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ToolchangeContext {
    pub previous_extruder: i32,
    pub next_extruder: i32,
    pub previous_filament: i32,
    pub next_filament: i32,
    pub toolchange_count: usize,
    pub flush_volume_mm3: f64,
    pub flush_length_mm: f64,
    pub layer_num: usize,
    pub total_layer_count: usize,
    pub layer_z_mm: f64,
    pub max_layer_z_mm: f64,
}

/// Expand a BambuStudio / P1P / X1C / A1 / H2C `change_filament_gcode` template
/// with full toolchange placeholder variables.
pub fn expand_change_filament_gcode(
    template: &str,
    settings: &SliceSettings,
    tc: &ToolchangeContext,
) -> String {
    let mut ctx = PlaceholderContext::new();
    let prev_nozzle =
        settings.effective_filament_extruder_index(tc.previous_filament.max(0) as usize) as i32;
    let next_nozzle =
        settings.effective_filament_extruder_index(tc.next_filament.max(0) as usize) as i32;
    let prev_hotend = settings.filament_hotend_index(tc.previous_filament.max(0) as usize) as i32;
    let next_hotend = settings.filament_hotend_index(tc.next_filament.max(0) as usize) as i32;
    ctx.set("previous_extruder", tc.previous_extruder);
    ctx.set("next_extruder", tc.next_extruder);
    ctx.set("current_extruder", tc.next_extruder);
    ctx.set("current_extruder_id", tc.next_extruder);
    ctx.set("previous_filament", tc.previous_filament);
    ctx.set("next_filament", tc.next_filament);
    ctx.set("current_filament_id", tc.previous_filament);
    ctx.set("next_filament_id", tc.next_filament);
    ctx.set("current_hotend", prev_hotend);
    ctx.set("next_hotend", next_hotend);
    ctx.set("current_nozzle_id", prev_nozzle);
    ctx.set("next_nozzle_id", next_nozzle);
    ctx.set("toolchange_count", tc.toolchange_count);

    // Split flush_length into up to 4 flush stages matching Bambu Studio.
    let total_flush = tc.flush_length_mm.max(0.0);
    let f1 = total_flush.min(100.0);
    let rem1 = (total_flush - f1).max(0.0);
    let f2 = rem1.min(100.0);
    let rem2 = (rem1 - f2).max(0.0);
    let f3 = rem2.min(100.0);
    let f4 = (rem2 - f3).max(0.0);
    ctx.set("flush_volume", tc.flush_volume_mm3);
    ctx.set("flush_length", total_flush);
    ctx.set("flush_length_1", f1);
    ctx.set("flush_length_2", f2);
    ctx.set("flush_length_3", f3);
    ctx.set("flush_length_4", f4);

    ctx.set("layer_num", tc.layer_num);
    ctx.set("total_layer_count", tc.total_layer_count);
    ctx.set("layer_z", tc.layer_z_mm);
    ctx.set("max_layer_z", tc.max_layer_z_mm);
    ctx.set("initial_layer_print_height", settings.first_layer_height_mm);
    ctx.set(
        "initial_layer_acceleration",
        settings.initial_layer_acceleration_mm_s2,
    );
    ctx.set("default_acceleration", settings.default_acceleration_mm_s2);
    ctx.set("travel_acceleration", settings.travel_acceleration_mm_s2);

    let temp = i32::from(settings.temperature_c);
    let temp_init = i32::from(settings.temperature_initial_layer_c);
    let temp_high = if settings.nozzle_temperature_range_high > 0 {
        i32::from(settings.nozzle_temperature_range_high)
    } else {
        temp
    };
    ctx.set("old_filament_temp", temp);
    ctx.set("new_filament_temp", temp);
    ctx.set("nozzle_temperature", temp);
    ctx.set("nozzle_temperature_initial_layer", temp_init);
    ctx.set("nozzle_temperature_range_high", temp_high);
    ctx.set("flush_temperatures", temp_high);
    ctx.set_list(
        "filament_pre_cooling_temperature",
        [settings.filament_pre_cooling_temperature],
    );
    ctx.set_list(
        "filament_pre_cooling_temperature_nc",
        [settings.filament_pre_cooling_temperature_nc],
    );
    ctx.set(
        "temperature_vitrification",
        settings.temperature_vitrification_c,
    );
    ctx.set("filament_tower_interface_print_temp", temp);
    ctx.set("filament_tower_interface_purge_volume", 0.0);
    ctx.set("is_prime_tower_interface", 0);

    let fil_area = std::f64::consts::PI * (settings.filament_diameter_mm * 0.5).powi(2);
    let vol_speed = settings.filament_max_volumetric_speed_mm3_s.max(5.0);
    let e_feedrate = ((vol_speed / fil_area.max(1e-6)) * 60.0).clamp(60.0, 600.0);
    ctx.set("old_filament_e_feedrate", e_feedrate);
    ctx.set("new_filament_e_feedrate", e_feedrate);
    ctx.set("flush_volumetric_speeds", vol_speed);
    ctx.set("filament_max_volumetric_speed", vol_speed);

    let retract_tc = settings.retraction_length_mm.max(0.8);
    ctx.set("retract_length_toolchange", retract_tc);
    ctx.set("old_retract_length_toolchange", retract_tc);
    ctx.set("new_retract_length_toolchange", retract_tc);
    ctx.set("new_extruder_retracted_length", retract_tc);
    ctx.set("filament_retract_length_nc", retract_tc);
    ctx.set(
        "long_retraction_when_cut",
        i32::from(settings.long_retraction_when_cut),
    );
    ctx.set(
        "long_retractions_when_cut",
        i32::from(settings.long_retraction_when_cut),
    );
    ctx.set(
        "long_retraction_when_ec",
        i32::from(settings.long_retraction_when_ec),
    );
    ctx.set(
        "long_retractions_when_ec",
        i32::from(settings.long_retraction_when_ec),
    );
    ctx.set(
        "retraction_distance_when_cut",
        settings.retraction_distance_when_cut,
    );
    ctx.set(
        "retraction_distances_when_cut",
        settings.retraction_distance_when_cut,
    );
    ctx.set(
        "retraction_distance_when_ec",
        settings.retraction_distance_when_ec,
    );
    ctx.set("nozzle_diameter", settings.nozzle_diameter_mm);
    ctx.set("filament_ids", "GFA00");

    let (wt_x, wt_y) = settings.wipe_tower_center_mm();
    ctx.set("x_after_toolchange", wt_x);
    ctx.set("y_after_toolchange", wt_y);
    ctx.set("z_after_toolchange", tc.layer_z_mm);
    ctx.set("travel_point_1_x", wt_x);
    ctx.set("travel_point_1_y", wt_y);
    ctx.set("travel_point_2_x", wt_x);
    ctx.set("travel_point_2_y", wt_y);
    ctx.set("travel_point_3_x", wt_x);
    ctx.set("travel_point_3_y", wt_y);
    ctx.set(
        "wipe_tower_center_pos_valid",
        i32::from(settings.has_wipe_tower()),
    );
    ctx.set("wipe_tower_center_pos_x", wt_x);
    ctx.set("wipe_tower_center_pos_y", wt_y);
    ctx.set("has_wipe_tower", i32::from(settings.has_wipe_tower()));
    ctx.set("wipe_avoid_perimeter", 0);
    ctx.set("wipe_avoid_pos_x", wt_x);

    ctx.set("filament_type", settings.filament_type.clone());
    ctx.set("print_sequence", settings.print_sequence.clone());
    if settings.filament_map.is_empty() {
        ctx.set_list("filament_map", [1]);
    } else {
        ctx.set_list("filament_map", settings.filament_map.iter().copied());
    }
    if settings.nozzle_diameters_mm.is_empty() {
        ctx.set("nozzle_diameter_at_nozzle_id", settings.nozzle_diameter_mm);
    } else {
        ctx.set_list(
            "nozzle_diameter_at_nozzle_id",
            settings.nozzle_diameters_mm.iter().copied(),
        );
    }
    ctx.set("nozzle_volume_types", "Standard");
    ctx.set("filament_cooling_before_tower", 0);
    ctx.set("hotend_cooling_rate", 2.0);
    ctx.set("hotend_heating_rate", 3.0);

    expand_placeholders(template, &ctx)
}

/// Interleave multiple sliced objects into shared Z layers for by-layer printing.
/// Preserves per-object region/extruder assignments so multi-object, multi-filament
/// prints keep every object's walls, fills, supports, and tool assignments intact.
fn merge_objects_by_layer(objects: &[SliceResult], settings: &SliceSettings) -> SliceResult {
    const Z_EPS_MM: f64 = 1e-3;
    let mut z_buckets: Vec<f64> = Vec::new();
    for obj in objects {
        for layer in &obj.layers {
            if !z_buckets
                .iter()
                .any(|&z| (z - layer.print_z_mm).abs() <= Z_EPS_MM)
            {
                z_buckets.push(layer.print_z_mm);
            }
        }
    }
    z_buckets.sort_by(|a, b| a.total_cmp(b));

    let mut merged_layers = Vec::with_capacity(z_buckets.len());
    for (idx, z) in z_buckets.into_iter().enumerate() {
        let matching: Vec<&Layer> = objects
            .iter()
            .filter_map(|obj| {
                obj.layers
                    .iter()
                    .find(|l| (l.print_z_mm - z).abs() <= Z_EPS_MM)
            })
            .collect();
        let Some(&first) = matching.first() else {
            continue;
        };
        let mut combined = Layer {
            z_mm: first.z_mm,
            index: idx,
            height_mm: first.height_mm,
            print_z_mm: first.print_z_mm,
            contours: Vec::new(),
            outer_walls: Vec::new(),
            inner_walls: Vec::new(),
            gap_infill: Vec::new(),
            infill_region: Vec::new(),
            infill: Vec::new(),
            combined_infill: Vec::new(),
            combined_infill_height_mm: 0.0,
            solid_infill: Vec::new(),
            floating_vertical_shell: Vec::new(),
            floating_areas: Vec::new(),
            top_surface: Vec::new(),
            bottom_surface: Vec::new(),
            bridge: Vec::new(),
            support: Vec::new(),
            support_interface: Vec::new(),
            support_region: Vec::new(),
            skirt: Vec::new(),
            brim: Vec::new(),
            ironing: Vec::new(),
            support_ironing: Vec::new(),
            prime_tower: Vec::new(),
            top_region: Vec::new(),
            support_enforcer: Vec::new(),
            support_blocker: Vec::new(),
            region_infill: Vec::new(),
            region_settings: Vec::new(),
            region_outer_walls: Vec::new(),
            region_inner_walls: Vec::new(),
            region_gap_infill: Vec::new(),
            region_fills: Vec::new(),
            lift_overhangs: Vec::new(),
        };

        let any_region_cfg = matching.iter().any(|l| !l.region_settings.is_empty());
        for (oi, layer) in matching.iter().enumerate() {
            combined.contours.extend(layer.contours.iter().cloned());
            combined
                .outer_walls
                .extend(layer.outer_walls.iter().cloned());
            combined
                .inner_walls
                .extend(layer.inner_walls.iter().cloned());
            combined.gap_infill.extend(layer.gap_infill.iter().cloned());
            combined
                .infill_region
                .extend(layer.infill_region.iter().cloned());
            combined.infill.extend(layer.infill.iter().cloned());
            combined
                .combined_infill
                .extend(layer.combined_infill.iter().cloned());
            combined.combined_infill_height_mm = combined
                .combined_infill_height_mm
                .max(layer.combined_infill_height_mm);
            combined
                .solid_infill
                .extend(layer.solid_infill.iter().cloned());
            combined
                .floating_vertical_shell
                .extend(layer.floating_vertical_shell.iter().cloned());
            combined
                .floating_areas
                .extend(layer.floating_areas.iter().cloned());
            combined
                .top_surface
                .extend(layer.top_surface.iter().cloned());
            combined
                .bottom_surface
                .extend(layer.bottom_surface.iter().cloned());
            combined.bridge.extend(layer.bridge.iter().cloned());
            combined.support.extend(layer.support.iter().cloned());
            combined
                .support_interface
                .extend(layer.support_interface.iter().cloned());
            combined
                .support_region
                .extend(layer.support_region.iter().cloned());
            if oi == 0 || settings.skirt_per_object {
                combined.skirt.extend(layer.skirt.iter().cloned());
            }
            combined.brim.extend(layer.brim.iter().cloned());
            combined.ironing.extend(layer.ironing.iter().cloned());
            combined
                .support_ironing
                .extend(layer.support_ironing.iter().cloned());
            if oi == 0 {
                combined
                    .prime_tower
                    .extend(layer.prime_tower.iter().cloned());
            }
            combined.top_region.extend(layer.top_region.iter().cloned());
            combined
                .support_enforcer
                .extend(layer.support_enforcer.iter().cloned());
            combined
                .support_blocker
                .extend(layer.support_blocker.iter().cloned());
            combined
                .lift_overhangs
                .extend(layer.lift_overhangs.iter().cloned());

            if any_region_cfg {
                if !layer.region_settings.is_empty() {
                    let has_reg_walls =
                        layer.region_outer_walls.len() == layer.region_settings.len();
                    let has_reg_fills = layer.region_fills.len() == layer.region_settings.len();
                    for r in 0..layer.region_settings.len() {
                        combined
                            .region_settings
                            .push(layer.region_settings[r].clone());
                        if has_reg_walls {
                            combined
                                .region_infill
                                .push(layer.region_infill.get(r).cloned().unwrap_or_default());
                            combined
                                .region_outer_walls
                                .push(layer.region_outer_walls.get(r).cloned().unwrap_or_default());
                            combined
                                .region_inner_walls
                                .push(layer.region_inner_walls.get(r).cloned().unwrap_or_default());
                            combined
                                .region_gap_infill
                                .push(layer.region_gap_infill.get(r).cloned().unwrap_or_default());
                        } else {
                            combined.region_infill.push(layer.infill_region.clone());
                            combined.region_outer_walls.push(layer.outer_walls.clone());
                            combined.region_inner_walls.push(layer.inner_walls.clone());
                            combined.region_gap_infill.push(layer.gap_infill.clone());
                        }
                        if has_reg_fills {
                            combined
                                .region_fills
                                .push(layer.region_fills.get(r).cloned().unwrap_or_default());
                        } else {
                            combined.region_fills.push(RegionFills {
                                sparse: layer.infill.clone(),
                                combined: layer.combined_infill.clone(),
                                combined_height_mm: layer.combined_infill_height_mm,
                                solid: layer.solid_infill.clone(),
                                floating: layer.floating_vertical_shell.clone(),
                                floating_areas: layer.floating_areas.clone(),
                                top: layer.top_surface.clone(),
                                bottom: layer.bottom_surface.clone(),
                                bridge: layer.bridge.clone(),
                                top_region: layer.top_region.clone(),
                                ironing: layer.ironing.clone(),
                            });
                        }
                    }
                } else {
                    combined.region_settings.push(settings.clone());
                    combined.region_infill.push(layer.infill_region.clone());
                    combined.region_outer_walls.push(layer.outer_walls.clone());
                    combined.region_inner_walls.push(layer.inner_walls.clone());
                    combined.region_gap_infill.push(layer.gap_infill.clone());
                    combined.region_fills.push(RegionFills {
                        sparse: layer.infill.clone(),
                        combined: layer.combined_infill.clone(),
                        combined_height_mm: layer.combined_infill_height_mm,
                        solid: layer.solid_infill.clone(),
                        floating: layer.floating_vertical_shell.clone(),
                        floating_areas: layer.floating_areas.clone(),
                        top: layer.top_surface.clone(),
                        bottom: layer.bottom_surface.clone(),
                        bridge: layer.bridge.clone(),
                        top_region: layer.top_region.clone(),
                        ironing: layer.ironing.clone(),
                    });
                }
            }
        }
        merged_layers.push(combined);
    }

    SliceResult {
        layers: merged_layers,
    }
}

/// Sequential by-object export concatenates each object's layers (C++ `print_sequence`),
/// while by-layer export interleaves all objects cleanly by shared Z height.
pub fn write_gcode_for_objects(
    settings: &SliceSettings,
    objects: &[SliceResult],
) -> Result<String, GcodeError> {
    write_gcode_for_objects_with_options(settings, objects, &GcodeOptions::default())
}

pub fn write_gcode_for_objects_with_options(
    settings: &SliceSettings,
    objects: &[SliceResult],
    options: &GcodeOptions<'_>,
) -> Result<String, GcodeError> {
    match objects {
        [] => write_gcode_with_options(settings, &SliceResult { layers: Vec::new() }, options),
        [one] => write_gcode_with_options(settings, one, options),
        many if settings.print_sequence_by_object() => {
            // C++ `complete_objects` prints shorter objects before taller objects so
            // the gantry clears already-printed parts when resetting Z to layer 0.
            let mut order: Vec<usize> = (0..many.len()).collect();
            order.sort_by(|&a, &b| {
                let ha = many[a]
                    .layers
                    .iter()
                    .map(|l| l.print_z_mm)
                    .fold(0.0_f64, f64::max);
                let hb = many[b]
                    .layers
                    .iter()
                    .map(|l| l.print_z_mm)
                    .fold(0.0_f64, f64::max);
                ha.total_cmp(&hb)
            });
            let mut layers = Vec::new();
            let mut object_starts = Vec::new();
            for (oi, &idx) in order.iter().enumerate() {
                let obj = &many[idx];
                if obj.layers.is_empty() {
                    continue;
                }
                if !layers.is_empty() {
                    object_starts.push(layers.len());
                }
                let mut obj_layers = obj.layers.clone();
                if !settings.skirt_per_object && oi > 0 {
                    for layer in &mut obj_layers {
                        layer.skirt.clear();
                    }
                }
                layers.extend(obj_layers);
            }
            Ok(write_gcode_and_process_inner(
                settings,
                &SliceResult { layers },
                options,
                &object_starts,
            )?
            .0)
        }
        many => {
            let merged = merge_objects_by_layer(many, settings);
            write_gcode_with_options(settings, &merged, options)
        }
    }
}

pub fn write_gcode(settings: &SliceSettings, sliced: &SliceResult) -> Result<String, GcodeError> {
    write_gcode_with_options(settings, sliced, &GcodeOptions::default())
}

pub fn write_gcode_with_options(
    settings: &SliceSettings,
    sliced: &SliceResult,
    options: &GcodeOptions<'_>,
) -> Result<String, GcodeError> {
    Ok(write_gcode_and_process(settings, sliced, options)?.0)
}

/// Generate G-code AND return the structured [`ProcessedToolpath`] in a single
/// pipeline pass (avoids re-parsing the final G-code in callers like `elysian-ui`).
pub fn write_gcode_and_process(
    settings: &SliceSettings,
    sliced: &SliceResult,
    options: &GcodeOptions<'_>,
) -> Result<(String, ProcessedToolpath), GcodeError> {
    write_gcode_and_process_inner(settings, sliced, options, &[])
}

fn initial_active_extruder(settings: &SliceSettings, sliced: &SliceResult) -> i32 {
    for layer in &sliced.layers {
        for (r, cfg) in layer.region_settings.iter().enumerate() {
            if region_has_walls(layer, r) || region_has_fills(layer, r) {
                let fil = cfg.wall_filament.max(1);
                return (fil - 1).max(0);
            }
        }
    }
    for fil in [
        settings.wall_filament,
        settings.sparse_infill_filament,
        settings.solid_infill_filament,
        settings.support_filament,
        settings.support_interface_filament,
    ] {
        if fil > 0 {
            return (fil - 1).max(0);
        }
    }
    0
}

fn write_gcode_and_process_inner(
    settings: &SliceSettings,
    sliced: &SliceResult,
    options: &GcodeOptions<'_>,
    object_starts: &[usize],
) -> Result<(String, ProcessedToolpath), GcodeError> {
    let max_z = sliced
        .layers
        .iter()
        .map(|l| l.print_z_mm)
        .fold(0.0_f64, f64::max);
    let last_z = sliced.layers.last().map(|l| l.print_z_mm).unwrap_or(max_z);
    let mut w = Writer::new(settings);
    w.origin_xy = options.origin_xy;
    w.change_filament_gcode = options.change_filament_gcode.or_else(|| {
        let tpl = settings.change_filament_gcode.trim();
        (!tpl.is_empty()).then_some(tpl)
    });
    w.state.total_layers = sliced.layers.len();
    w.state.max_z = max_z;
    w.emit_header(max_z)?;
    let (start_ctx, end_ctx) =
        if settings.machine_start_gcode.is_empty() && settings.machine_end_gcode.is_empty() {
            (None, None)
        } else {
            let (first_min, first_size) = first_layer_print_box(sliced);
            let mut s_ctx = settings.placeholder_custom_gcode_context(
                0,
                sliced.layers.len(),
                max_z,
                first_min,
                first_size,
            );
            let init_ext = initial_active_extruder(settings, sliced);
            s_ctx.set("current_extruder", init_ext);
            s_ctx.set("current_extruder_id", init_ext);
            s_ctx.set("initial_extruder", init_ext);
            s_ctx.set("current_filament_id", init_ext);
            s_ctx.set("initial_filament_id", init_ext);

            let mut e_ctx = settings.placeholder_custom_gcode_context(
                sliced.layers.len().saturating_sub(1),
                sliced.layers.len(),
                max_z,
                first_min,
                first_size,
            );
            e_ctx.set("layer_z", last_z);
            (Some(s_ctx), Some(e_ctx))
        };
    w.emit_start(start_ctx.as_ref())?;

    let (object_min, object_max) = crate::timelapse::object_xy_bbox(sliced);
    let layer_active_tools: Vec<Vec<(i32, i32)>> = sliced
        .layers
        .iter()
        .map(|l| active_layer_region_tools(l, settings))
        .collect();
    for (layer_i, layer) in sliced.layers.iter().enumerate() {
        let is_new_object = object_starts.contains(&layer_i);
        let first = layer_i == 0 || is_new_object;
        w.state.layer_index = layer_i;
        w.state.lift_overhangs = lift_overhangs_in_window(&sliced.layers, layer.print_z_mm);
        // Grow internal_islands by overlap margin so infill endpoints extended by
        // `infill_wall_overlap` / `monotonic_travel_into_wall` stay inside the
        // internal region and skip needless wipe+retract+Z-hop cycles.
        let overlap_pad = settings.line_width_mm.max(0.4) * 0.75 + 0.15;
        let raw_internal: Vec<Polygon> = if !layer.infill_region.is_empty() {
            layer.infill_region.clone()
        } else {
            layer.region_infill.iter().flatten().cloned().collect()
        };
        w.state.internal_islands = if raw_internal.is_empty() {
            Vec::new()
        } else {
            offset_polygons(&raw_internal, overlap_pad)
        };
        w.state.support_islands = layer.support_region.clone();
        w.state.layer_contours = layer.contours.clone();
        let outer_walls: Vec<Polyline> = if !layer.outer_walls.is_empty() {
            layer.outer_walls.clone()
        } else {
            layer.region_outer_walls.iter().flatten().cloned().collect()
        };
        let inner_walls: Vec<Polyline> = if !layer.inner_walls.is_empty() {
            layer.inner_walls.clone()
        } else {
            layer.region_inner_walls.iter().flatten().cloned().collect()
        };
        w.state.outer_wall_paths = outer_walls.clone();
        w.state.wall_paths = outer_walls.into_iter().chain(inner_walls).collect();
        if layer_i > 0 && (settings.retract_when_changing_layer || is_new_object) {
            w.retract()?;
        }
        if is_new_object {
            let between_tpl = options
                .between_objects_gcode
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    let s = settings.printing_by_object_gcode.as_str();
                    (!s.is_empty()).then_some(s)
                });
            if let Some(tpl) = between_tpl {
                let mut b_ctx = PlaceholderContext::new();
                b_ctx.set("layer_num", layer_i);
                b_ctx.set("total_layer_count", sliced.layers.len());
                b_ctx.set("layer_z", layer.print_z_mm);
                b_ctx.set("max_layer_z", max_z);
                let expanded = expand_placeholders(tpl, &b_ctx);
                let trimmed = expanded.trim_end();
                if !trimmed.is_empty() {
                    w.out.push_str(trimmed);
                    w.out.push('\n');
                }
            }
        }
        w.begin_layer();
        writeln!(w.out, "; CHANGE_LAYER")?;
        // C++ `process_layer`: `; Z_HEIGHT: %g` then `; LAYER_HEIGHT: %g`.
        // First-layer height is print_z; later layers use the slice delta.
        let height = if first {
            layer.print_z_mm
        } else {
            layer.height_mm
        };
        writeln!(w.out, "; Z_HEIGHT: {}", layer.print_z_mm)?;
        writeln!(w.out, "; LAYER_HEIGHT: {height}")?;
        writeln!(w.out, ";LAYER:{}", layer.index)?;
        w.state.first_layer = first;
        w.state.layer_height_mm = layer.height_mm;
        w.state.layer_print_z_mm = layer.print_z_mm;
        if !(settings.spiral_mode && layer_i > 0) {
            w.emit_accel(settings.travel_acceleration_for_layer(first))?;
            writeln!(w.out, "G1 Z{:.3} F600", layer.print_z_mm)?;
            w.state.z = layer.print_z_mm;
            w.state.lifted = 0.0;
        }
        w.emit_layer_change_gcode(layer_i, layer.print_z_mm, sliced.layers.len(), max_z)?;
        if layer_i == 1 && !settings.layer_change_gcode.is_empty() {
            writeln!(w.out, "; open powerlost recovery")?;
            writeln!(w.out, "M1003 S1")?;
        }
        if layer_i == 1 {
            w.emit_scan_first_layer()?;
            w.emit_second_layer_temps()?;
        }
        writeln!(w.out, ";_SET_FAN_SPEED_CHANGING_LAYER")?;
        w.emit_wrapping_detection(layer_i, layer.print_z_mm, max_z)?;

        let object_first = layer_i == settings.raft_layers as usize;
        let flow_h = layer.height_mm;
        let feeds = LayerFeeds::for_layer(settings, first, layer.print_z_mm);
        let support_polys = if layer_i == 0 {
            None
        } else {
            overhang_rings(settings, sliced.layers.get(layer_i - 1))
        };
        let e = |paths, closed, print_f, role, role_first| {
            let flow = Flow::for_role(settings, role, flow_h, role_first);
            let factor = settings.gcode_path_flow_factor(role, first);
            Extrude {
                paths,
                closed,
                e_per_mm: flow.e_per_mm() * factor,
                print_f,
                mm3_per_mm: flow.mm3_per_mm() * factor,
                width_mm: flow.width_mm,
                arc_tolerance_mm: settings.arc_fit_tolerance_mm(role),
            }
        };

        w.emit_role(
            "Skirt",
            PrintAccel::Default,
            e(
                &layer.skirt,
                true,
                feeds.wall,
                FlowRole::ExternalPerimeter,
                // C++ `skirt_flow()` keeps first-layer width so loops stay aligned.
                true,
            ),
        )?;
        w.emit_role(
            "Brim",
            PrintAccel::Default,
            e(
                &layer.brim,
                true,
                feeds.wall,
                FlowRole::ExternalPerimeter,
                first,
            ),
        )?;
        if settings.prime_tower_lift_height_mm > 0.0 && !layer.prime_tower.is_empty() {
            let lift = layer.print_z_mm + settings.prime_tower_lift_height_mm;
            writeln!(
                w.out,
                "G1 Z{:.3} F{:.0}",
                lift,
                settings.prime_tower_lift_speed_mm_s.max(1.0) * 60.0
            )?;
            w.state.z = lift;
        }
        w.emit_role(
            "Prime tower",
            PrintAccel::Default,
            e(
                &layer.prime_tower,
                false,
                feeds.prime_tower,
                FlowRole::SupportMaterial,
                first,
            ),
        )?;
        if settings.prime_tower_lift_height_mm > 0.0 && !layer.prime_tower.is_empty() {
            writeln!(
                w.out,
                "G1 Z{:.3} F{:.0}",
                layer.print_z_mm,
                settings.prime_tower_lift_speed_mm_s.max(1.0) * 60.0
            )?;
            w.state.z = layer.print_z_mm;
        }
        if settings.support_filament > 0 && !layer.support.is_empty() {
            w.emit_toolchange(settings.support_filament)?;
        }
        w.emit_role(
            "Support",
            PrintAccel::Default,
            e(
                &layer.support,
                false,
                feeds.support,
                FlowRole::SupportMaterial,
                first,
            ),
        )?;
        if settings.support_interface_filament > 0 && !layer.support_interface.is_empty() {
            w.emit_toolchange(settings.support_interface_filament)?;
        }
        w.emit_role(
            "Support interface",
            PrintAccel::Default,
            e(
                &layer.support_interface,
                false,
                feeds.support_interface,
                FlowRole::SupportMaterial,
                first,
            ),
        )?;
        if !layer.support_ironing.is_empty() {
            // C++ `erSupportIroning` after support fills, before part ironing.
            let h = layer.height_mm * settings.support_ironing_flow.max(0.0);
            let flow = Flow::for_role(settings, FlowRole::SupportMaterial, h, first);
            let factor = settings.gcode_path_flow_factor(FlowRole::SupportMaterial, first);
            w.emit_role(
                "Support ironing",
                PrintAccel::Default,
                Extrude {
                    paths: &layer.support_ironing,
                    closed: false,
                    e_per_mm: flow.e_per_mm() * factor,
                    print_f: settings.support_ironing_speed_mm_s * 60.0,
                    mm3_per_mm: flow.mm3_per_mm() * factor,
                    width_mm: flow.width_mm,
                    arc_tolerance_mm: settings.arc_fit_tolerance_mm(FlowRole::SupportMaterial),
                },
            )?;
        }

        // C++ `is_infill_first && !first_layer`: infill before perimeters.
        // Ironing stays last (`extrude_infill(..., true)`).
        let has_region_cfgs = !layer.region_settings.is_empty();
        if !has_region_cfgs && w.state.current_tool.is_some() {
            w.emit_toolchange(settings.wall_filament.max(1))?;
        }
        let infill_first = settings.is_infill_first && !first;
        let emit_outer = |w: &mut Writer<'_>, paths: &[Polyline]| {
            w.set_print_role(PrintAccel::OuterWall);
            let flow = Flow::for_role(settings, FlowRole::ExternalPerimeter, flow_h, object_first);
            let factor = settings.gcode_path_flow_factor(FlowRole::ExternalPerimeter, first);
            w.emit_wall_paths(
                "Outer wall",
                Extrude {
                    paths,
                    closed: true,
                    e_per_mm: flow.e_per_mm() * factor,
                    print_f: feeds.wall,
                    mm3_per_mm: flow.mm3_per_mm() * factor,
                    width_mm: flow.width_mm,
                    arc_tolerance_mm: settings.arc_fit_tolerance_mm(FlowRole::ExternalPerimeter),
                },
                support_polys.as_deref(),
                settings.enable_overhang_speed,
                !first,
            )
        };
        let emit_inner = |w: &mut Writer<'_>, paths: &[Polyline]| {
            w.set_print_role(PrintAccel::InnerWall);
            let flow = Flow::for_role(settings, FlowRole::Perimeter, flow_h, object_first);
            let factor = settings.gcode_path_flow_factor(FlowRole::Perimeter, first);
            w.emit_wall_paths(
                "Inner wall",
                Extrude {
                    paths,
                    closed: true,
                    e_per_mm: flow.e_per_mm() * factor,
                    print_f: feeds.inner,
                    mm3_per_mm: flow.mm3_per_mm() * factor,
                    width_mm: flow.width_mm,
                    arc_tolerance_mm: settings.arc_fit_tolerance_mm(FlowRole::Perimeter),
                },
                support_polys.as_deref(),
                settings.enable_overhang_speed,
                !first,
            )
        };
        let emit_sequence = |w: &mut Writer<'_>,
                             outer: &[Polyline],
                             inner: &[Polyline],
                             gap: &[Polyline]|
         -> Result<(), GcodeError> {
            match settings.wall_sequence {
                WallSequence::OuterInner => {
                    emit_outer(w, outer)?;
                    emit_inner(w, inner)?;
                }
                WallSequence::InnerOuter => {
                    emit_inner(w, inner)?;
                    emit_outer(w, outer)?;
                }
                WallSequence::InnerOuterInner => {
                    // C++ classic: children-first remaining inners, outer,
                    // then depth-1 (`elrSecondPerimeter`).
                    let n = inner.len().min(outer.len());
                    let (first_inner, remaining) = inner.split_at(n);
                    let remaining: Vec<_> = remaining.iter().rev().cloned().collect();
                    emit_inner(w, &remaining)?;
                    emit_outer(w, outer)?;
                    emit_inner(w, first_inner)?;
                }
            }
            w.emit_role("Gap infill", PrintAccel::Default, {
                let flow = Flow::for_role(settings, FlowRole::Perimeter, flow_h, object_first);
                let factor = settings.gcode_path_flow_factor(FlowRole::Perimeter, first);
                Extrude {
                    paths: gap,
                    closed: false,
                    e_per_mm: flow.e_per_mm() * factor,
                    print_f: feeds.gap,
                    mm3_per_mm: flow.mm3_per_mm() * factor,
                    width_mm: flow.width_mm,
                    arc_tolerance_mm: settings.arc_fit_tolerance_mm(FlowRole::Perimeter),
                }
            })
        };
        let ctx = InfillCtx {
            settings,
            feeds: &feeds,
            first,
            object_first,
            flow_h,
        };
        let per_region_walls = !layer.region_settings.is_empty()
            && layer.region_outer_walls.len() == layer.region_settings.len()
            && layer.region_inner_walls.len() == layer.region_settings.len();
        let per_region_fills = !layer.region_fills.is_empty()
            && layer.region_fills.len() == layer.region_settings.len();
        let future_tools = &layer_active_tools[(layer_i + 1).min(layer_active_tools.len())..];
        if per_region_walls && per_region_fills && layer.region_settings.len() > 1 {
            // C++ `ToolOrdering`: group walls + fills per tool on multi-region layers
            // with layer-to-layer continuity, next-layer look-ahead, and flush-cost
            // minimization so each filament prints all its geometry contiguously.
            let order = order_layer_regions(
                layer,
                w.state.current_tool,
                future_tools,
                settings,
                |cfg| cfg.wall_filament,
                |r| region_has_walls(layer, r) || region_has_fills(layer, r),
            );
            for r in order {
                let cfg = &layer.region_settings[r];
                let outer = &layer.region_outer_walls[r];
                let inner = &layer.region_inner_walls[r];
                let gap = layer
                    .region_gap_infill
                    .get(r)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                let fills = &layer.region_fills[r];
                let has_walls = !outer.is_empty() || !inner.is_empty() || !gap.is_empty();
                let has_fills = fills.has_sparse() || fills.has_solid();
                if !has_walls && !has_fills {
                    continue;
                }
                for walls_now in [!infill_first, infill_first] {
                    if walls_now {
                        if has_walls {
                            w.emit_region_toolchange(cfg.wall_filament)?;
                            emit_sequence(&mut w, outer, inner, gap)?;
                        }
                    } else if has_fills {
                        emit_infill(
                            &mut w,
                            &ctx,
                            InfillBundle {
                                sparse: &fills.sparse,
                                combined: &fills.combined,
                                combined_h: fills.combined_height_mm,
                                solid: &fills.solid,
                                floating: &fills.floating,
                                floating_areas: &fills.floating_areas,
                                bridge: &fills.bridge,
                                bottom: &fills.bottom,
                                top: &fills.top,
                                sparse_filament: cfg.sparse_infill_filament,
                                solid_filament: cfg.solid_infill_filament,
                            },
                        )?;
                    }
                }
            }
        } else {
            for walls_now in [!infill_first, infill_first] {
                if walls_now {
                    if per_region_walls {
                        let order = order_layer_regions(
                            layer,
                            w.state.current_tool,
                            future_tools,
                            settings,
                            |cfg| cfg.wall_filament,
                            |r| region_has_walls(layer, r),
                        );
                        for r in order {
                            let cfg = &layer.region_settings[r];
                            let outer = &layer.region_outer_walls[r];
                            let inner = &layer.region_inner_walls[r];
                            let gap = layer
                                .region_gap_infill
                                .get(r)
                                .map(Vec::as_slice)
                                .unwrap_or(&[]);
                            if outer.is_empty() && inner.is_empty() && gap.is_empty() {
                                continue;
                            }
                            w.emit_region_toolchange(cfg.wall_filament)?;
                            emit_sequence(&mut w, outer, inner, gap)?;
                        }
                    } else {
                        emit_sequence(
                            &mut w,
                            &layer.outer_walls,
                            &layer.inner_walls,
                            &layer.gap_infill,
                        )?;
                    }
                } else if per_region_fills {
                    let order = order_layer_regions(
                        layer,
                        w.state.current_tool,
                        future_tools,
                        settings,
                        |cfg| cfg.sparse_infill_filament,
                        |r| region_has_fills(layer, r),
                    );
                    for r in order {
                        let cfg = &layer.region_settings[r];
                        let fills = &layer.region_fills[r];
                        emit_infill(
                            &mut w,
                            &ctx,
                            InfillBundle {
                                sparse: &fills.sparse,
                                combined: &fills.combined,
                                combined_h: fills.combined_height_mm,
                                solid: &fills.solid,
                                floating: &fills.floating,
                                floating_areas: &fills.floating_areas,
                                bridge: &fills.bridge,
                                bottom: &fills.bottom,
                                top: &fills.top,
                                sparse_filament: cfg.sparse_infill_filament,
                                solid_filament: cfg.solid_infill_filament,
                            },
                        )?;
                    }
                } else {
                    emit_infill(
                        &mut w,
                        &ctx,
                        InfillBundle {
                            sparse: &layer.infill,
                            combined: &layer.combined_infill,
                            combined_h: layer.combined_infill_height_mm,
                            solid: &layer.solid_infill,
                            floating: &layer.floating_vertical_shell,
                            floating_areas: &layer.floating_areas,
                            bridge: &layer.bridge,
                            bottom: &layer.bottom_surface,
                            top: &layer.top_surface,
                            sparse_filament: settings.sparse_infill_filament,
                            solid_filament: settings.solid_infill_filament,
                        },
                    )?;
                }
            }
        }
        if per_region_fills && layer.region_fills.iter().any(|rf| !rf.ironing.is_empty()) {
            for (r, rf) in layer.region_fills.iter().enumerate() {
                if rf.ironing.is_empty() {
                    continue;
                }
                let cfg = &layer.region_settings[r];
                if cfg.solid_infill_filament > 0 || w.state.current_tool.is_none() {
                    w.emit_region_toolchange(cfg.solid_infill_filament)?;
                }
                w.set_print_role(PrintAccel::Default);
                let iron_flow = Flow::for_ironing(cfg, layer.height_mm);
                let factor = cfg.gcode_path_flow_factor(FlowRole::SolidInfill, first);
                w.emit_feature("Ironing", iron_flow.width_mm)?;
                w.emit_marked(
                    cfg.ironing_fan_speed >= 0,
                    ";_IRONING_FAN_START",
                    ";_IRONING_FAN_END",
                    |w| {
                        w.emit_paths(Extrude {
                            paths: &rf.ironing,
                            closed: false,
                            e_per_mm: iron_flow.e_per_mm() * factor,
                            print_f: cfg.ironing_speed_mm_s * 60.0,
                            mm3_per_mm: iron_flow.mm3_per_mm() * factor,
                            width_mm: iron_flow.width_mm,
                            arc_tolerance_mm: cfg.arc_fit_tolerance_mm(FlowRole::TopSolidInfill),
                        })
                    },
                )?;
            }
        } else if !layer.ironing.is_empty() {
            if settings.solid_infill_filament > 0 || w.state.current_tool.is_none() {
                w.emit_region_toolchange(settings.solid_infill_filament)?;
            }
            w.set_print_role(PrintAccel::Default);
            let iron_flow = Flow::for_ironing(settings, layer.height_mm);
            // C++ `erIroning` is not top solid, so first-layer ironing still
            // takes `print_flow_ratio * initial_layer_flow_ratio`.
            let factor = settings.gcode_path_flow_factor(FlowRole::SolidInfill, first);
            w.emit_feature("Ironing", iron_flow.width_mm)?;
            w.emit_marked(
                settings.ironing_fan_speed >= 0,
                ";_IRONING_FAN_START",
                ";_IRONING_FAN_END",
                |w| {
                    w.emit_paths(Extrude {
                        paths: &layer.ironing,
                        // C++ ironing is `ExtrusionPath`, not a closed loop.
                        closed: false,
                        e_per_mm: iron_flow.e_per_mm() * factor,
                        print_f: settings.ironing_speed_mm_s * 60.0,
                        mm3_per_mm: iron_flow.mm3_per_mm() * factor,
                        width_mm: iron_flow.width_mm,
                        arc_tolerance_mm: settings.arc_fit_tolerance_mm(FlowRole::TopSolidInfill),
                    })
                },
            )?;
        }
        w.emit_time_lapse(layer_i, layer, object_min, object_max, max_z)?;
    }

    w.emit_end(end_ctx.as_ref())?;
    Ok(w.finish_processed(sliced.layers.len()))
}

fn region_has_walls(layer: &Layer, r: usize) -> bool {
    layer
        .region_outer_walls
        .get(r)
        .is_some_and(|p| !p.is_empty())
        || layer
            .region_inner_walls
            .get(r)
            .is_some_and(|p| !p.is_empty())
        || layer
            .region_gap_infill
            .get(r)
            .is_some_and(|p| !p.is_empty())
}

fn region_has_fills(layer: &Layer, r: usize) -> bool {
    layer
        .region_fills
        .get(r)
        .is_some_and(|f| f.has_sparse() || f.has_solid())
}

/// Distinct `(tool_cmd, filament_1based)` pairs that actually extrude on `layer`.
fn active_layer_region_tools(layer: &Layer, settings: &SliceSettings) -> Vec<(i32, i32)> {
    let mut out = Vec::new();
    for (r, cfg) in layer.region_settings.iter().enumerate() {
        if !region_has_walls(layer, r) && !region_has_fills(layer, r) {
            continue;
        }
        let fil = cfg.wall_filament.max(1);
        let t = settings.tool_command_for_filament(fil);
        if !out.iter().any(|&(et, _)| et == t) {
            out.push((t, fil));
        }
    }
    out
}

/// C++ `ToolOrdering` layer tool-order minimization:
/// 1. Filter to non-empty regions only.
/// 2. Keep the currently active tool (or implicit initial tool on layer 0) first
///    when present on the new layer.
/// 3. Look ahead to upcoming layers so the LAST tool of this layer matches a
///    tool used on the next layer (preferring single-tool continuation layers).
/// 4. Order any middle tools greedily by minimum flush volume.
/// 5. Group all regions sharing the same tool contiguously.
fn order_layer_regions(
    layer: &Layer,
    active_tool: Option<i32>,
    future_layer_tools: &[Vec<(i32, i32)>],
    settings: &SliceSettings,
    filament_of: impl Fn(&SliceSettings) -> i32,
    region_non_empty: impl Fn(usize) -> bool,
) -> Vec<usize> {
    let regions = &layer.region_settings;
    let region_pairs: Vec<Option<(i32, i32)>> = regions
        .iter()
        .enumerate()
        .map(|(r, cfg)| {
            if !region_non_empty(r) {
                return None;
            }
            let fil = filament_of(cfg).max(1);
            Some((settings.tool_command_for_filament(fil), fil))
        })
        .collect();

    let mut distinct: Vec<(i32, i32)> = Vec::new();
    for pair in region_pairs.iter().flatten() {
        if !distinct.iter().any(|&(t, _)| t == pair.0) {
            distinct.push(*pair);
        }
    }
    if distinct.len() <= 1 {
        return region_pairs
            .iter()
            .enumerate()
            .filter_map(|(i, p)| p.map(|_| i))
            .collect();
    }

    let start_tool = active_tool
        .unwrap_or_else(|| settings.tool_command_for_filament(settings.wall_filament.max(1)));
    let mut ordered_tools: Vec<(i32, i32)> = Vec::with_capacity(distinct.len());
    let mut remaining: Vec<(i32, i32)> = Vec::with_capacity(distinct.len());
    if let Some(pos) = distinct.iter().position(|&(t, _)| t == start_tool) {
        ordered_tools.push(distinct[pos]);
        for (i, &pair) in distinct.iter().enumerate() {
            if i != pos {
                remaining.push(pair);
            }
        }
    } else {
        remaining.extend(distinct);
    }

    // Look ahead to pick the best finishing tool (one that continues onto the next
    // non-empty layer, strongly preferring a single-tool continuation layer).
    let end_pair = if remaining.len() >= 2 {
        pick_lookahead_end_tool(&remaining, future_layer_tools)
    } else {
        None
    };
    if let Some(end_p) = end_pair {
        if let Some(pos) = remaining.iter().position(|&(t, _)| t == end_p.0) {
            remaining.remove(pos);
        }
    }

    // Greedily order middle tools by minimum flush volume from the previous filament.
    while !remaining.is_empty() {
        let next_idx = if let Some(&(_, prev_fil)) = ordered_tools.last() {
            remaining
                .iter()
                .enumerate()
                .min_by(|(_, &(_, fa)), (_, &(_, fb))| {
                    settings
                        .flush_volume_mm3(prev_fil, fa)
                        .total_cmp(&settings.flush_volume_mm3(prev_fil, fb))
                })
                .map(|(idx, _)| idx)
                .unwrap_or(0)
        } else {
            0
        };
        ordered_tools.push(remaining.remove(next_idx));
    }
    if let Some(end_p) = end_pair {
        ordered_tools.push(end_p);
    }

    let mut order = Vec::with_capacity(regions.len());
    for (t, _) in ordered_tools {
        for (i, pair) in region_pairs.iter().enumerate() {
            if pair.is_some_and(|(rt, _)| rt == t) {
                order.push(i);
            }
        }
    }
    order
}

fn pick_lookahead_end_tool(
    candidates: &[(i32, i32)],
    future_layer_tools: &[Vec<(i32, i32)>],
) -> Option<(i32, i32)> {
    for future in future_layer_tools {
        if future.is_empty() {
            continue;
        }
        // Only the very next non-empty layer matters for immediate handoff continuity.
        let mut best: Option<((i32, i32), usize)> = None;
        for &cand in candidates {
            if !future.iter().any(|&(ft, _)| ft == cand.0) {
                continue;
            }
            // Score: bonus if future layer is single-tool (eliminates toolchange on next layer),
            // plus consecutive run length of this tool across upcoming layers.
            let run_len = future_layer_tools
                .iter()
                .take_while(|lt| lt.iter().any(|&(ft, _)| ft == cand.0))
                .count();
            let score = if future.len() == 1 {
                100_000 + run_len
            } else {
                run_len
            };
            if best.is_none_or(|(_, bs)| score > bs) {
                best = Some((cand, score));
            }
        }
        return best.map(|(pair, _)| pair);
    }
    None
}

struct InfillCtx<'a> {
    settings: &'a SliceSettings,
    feeds: &'a LayerFeeds,
    first: bool,
    object_first: bool,
    flow_h: f64,
}

struct InfillBundle<'a> {
    sparse: &'a [Polyline],
    combined: &'a [Polyline],
    combined_h: f64,
    solid: &'a [Polyline],
    floating: &'a [Polyline],
    floating_areas: &'a [Polygon],
    bridge: &'a [Polyline],
    bottom: &'a [Polyline],
    top: &'a [Polyline],
    sparse_filament: i32,
    solid_filament: i32,
}

fn emit_infill(
    w: &mut Writer<'_>,
    ctx: &InfillCtx<'_>,
    bundle: InfillBundle<'_>,
) -> Result<(), GcodeError> {
    let settings = ctx.settings;
    let feeds = ctx.feeds;
    let first = ctx.first;
    let object_first = ctx.object_first;
    let flow_h = ctx.flow_h;
    if !bundle.sparse.is_empty() || !bundle.combined.is_empty() {
        w.emit_region_toolchange(bundle.sparse_filament)?;
    }
    w.emit_role(
        "Sparse infill",
        PrintAccel::SparseInfill,
        infill_extrude(
            ctx,
            bundle.sparse,
            false,
            feeds.sparse,
            FlowRole::SparseInfill,
            object_first,
        ),
    )?;
    if !bundle.combined.is_empty() {
        let h = bundle.combined_h.max(flow_h);
        let flow = Flow::for_role(settings, FlowRole::SparseInfill, h, object_first);
        let factor = settings.gcode_path_flow_factor(FlowRole::SparseInfill, first);
        w.emit_role(
            "Sparse infill",
            PrintAccel::SparseInfill,
            Extrude {
                paths: bundle.combined,
                closed: false,
                e_per_mm: flow.e_per_mm() * factor,
                print_f: feeds.sparse,
                mm3_per_mm: flow.mm3_per_mm() * factor,
                width_mm: flow.width_mm,
                arc_tolerance_mm: settings.arc_fit_tolerance_mm(FlowRole::SparseInfill),
            },
        )?;
    }
    if !bundle.solid.is_empty()
        || !bundle.floating.is_empty()
        || !bundle.bridge.is_empty()
        || !bundle.bottom.is_empty()
        || !bundle.top.is_empty()
    {
        w.emit_region_toolchange(bundle.solid_filament)?;
    }
    w.emit_role(
        "Internal solid infill",
        PrintAccel::Default,
        infill_extrude(
            ctx,
            bundle.solid,
            false,
            feeds.solid,
            FlowRole::SolidInfill,
            object_first,
        ),
    )?;
    w.emit_floating_shell_paths(
        infill_extrude(
            ctx,
            bundle.floating,
            false,
            feeds.vertical_shell,
            FlowRole::SolidInfill,
            object_first,
        ),
        bundle.floating_areas,
        feeds.bridge,
        first,
    )?;
    if !bundle.bridge.is_empty() {
        let bridge_flow = Flow::bridging_flow(
            settings,
            FlowRole::SolidInfill,
            flow_h,
            object_first,
            settings.thick_bridges,
        );
        let factor = settings.gcode_path_flow_factor(FlowRole::SolidInfill, first);
        w.emit_feature("Bridge", bridge_flow.width_mm)?;
        w.set_print_role(PrintAccel::Default);
        w.emit_marked(
            settings.overhang_fan_applies(5, true, false),
            ";_OVERHANG_FAN_START",
            ";_OVERHANG_FAN_END",
            |w| {
                w.emit_paths(Extrude {
                    paths: bundle.bridge,
                    closed: false,
                    e_per_mm: bridge_flow.e_per_mm() * factor,
                    print_f: feeds.bridge,
                    mm3_per_mm: bridge_flow.mm3_per_mm() * factor,
                    width_mm: bridge_flow.width_mm,
                    arc_tolerance_mm: settings.arc_fit_tolerance_mm(FlowRole::SolidInfill),
                })
            },
        )?;
    }
    w.emit_role(
        "Bottom surface",
        PrintAccel::Default,
        infill_extrude(
            ctx,
            bundle.bottom,
            false,
            feeds.wall,
            FlowRole::SolidInfill,
            object_first,
        ),
    )?;
    w.emit_role(
        "Top surface",
        PrintAccel::TopSurface,
        infill_extrude(
            ctx,
            bundle.top,
            false,
            feeds.top,
            FlowRole::TopSolidInfill,
            object_first,
        ),
    )?;
    Ok(())
}

fn infill_extrude<'a>(
    ctx: &InfillCtx<'_>,
    paths: &'a [Polyline],
    closed: bool,
    print_f: f64,
    role: FlowRole,
    role_first: bool,
) -> Extrude<'a> {
    let flow = Flow::for_role(ctx.settings, role, ctx.flow_h, role_first);
    let factor = ctx.settings.gcode_path_flow_factor(role, ctx.first);
    Extrude {
        paths,
        closed,
        e_per_mm: flow.e_per_mm() * factor,
        print_f,
        mm3_per_mm: flow.mm3_per_mm() * factor,
        width_mm: flow.width_mm,
        arc_tolerance_mm: ctx.settings.arc_fit_tolerance_mm(role),
    }
}

impl Writer<'_> {
    pub(crate) fn emit_feature(&mut self, feature: &str, width: f64) -> Result<(), GcodeError> {
        writeln!(self.out, "; FEATURE: {feature}")?;
        let changed = self
            .state
            .last_line_width
            .map(|prev| (prev - width).abs() > 1e-9)
            .unwrap_or(true);
        if changed {
            writeln!(self.out, "; LINE_WIDTH: {width}")?;
            self.state.last_line_width = Some(width);
        }
        Ok(())
    }

    fn emit_role(
        &mut self,
        feature: &str,
        role: PrintAccel,
        job: Extrude<'_>,
    ) -> Result<(), GcodeError> {
        if job.paths.is_empty() {
            return Ok(());
        }
        self.emit_feature(feature, job.width_mm)?;
        self.set_print_role(role);
        self.state.dest_is_support = feature == "Support";
        self.state.dest_is_prime_tower = feature == "Prime tower";
        self.emit_paths(job)
    }

    /// C++ `set_extruder`: retract, expand `change_filament_gcode` (or emit `T{t}`),
    /// record toolchange count & flush accounting.
    fn emit_toolchange(&mut self, filament_1based: i32) -> Result<(), GcodeError> {
        let next_fil = filament_1based.max(1);
        let t = self.settings.tool_command_for_filament(next_fil);
        if self.state.current_tool == Some(t)
            && self.state.current_filament.unwrap_or(next_fil) == next_fil
        {
            return Ok(());
        }
        let prev_fil = self
            .state
            .current_filament
            .unwrap_or(self.settings.wall_filament.max(1));
        if !self.settings.flush_into_objects
            && !self.settings.flush_into_infill
            && !(self.settings.flush_into_support && self.state.dest_is_support)
        {
            self.retract()?;
        }
        if self.settings.ooze_prevention
            && self.settings.filament_count > 1
            && self.settings.standby_temperature_delta_c != 0
        {
            let park = (i32::from(self.settings.temperature_c)
                + self.settings.standby_temperature_delta_c)
                .max(0);
            writeln!(self.out, "M104 S{park}")?;
        }
        self.state.toolchange_count += 1;
        let prev_hotend = self.settings.filament_hotend_index((prev_fil - 1) as usize);
        let next_hotend = self.settings.filament_hotend_index((next_fil - 1) as usize);
        let flush_volume_mm3 = if prev_hotend == next_hotend && prev_fil != next_fil {
            self.settings.flush_volume_mm3(prev_fil, next_fil)
        } else {
            0.0
        };
        let filament_area =
            std::f64::consts::PI * (self.settings.filament_diameter_mm * 0.5).powi(2);
        let flush_length_mm = if filament_area > 1e-9 {
            flush_volume_mm3 / filament_area
        } else {
            0.0
        };
        if let Some(tpl) = self.change_filament_gcode.filter(|s| !s.trim().is_empty()) {
            let tc = ToolchangeContext {
                // Bambu `change_filament_gcode` uses 0-based logical extruder/AMS slot
                // indices (`T[next_extruder]`, `M620 S[next_extruder]A`, `filament_map[next_extruder]`).
                previous_extruder: prev_fil - 1,
                next_extruder: next_fil - 1,
                previous_filament: prev_fil - 1,
                next_filament: next_fil - 1,
                toolchange_count: self.state.toolchange_count,
                flush_volume_mm3,
                flush_length_mm,
                layer_num: self.state.layer_index,
                total_layer_count: self.state.total_layers,
                layer_z_mm: self.state.layer_print_z_mm,
                max_layer_z_mm: self.state.max_z,
            };
            writeln!(self.out, "; FILAMENT_ID: {next_fil}")?;
            let expanded = expand_change_filament_gcode(tpl, self.settings, &tc);
            let trimmed = expanded.trim_end();
            if !trimmed.is_empty() {
                // Bambu `change_filament_gcode` emits relative purge extrusions and
                // may lift Z to `max_layer_z + 3`; bracket with M83/M82 + Z restore.
                writeln!(self.out, "M83")?;
                self.out.push_str(trimmed);
                self.out.push('\n');
                writeln!(self.out, "M82")?;
                writeln!(self.out, "G92 E0")?;
                self.state.e = 0.0;
                self.state.retracted = 0.0;
                self.state.lifted = 0.0;
                self.state.to_lift = 0.0;
                writeln!(
                    self.out,
                    "G1 Z{:.3} F{:.0}",
                    self.state.layer_print_z_mm,
                    self.settings.z_travel_speed_mm_s() * 60.0
                )?;
                self.state.z = self.state.layer_print_z_mm;
            }
        } else {
            if next_fil > 1 || self.state.current_tool.is_some() {
                writeln!(self.out, "; FILAMENT_ID: {next_fil}")?;
            }
            writeln!(self.out, "T{t}")?;
        }
        self.state.current_tool = Some(t);
        self.state.current_filament = Some(next_fil);
        if !self.settings.flush_into_objects {
            self.unretract()?;
        }
        Ok(())
    }

    /// Skip the first `T` when it matches the implicit start nozzle.
    fn emit_region_toolchange(&mut self, filament_1based: i32) -> Result<(), GcodeError> {
        let filament = filament_1based.max(1);
        let t = self.settings.tool_command_for_filament(filament);
        let implicit = self
            .settings
            .tool_command_for_filament(self.settings.wall_filament.max(1));
        if self.state.current_tool.is_none() && t == implicit {
            return Ok(());
        }
        self.emit_toolchange(filament)
    }
}

struct LayerFeeds {
    wall: f64,
    inner: f64,
    sparse: f64,
    gap: f64,
    solid: f64,
    vertical_shell: f64,
    support: f64,
    support_interface: f64,
    prime_tower: f64,
    bridge: f64,
    top: f64,
}

impl LayerFeeds {
    fn for_layer(settings: &SliceSettings, first: bool, print_z_mm: f64) -> Self {
        let first_f = settings.first_layer_speed_mm_s * 60.0;
        let slow = |mm_s: f64| settings.height_slowdown_speed_mm_s(print_z_mm, mm_s) * 60.0;
        Self {
            wall: if first {
                first_f
            } else {
                slow(settings.print_speed_mm_s)
            },
            inner: if first {
                first_f
            } else {
                slow(settings.inner_wall_speed_mm_s)
            },
            sparse: if first {
                settings.first_layer_infill_speed_mm_s * 60.0
            } else {
                slow(settings.infill_speed_mm_s)
            },
            gap: if first {
                first_f
            } else {
                slow(settings.gap_infill_speed_mm_s)
            },
            solid: if first {
                first_f
            } else {
                slow(settings.solid_infill_speed_mm_s)
            },
            vertical_shell: if first {
                first_f
            } else {
                slow(settings.vertical_shell_speed_mm_s())
            },
            support: if first {
                first_f
            } else {
                slow(settings.support_speed_mm_s)
            },
            support_interface: if first {
                first_f
            } else {
                slow(settings.support_interface_speed_mm_s)
            },
            prime_tower: if first {
                first_f
            } else {
                slow(settings.prime_tower_max_speed_mm_s)
            },
            bridge: if first {
                first_f
            } else {
                slow(settings.effective_bridge_speed_mm_s())
            },
            top: if first {
                first_f
            } else {
                slow(settings.top_surface_speed_mm_s)
            },
        }
    }
}
