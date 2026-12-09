//! Bambu Studio-compatible color schemes, continuous colormaps, and legend generation.

use crate::summary::SliceSummary;
use crate::{ExtrusionRole, ToolpathMove};

/// Preview coloring modes matching Bambu Studio's G-code preview dropdown.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ColorScheme {
    /// Distinct per-feature palette (Outer wall, Inner wall, Sparse infill, Support, …).
    #[default]
    LineType,
    /// Continuous speed heatmap (mm/s).
    Speed,
    /// Continuous volumetric flow rate heatmap (mm³/s).
    Flow,
    /// Continuous per-layer duration heatmap (s).
    LayerTime,
    /// Continuous 0–100% part cooling fan heatmap (%).
    FanSpeed,
    /// Per-filament RGB from loaded AMS / filament slot colors.
    Filament,
    /// Per-extruder / H2C Left vs Right nozzle color.
    Tool,
}

impl ColorScheme {
    pub const ALL: &'static [ColorScheme] = &[
        Self::LineType,
        Self::Speed,
        Self::Flow,
        Self::LayerTime,
        Self::FanSpeed,
        Self::Filament,
        Self::Tool,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::LineType => "Line Type",
            Self::Speed => "Speed",
            Self::Flow => "Flow",
            Self::LayerTime => "Layer Time",
            Self::FanSpeed => "Fan Speed",
            Self::Filament => "Filament",
            Self::Tool => "Tool",
        }
    }

    pub fn unit(self) -> &'static str {
        match self {
            Self::LineType | Self::Filament | Self::Tool => "",
            Self::Speed => "mm/s",
            Self::Flow => "mm³/s",
            Self::LayerTime => "s",
            Self::FanSpeed => "%",
        }
    }

    pub fn is_continuous(self) -> bool {
        matches!(
            self,
            Self::Speed | Self::Flow | Self::LayerTime | Self::FanSpeed
        )
    }
}

/// One labeled stop on a continuous color legend bar.
#[derive(Debug, Clone, PartialEq)]
pub struct LegendStop {
    /// Normalized position along the ramp in `[0.0, 1.0]`.
    pub t: f32,
    /// Physical value in the scheme's unit (mm/s, mm³/s, s, or %).
    pub value: f32,
    /// RGB color in `[0.0, 1.0]`.
    pub color: [f32; 3],
    /// Human-readable tick label (e.g. `"120.0 mm/s"`).
    pub label: String,
}

/// One swatch entry in a discrete color legend (`LineType`, `Filament`, `Tool`).
#[derive(Debug, Clone, PartialEq)]
pub struct DiscreteLegendEntry {
    pub label: String,
    pub color: [f32; 3],
    pub role: Option<ExtrusionRole>,
    pub id: Option<u8>,
    pub detail: String,
}

/// Legend description consumed by the Preview overlay UI.
#[derive(Debug, Clone, PartialEq)]
pub enum ColorLegend {
    Continuous {
        scheme: ColorScheme,
        min: f32,
        max: f32,
        unit: &'static str,
        stops: Vec<LegendStop>,
    },
    Discrete {
        scheme: ColorScheme,
        entries: Vec<DiscreteLegendEntry>,
    },
}

impl ColorLegend {
    pub fn scheme(&self) -> ColorScheme {
        match self {
            Self::Continuous { scheme, .. } | Self::Discrete { scheme, .. } => *scheme,
        }
    }
}

/// Default AMS / multi-filament RGB palette when no explicit filament colors are loaded.
pub const DEFAULT_FILAMENT_COLORS: &[[f32; 3]] = &[
    [0.00, 0.68, 0.26], // Slot 1: Bambu Green
    [0.95, 0.45, 0.14], // Slot 2: Vivid Orange
    [0.18, 0.56, 0.96], // Slot 3: Cobalt Blue
    [0.92, 0.88, 0.22], // Slot 4: Sun Yellow
    [0.86, 0.20, 0.26], // Slot 5: Crimson Red
    [0.64, 0.34, 0.88], // Slot 6: Violet
    [0.14, 0.82, 0.84], // Slot 7: Cyan
    [0.92, 0.92, 0.92], // Slot 8: Matte White
];

/// Default extruder / nozzle RGB palette (H2C Left = T0 blue, Right = T1 orange, …).
pub const DEFAULT_TOOL_COLORS: &[[f32; 3]] = &[
    [0.18, 0.62, 0.98], // T0: Left Nozzle (H2C Left)
    [0.98, 0.52, 0.16], // T1: Right Nozzle (H2C Right)
    [0.18, 0.82, 0.42], // T2
    [0.86, 0.28, 0.72], // T3
    [0.96, 0.84, 0.20], // T4
    [0.32, 0.86, 0.86], // T5
    [0.92, 0.28, 0.28], // T6
    [0.68, 0.52, 0.96], // T7
];

/// Continuous blue → cyan → green → yellow → orange → red colormap stops.
const CONTINUOUS_RAMP: &[(f32, [f32; 3])] = &[
    (0.00, [0.07, 0.24, 0.78]), // Deep Blue
    (0.22, [0.04, 0.64, 0.88]), // Cyan
    (0.45, [0.12, 0.82, 0.28]), // Green
    (0.70, [0.98, 0.92, 0.14]), // Yellow
    (0.86, [0.98, 0.52, 0.10]), // Orange
    (1.00, [0.88, 0.14, 0.14]), // Red
];

/// Sample the continuous blue → green → yellow → red colormap at `t` in `[0.0, 1.0]`.
pub fn sample_continuous_colormap(t: f32) -> [f32; 3] {
    if !t.is_finite() {
        return CONTINUOUS_RAMP[0].1;
    }
    let t = t.clamp(0.0, 1.0);
    for pair in CONTINUOUS_RAMP.windows(2) {
        let (t0, c0) = pair[0];
        let (t1, c1) = pair[1];
        if t <= t1 {
            let local = if (t1 - t0).abs() < 1e-6 {
                0.0
            } else {
                (t - t0) / (t1 - t0)
            };
            return [
                c0[0] + (c1[0] - c0[0]) * local,
                c0[1] + (c1[1] - c0[1]) * local,
                c0[2] + (c1[2] - c0[2]) * local,
            ];
        }
    }
    CONTINUOUS_RAMP.last().expect("non-empty ramp").1
}

/// Normalize `value` into `[0.0, 1.0]` over `[min, max]`, returning `0.5` when the range is flat.
pub fn normalize_range(value: f32, min: f32, max: f32) -> f32 {
    if !value.is_finite() || !min.is_finite() || !max.is_finite() {
        return 0.0;
    }
    let span = max - min;
    if span.abs() < 1e-5 {
        0.5
    } else {
        ((value - min) / span).clamp(0.0, 1.0)
    }
}

/// Resolve RGB color for a single filament index using custom colors with palette fallback.
pub fn filament_color_for(filament_id: u8, custom: &[[f32; 3]]) -> [f32; 3] {
    let idx = usize::from(filament_id);
    if let Some(&c) = custom.get(idx) {
        c
    } else {
        DEFAULT_FILAMENT_COLORS[idx % DEFAULT_FILAMENT_COLORS.len()]
    }
}

/// Resolve RGB color for an extruder / nozzle index using custom colors with palette fallback.
pub fn tool_color_for(extruder_id: u8, custom: &[[f32; 3]]) -> [f32; 3] {
    let idx = usize::from(extruder_id);
    if let Some(&c) = custom.get(idx) {
        c
    } else {
        DEFAULT_TOOL_COLORS[idx % DEFAULT_TOOL_COLORS.len()]
    }
}

/// Bambu Studio-matched RGB palette for each `ExtrusionRole`.
pub fn role_line_type_color(role: ExtrusionRole) -> [f32; 3] {
    match role {
        ExtrusionRole::OuterWall => [1.00, 0.49, 0.22],
        ExtrusionRole::InnerWall => [1.00, 0.90, 0.30],
        ExtrusionRole::OverhangWall => [0.12, 0.12, 1.00],
        ExtrusionRole::SparseInfill => [0.69, 0.19, 0.16],
        ExtrusionRole::SolidInfill => [0.59, 0.33, 0.80],
        ExtrusionRole::GapInfill => [1.00, 1.00, 1.00],
        ExtrusionRole::FloatingVerticalShell => [0.90, 0.70, 0.70],
        ExtrusionRole::TopSurface => [0.94, 0.25, 0.25],
        ExtrusionRole::BottomSurface => [0.40, 0.36, 0.78],
        ExtrusionRole::Bridge => [0.30, 0.50, 0.73],
        ExtrusionRole::Ironing => [1.00, 0.55, 0.41],
        ExtrusionRole::Skirt => [0.00, 0.53, 0.43],
        ExtrusionRole::Brim => [0.00, 0.23, 0.43],
        ExtrusionRole::Support => [0.00, 1.00, 0.00],
        ExtrusionRole::SupportInterface => [0.00, 0.50, 0.00],
        ExtrusionRole::SupportIroning => [0.60, 1.00, 0.60],
        ExtrusionRole::PrimeTower => [0.70, 0.89, 0.67],
        ExtrusionRole::Flush => [0.85, 0.65, 0.95],
        ExtrusionRole::Custom => [0.37, 0.82, 0.58],
        ExtrusionRole::Travel => [0.22, 0.28, 0.61],
        ExtrusionRole::Retract => [0.803, 0.135, 0.839],
        ExtrusionRole::Unretract => [0.287, 0.679, 0.810],
        ExtrusionRole::Wipe => [1.00, 1.00, 0.00],
        ExtrusionRole::Seam => [0.90, 0.90, 0.90],
    }
}

/// Evaluate the RGB color of `mv` under `scheme` using ranges from `summary` and palettes.
pub fn evaluate_move_color(
    mv: &ToolpathMove,
    scheme: ColorScheme,
    summary: &SliceSummary,
    filament_colors: &[[f32; 3]],
    tool_colors: &[[f32; 3]],
) -> [f32; 3] {
    // Retract / Unretract / Wipe / Seam markers keep their semantic glyph colors
    // across all schemes, matching Bambu Studio's G-code viewer.
    if mv.role.is_marker() {
        return role_line_type_color(mv.role);
    }
    if mv.role.is_travel() {
        return match scheme {
            ColorScheme::Tool => tool_color_for(mv.extruder_id, tool_colors),
            _ => role_line_type_color(ExtrusionRole::Travel),
        };
    }

    match scheme {
        ColorScheme::LineType => role_line_type_color(mv.role),
        ColorScheme::Speed => {
            let (min, max) = summary.speed_range;
            sample_continuous_colormap(normalize_range(mv.speed_mm_s, min, max))
        }
        ColorScheme::Flow => {
            let (min, max) = summary.flow_range;
            sample_continuous_colormap(normalize_range(mv.effective_volumetric_flow(), min, max))
        }
        ColorScheme::LayerTime => {
            let (min, max) = summary.layer_time_range;
            sample_continuous_colormap(normalize_range(mv.layer_time_s, min, max))
        }
        ColorScheme::FanSpeed => {
            let (min, max) = summary.fan_range;
            sample_continuous_colormap(normalize_range(mv.fan_percent.clamp(0.0, 100.0), min, max))
        }
        ColorScheme::Filament => filament_color_for(mv.filament_id, filament_colors),
        ColorScheme::Tool => tool_color_for(mv.extruder_id, tool_colors),
    }
}

/// Build the `ColorLegend` (stops + min/max ticks or discrete swatches) for `scheme`.
pub fn build_legend(
    scheme: ColorScheme,
    summary: &SliceSummary,
    filament_colors: &[[f32; 3]],
    tool_colors: &[[f32; 3]],
) -> ColorLegend {
    match scheme {
        ColorScheme::Speed => build_continuous_legend(scheme, summary.speed_range, 1),
        ColorScheme::Flow => build_continuous_legend(scheme, summary.flow_range, 2),
        ColorScheme::LayerTime => build_continuous_legend(scheme, summary.layer_time_range, 1),
        ColorScheme::FanSpeed => build_continuous_legend(scheme, summary.fan_range, 0),
        ColorScheme::LineType => {
            let mut entries = Vec::new();
            if summary.feature_breakdown.is_empty() {
                for &role in ExtrusionRole::EXTRUSION_ROLES {
                    entries.push(DiscreteLegendEntry {
                        label: role.label().to_string(),
                        color: role_line_type_color(role),
                        role: Some(role),
                        id: None,
                        detail: String::new(),
                    });
                }
            } else {
                for feat in &summary.feature_breakdown {
                    entries.push(DiscreteLegendEntry {
                        label: feat.role.label().to_string(),
                        color: role_line_type_color(feat.role),
                        role: Some(feat.role),
                        id: None,
                        detail: format!(
                            "{} ({:.1}%)",
                            crate::summary::format_duration_hms(feat.time_s),
                            feat.percent
                        ),
                    });
                }
            }
            ColorLegend::Discrete { scheme, entries }
        }
        ColorScheme::Filament => {
            let mut entries = Vec::new();
            if summary.filament_usage.is_empty() {
                entries.push(DiscreteLegendEntry {
                    label: "Filament 1".to_string(),
                    color: filament_color_for(0, filament_colors),
                    role: None,
                    id: Some(0),
                    detail: String::new(),
                });
            } else {
                for u in &summary.filament_usage {
                    entries.push(DiscreteLegendEntry {
                        label: format!("Filament {}", u.filament_id + 1),
                        color: filament_color_for(u.filament_id, filament_colors),
                        role: None,
                        id: Some(u.filament_id),
                        detail: format!("{:.2} g · {:.1} mm", u.weight_g, u.length_mm),
                    });
                }
            }
            ColorLegend::Discrete { scheme, entries }
        }
        ColorScheme::Tool => {
            let mut entries = Vec::new();
            if summary.nozzle_stats.is_empty() {
                for id in 0..2u8 {
                    entries.push(DiscreteLegendEntry {
                        label: crate::summary::nozzle_label(id),
                        color: tool_color_for(id, tool_colors),
                        role: None,
                        id: Some(id),
                        detail: String::new(),
                    });
                }
            } else {
                for n in &summary.nozzle_stats {
                    entries.push(DiscreteLegendEntry {
                        label: n.label.clone(),
                        color: tool_color_for(n.extruder_id, tool_colors),
                        role: None,
                        id: Some(n.extruder_id),
                        detail: format!(
                            "{} · {:.2} g",
                            crate::summary::format_duration_hms(n.time_s),
                            n.filament_g
                        ),
                    });
                }
            }
            ColorLegend::Discrete { scheme, entries }
        }
    }
}

fn build_continuous_legend(
    scheme: ColorScheme,
    (min, max): (f32, f32),
    decimals: usize,
) -> ColorLegend {
    const STOP_COUNT: usize = 6;
    let unit = scheme.unit();
    let mut stops = Vec::with_capacity(STOP_COUNT);
    for i in 0..STOP_COUNT {
        let t = i as f32 / (STOP_COUNT - 1) as f32;
        let value = min + (max - min) * t;
        let label = if unit.is_empty() {
            format!("{value:.decimals$}")
        } else {
            format!("{value:.decimals$} {unit}")
        };
        stops.push(LegendStop {
            t,
            value,
            color: sample_continuous_colormap(t),
            label,
        });
    }
    ColorLegend::Continuous {
        scheme,
        min,
        max,
        unit,
        stops,
    }
}
