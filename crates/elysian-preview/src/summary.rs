//! Slice summary statistics: feature time breakdown, per-filament usage, waste, and H2C nozzle stats.

use std::collections::BTreeMap;

use crate::color::filament_color_for;
use crate::{ExtrusionRole, ToolpathMove};

pub const DEFAULT_FILAMENT_DIAMETER_MM: f32 = 1.75;
pub const DEFAULT_FILAMENT_DENSITY_G_CM3: f32 = 1.24;
pub const DEFAULT_FILAMENT_COST_PER_KG: f32 = 20.0;

/// Metadata for a loaded filament slot used when computing weight, cost, and colors.
#[derive(Debug, Clone, PartialEq)]
pub struct FilamentMeta {
    pub id: u8,
    pub name: String,
    pub color: [f32; 3],
    pub diameter_mm: f32,
    pub density_g_cm3: f32,
    pub cost_per_kg: f32,
}

impl FilamentMeta {
    pub fn default_for(id: u8, custom_colors: &[[f32; 3]]) -> Self {
        Self {
            id,
            name: format!("Filament {}", id + 1),
            color: filament_color_for(id, custom_colors),
            diameter_mm: DEFAULT_FILAMENT_DIAMETER_MM,
            density_g_cm3: DEFAULT_FILAMENT_DENSITY_G_CM3,
            cost_per_kg: DEFAULT_FILAMENT_COST_PER_KG,
        }
    }
}

/// Time, length, and filament breakdown for one `ExtrusionRole`.
#[derive(Debug, Clone, PartialEq)]
pub struct FeatureStats {
    pub role: ExtrusionRole,
    pub time_s: f64,
    pub percent: f32,
    pub length_mm: f64,
    pub filament_mm: f64,
    pub move_count: usize,
}

/// Per-filament usage and waste breakdown.
#[derive(Debug, Clone, PartialEq)]
pub struct FilamentUsage {
    pub filament_id: u8,
    pub extruder_id: u8,
    pub color: [f32; 3],
    pub length_mm: f64,
    pub volume_cm3: f64,
    pub weight_g: f64,
    pub cost: f64,
    pub flush_volume_mm3: f64,
    pub flush_g: f64,
    pub prime_tower_mm: f64,
    pub prime_tower_g: f64,
}

/// Per-extruder / H2C Left vs Right nozzle breakdown.
#[derive(Debug, Clone, PartialEq)]
pub struct NozzleStats {
    pub extruder_id: u8,
    pub label: String,
    pub time_s: f64,
    pub filament_mm: f64,
    pub filament_g: f64,
    pub move_count: usize,
}

/// Optional authoritative summary overrides from `elysian-gcode`'s `ProcessedToolpath`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ExternalSummaryOverrides {
    pub total_time_s: Option<f64>,
    pub toolchange_count: Option<u32>,
    pub total_flush_volume_mm3: Option<f64>,
    pub total_cost: Option<f64>,
    pub filament_usage: Vec<FilamentUsage>,
    pub nozzle_stats: Vec<NozzleStats>,
    pub feature_times: Vec<(ExtrusionRole, f64, f32)>,
}

/// Aggregated slice statistics & continuous legend ranges displayed in Preview.
#[derive(Debug, Clone, PartialEq)]
pub struct SliceSummary {
    pub total_time_s: f64,
    pub layer_count: usize,
    pub total_moves: usize,
    pub total_filament_mm: f64,
    pub total_filament_cm3: f64,
    pub total_filament_g: f64,
    pub total_cost: f64,
    pub flush_waste_mm3: f64,
    pub flush_waste_g: f64,
    pub prime_tower_waste_mm: f64,
    pub prime_tower_waste_g: f64,
    pub total_waste_g: f64,
    pub toolchange_count: u32,
    pub feature_breakdown: Vec<FeatureStats>,
    pub filament_usage: Vec<FilamentUsage>,
    pub nozzle_stats: Vec<NozzleStats>,
    pub speed_range: (f32, f32),
    pub flow_range: (f32, f32),
    pub layer_time_range: (f32, f32),
    pub fan_range: (f32, f32),
}

impl Default for SliceSummary {
    fn default() -> Self {
        Self {
            total_time_s: 0.0,
            layer_count: 0,
            total_moves: 0,
            total_filament_mm: 0.0,
            total_filament_cm3: 0.0,
            total_filament_g: 0.0,
            total_cost: 0.0,
            flush_waste_mm3: 0.0,
            flush_waste_g: 0.0,
            prime_tower_waste_mm: 0.0,
            prime_tower_waste_g: 0.0,
            total_waste_g: 0.0,
            toolchange_count: 0,
            feature_breakdown: Vec::new(),
            filament_usage: Vec::new(),
            nozzle_stats: Vec::new(),
            speed_range: (0.0, 100.0),
            flow_range: (0.0, 20.0),
            layer_time_range: (0.0, 60.0),
            fan_range: (0.0, 100.0),
        }
    }
}

/// Human-readable nozzle label (H2C Dual-Nozzle convention: T0 = Left, T1 = Right).
pub fn nozzle_label(extruder_id: u8) -> String {
    match extruder_id {
        0 => "Left Nozzle (T0)".to_string(),
        1 => "Right Nozzle (T1)".to_string(),
        n => format!("Extruder (T{n})"),
    }
}

/// Format a duration in seconds as `Xd Xh Xm Xs` / `Xh Xm Xs` / `Xm Xs` / `Xs`.
pub fn format_duration_hms(mut seconds: f64) -> String {
    if !seconds.is_finite() || seconds < 0.0 {
        seconds = 0.0;
    }
    let total = seconds.round() as u64;
    let days = total / 86_400;
    let hours = (total % 86_400) / 3_600;
    let minutes = (total % 3_600) / 60;
    let secs = total % 60;
    if days > 0 {
        format!("{days}d {hours}h {minutes}m {secs}s")
    } else if hours > 0 {
        format!("{hours}h {minutes}m {secs}s")
    } else if minutes > 0 {
        format!("{minutes}m {secs}s")
    } else {
        format!("{secs}s")
    }
}

fn filament_area_mm2(diameter_mm: f32) -> f64 {
    let r = f64::from(diameter_mm.max(0.1)) * 0.5;
    std::f64::consts::PI * r * r
}

fn find_meta(filament_id: u8, metas: &[FilamentMeta], custom_colors: &[[f32; 3]]) -> FilamentMeta {
    metas
        .iter()
        .find(|m| m.id == filament_id)
        .cloned()
        .unwrap_or_else(|| FilamentMeta::default_for(filament_id, custom_colors))
}

/// Compute `SliceSummary` from `moves`, layer count, optional per-filament metadata, and optional overrides.
pub fn compute_summary(
    moves: &[ToolpathMove],
    layer_count: usize,
    filaments: &[FilamentMeta],
    custom_colors: &[[f32; 3]],
    overrides: Option<&ExternalSummaryOverrides>,
) -> SliceSummary {
    if moves.is_empty() && overrides.is_none() {
        return SliceSummary {
            layer_count,
            ..SliceSummary::default()
        };
    }

    let mut feature_map: BTreeMap<ExtrusionRole, (f64, f64, f64, usize)> = BTreeMap::new();
    // filament_id -> (extruder_id, length_mm, prime_tower_mm, flush_mm)
    let mut filament_map: BTreeMap<u8, (u8, f64, f64, f64)> = BTreeMap::new();
    // extruder_id -> (time_s, filament_mm, filament_g, move_count)
    let mut nozzle_map: BTreeMap<u8, (f64, f64, f64, usize)> = BTreeMap::new();
    let mut layer_times: BTreeMap<u32, f32> = BTreeMap::new();
    let mut derived_layer_times: BTreeMap<u32, f64> = BTreeMap::new();

    let mut total_time_s = 0.0_f64;
    let mut speed_min = f32::INFINITY;
    let mut speed_max = f32::NEG_INFINITY;
    let mut flow_min = f32::INFINITY;
    let mut flow_max = f32::NEG_INFINITY;

    let mut last_active_tool: Option<(u8, u8)> = None;
    let mut toolchange_count = 0u32;

    for mv in moves {
        let len = f64::from(mv.length_mm());
        let dt = f64::from(mv.effective_duration_s());
        let meta = find_meta(mv.filament_id, filaments, custom_colors);
        let e_mm = if mv.role.is_extrusion() {
            f64::from(mv.effective_filament_mm(meta.diameter_mm))
        } else {
            0.0
        };
        let area = filament_area_mm2(meta.diameter_mm);
        let e_cm3 = (e_mm * area) / 1000.0;
        let e_g = e_cm3 * f64::from(meta.density_g_cm3);

        total_time_s += dt;

        let feat = feature_map.entry(mv.role).or_insert((0.0, 0.0, 0.0, 0));
        feat.0 += dt;
        feat.1 += len;
        feat.2 += e_mm;
        feat.3 += 1;

        *derived_layer_times.entry(mv.layer_index).or_insert(0.0) += dt;
        if mv.layer_time_s > 0.0 && mv.layer_time_s.is_finite() {
            layer_times
                .entry(mv.layer_index)
                .and_modify(|cur| *cur = cur.max(mv.layer_time_s))
                .or_insert(mv.layer_time_s);
        }

        if mv.role.is_extrusion() {
            if mv.speed_mm_s.is_finite() && mv.speed_mm_s > 0.0 {
                speed_min = speed_min.min(mv.speed_mm_s);
                speed_max = speed_max.max(mv.speed_mm_s);
            }
            let flow = mv.effective_volumetric_flow();
            if flow.is_finite() && flow > 0.0 {
                flow_min = flow_min.min(flow);
                flow_max = flow_max.max(flow);
            }

            let cur_tool = (mv.extruder_id, mv.filament_id);
            if let Some(prev) = last_active_tool {
                if prev != cur_tool {
                    toolchange_count += 1;
                }
            }
            last_active_tool = Some(cur_tool);

            let fil = filament_map
                .entry(mv.filament_id)
                .or_insert((mv.extruder_id, 0.0, 0.0, 0.0));
            fil.0 = mv.extruder_id;
            fil.1 += e_mm;
            if mv.role == ExtrusionRole::PrimeTower {
                fil.2 += e_mm;
            } else if mv.role == ExtrusionRole::Flush {
                fil.3 += e_mm;
            }
        }

        let noz = nozzle_map
            .entry(mv.extruder_id)
            .or_insert((0.0, 0.0, 0.0, 0));
        noz.0 += dt;
        noz.1 += e_mm;
        noz.2 += e_g;
        noz.3 += 1;
    }

    let mut lt_min = f32::INFINITY;
    let mut lt_max = f32::NEG_INFINITY;
    if !layer_times.is_empty() {
        for &t in layer_times.values() {
            lt_min = lt_min.min(t);
            lt_max = lt_max.max(t);
        }
    } else {
        for &t in derived_layer_times.values() {
            let t = t as f32;
            if t.is_finite() && t > 0.0 {
                lt_min = lt_min.min(t);
                lt_max = lt_max.max(t);
            }
        }
    }

    let speed_range = if speed_min.is_finite() && speed_max.is_finite() {
        (speed_min, speed_max)
    } else {
        (0.0, 100.0)
    };
    let flow_range = if flow_min.is_finite() && flow_max.is_finite() {
        (flow_min, flow_max)
    } else {
        (0.0, 20.0)
    };
    let layer_time_range = if lt_min.is_finite() && lt_max.is_finite() {
        (lt_min, lt_max)
    } else {
        (0.0, 60.0)
    };

    if let Some(ov) = overrides {
        if let Some(t) = ov.total_time_s {
            if t.is_finite() && t > 0.0 {
                total_time_s = t;
            }
        }
        if let Some(tc) = ov.toolchange_count {
            toolchange_count = tc;
        }
    }

    let mut feature_breakdown: Vec<FeatureStats> =
        if let Some(ov) = overrides.filter(|o| !o.feature_times.is_empty()) {
            ov.feature_times
                .iter()
                .map(|&(role, time_s, fraction)| {
                    let (_, length_mm, filament_mm, move_count) = feature_map
                        .get(&role)
                        .copied()
                        .unwrap_or((0.0, 0.0, 0.0, 0));
                    FeatureStats {
                        role,
                        time_s,
                        percent: fraction * 100.0,
                        length_mm,
                        filament_mm,
                        move_count,
                    }
                })
                .collect()
        } else {
            feature_map
                .into_iter()
                .map(|(role, (time_s, length_mm, filament_mm, move_count))| {
                    let percent = if total_time_s > 0.0 {
                        (time_s / total_time_s * 100.0) as f32
                    } else {
                        0.0
                    };
                    FeatureStats {
                        role,
                        time_s,
                        percent,
                        length_mm,
                        filament_mm,
                        move_count,
                    }
                })
                .collect()
        };
    feature_breakdown.sort_by(|a, b| b.time_s.total_cmp(&a.time_s));

    let filament_usage: Vec<FilamentUsage> =
        if let Some(ov) = overrides.filter(|o| !o.filament_usage.is_empty()) {
            ov.filament_usage
                .iter()
                .map(|u| {
                    let mut entry = u.clone();
                    entry.color = find_meta(u.filament_id, filaments, custom_colors).color;
                    entry
                })
                .collect()
        } else {
            filament_map
                .into_iter()
                .map(
                    |(filament_id, (extruder_id, length_mm, prime_tower_mm, flush_mm))| {
                        let meta = find_meta(filament_id, filaments, custom_colors);
                        let area = filament_area_mm2(meta.diameter_mm);
                        let volume_cm3 = (length_mm * area) / 1000.0;
                        let weight_g = volume_cm3 * f64::from(meta.density_g_cm3);
                        let cost = (weight_g / 1000.0) * f64::from(meta.cost_per_kg);
                        let flush_volume_mm3 = flush_mm * area;
                        let flush_g = (flush_volume_mm3 / 1000.0) * f64::from(meta.density_g_cm3);
                        let prime_tower_g =
                            ((prime_tower_mm * area) / 1000.0) * f64::from(meta.density_g_cm3);
                        FilamentUsage {
                            filament_id,
                            extruder_id,
                            color: meta.color,
                            length_mm,
                            volume_cm3,
                            weight_g,
                            cost,
                            flush_volume_mm3,
                            flush_g,
                            prime_tower_mm,
                            prime_tower_g,
                        }
                    },
                )
                .collect()
        };

    let nozzle_stats: Vec<NozzleStats> =
        if let Some(ov) = overrides.filter(|o| !o.nozzle_stats.is_empty()) {
            ov.nozzle_stats.clone()
        } else {
            nozzle_map
                .into_iter()
                .map(
                    |(extruder_id, (time_s, filament_mm, filament_g, move_count))| NozzleStats {
                        extruder_id,
                        label: nozzle_label(extruder_id),
                        time_s,
                        filament_mm,
                        filament_g,
                        move_count,
                    },
                )
                .collect()
        };

    let total_filament_mm: f64 = filament_usage.iter().map(|u| u.length_mm).sum();
    let total_filament_cm3: f64 = filament_usage.iter().map(|u| u.volume_cm3).sum();
    let total_filament_g: f64 = filament_usage.iter().map(|u| u.weight_g).sum();
    let mut total_cost: f64 = filament_usage.iter().map(|u| u.cost).sum();
    let mut flush_waste_mm3: f64 = filament_usage.iter().map(|u| u.flush_volume_mm3).sum();
    let mut flush_waste_g: f64 = filament_usage.iter().map(|u| u.flush_g).sum();
    let prime_tower_waste_mm: f64 = filament_usage.iter().map(|u| u.prime_tower_mm).sum();
    let prime_tower_waste_g: f64 = filament_usage.iter().map(|u| u.prime_tower_g).sum();

    if let Some(ov) = overrides {
        if let Some(c) = ov.total_cost {
            if c.is_finite() && c >= 0.0 {
                total_cost = c;
            }
        }
        if let Some(fv) = ov.total_flush_volume_mm3 {
            if fv.is_finite() && fv > flush_waste_mm3 {
                flush_waste_mm3 = fv;
                flush_waste_g = (fv / 1000.0) * f64::from(DEFAULT_FILAMENT_DENSITY_G_CM3);
            }
        }
    }
    let total_waste_g = flush_waste_g + prime_tower_waste_g;

    SliceSummary {
        total_time_s,
        layer_count,
        total_moves: moves.len(),
        total_filament_mm,
        total_filament_cm3,
        total_filament_g,
        total_cost,
        flush_waste_mm3,
        flush_waste_g,
        prime_tower_waste_mm,
        prime_tower_waste_g,
        total_waste_g,
        toolchange_count,
        feature_breakdown,
        filament_usage,
        nozzle_stats,
        speed_range,
        flow_range,
        layer_time_range,
        fan_range: (0.0, 100.0),
    }
}
