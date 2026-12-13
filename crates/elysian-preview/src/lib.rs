#![forbid(unsafe_code)]

pub mod color;
pub mod summary;

use std::ops::Range;

use elysian_geom::unscale;
use elysian_slicer::SliceResult;
use glam::Vec3;

pub use color::{
    build_legend, evaluate_move_color, filament_color_for, normalize_range, role_line_type_color,
    sample_continuous_colormap, tool_color_for, ColorLegend, ColorScheme, DiscreteLegendEntry,
    LegendStop, DEFAULT_FILAMENT_COLORS, DEFAULT_TOOL_COLORS,
};
pub use summary::{
    compute_summary, format_duration_hms, nozzle_label, ExternalSummaryOverrides, FeatureStats,
    FilamentMeta, FilamentUsage, NozzleStats, SliceSummary, DEFAULT_FILAMENT_COST_PER_KG,
    DEFAULT_FILAMENT_DENSITY_G_CM3, DEFAULT_FILAMENT_DIAMETER_MM,
};

/// Feature / motion classification for each toolpath move.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[repr(u8)]
pub enum ExtrusionRole {
    OuterWall = 0,
    InnerWall = 1,
    OverhangWall = 2,
    SparseInfill = 3,
    SolidInfill = 4,
    GapInfill = 5,
    FloatingVerticalShell = 6,
    TopSurface = 7,
    BottomSurface = 8,
    Bridge = 9,
    Ironing = 10,
    Skirt = 11,
    Brim = 12,
    Support = 13,
    SupportInterface = 14,
    SupportIroning = 15,
    PrimeTower = 16,
    Flush = 17,
    Custom = 18,
    Travel = 19,
    Retract = 20,
    Unretract = 21,
    Wipe = 22,
    Seam = 23,
}

impl ExtrusionRole {
    /// Backward-compatible alias for `SparseInfill`.
    #[allow(non_upper_case_globals)]
    pub const Infill: Self = Self::SparseInfill;

    pub const ALL: &'static [Self] = &[
        Self::OuterWall,
        Self::InnerWall,
        Self::OverhangWall,
        Self::SparseInfill,
        Self::SolidInfill,
        Self::GapInfill,
        Self::FloatingVerticalShell,
        Self::TopSurface,
        Self::BottomSurface,
        Self::Bridge,
        Self::Ironing,
        Self::Skirt,
        Self::Brim,
        Self::Support,
        Self::SupportInterface,
        Self::SupportIroning,
        Self::PrimeTower,
        Self::Flush,
        Self::Custom,
        Self::Travel,
        Self::Retract,
        Self::Unretract,
        Self::Wipe,
        Self::Seam,
    ];

    /// All roles that deposit extruded plastic (excludes travel & marker glyphs).
    pub const EXTRUSION_ROLES: &'static [Self] = &[
        Self::OuterWall,
        Self::InnerWall,
        Self::OverhangWall,
        Self::SparseInfill,
        Self::SolidInfill,
        Self::GapInfill,
        Self::FloatingVerticalShell,
        Self::TopSurface,
        Self::BottomSurface,
        Self::Bridge,
        Self::Ironing,
        Self::Skirt,
        Self::Brim,
        Self::Support,
        Self::SupportInterface,
        Self::SupportIroning,
        Self::PrimeTower,
        Self::Flush,
        Self::Custom,
    ];

    #[inline]
    pub const fn bit(self) -> u32 {
        1u32 << (self as u8)
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::OuterWall => "Outer wall",
            Self::InnerWall => "Inner wall",
            Self::OverhangWall => "Overhang wall",
            Self::SparseInfill => "Sparse infill",
            Self::SolidInfill => "Solid infill",
            Self::GapInfill => "Gap infill",
            Self::FloatingVerticalShell => "Floating shell",
            Self::TopSurface => "Top surface",
            Self::BottomSurface => "Bottom surface",
            Self::Bridge => "Bridge",
            Self::Ironing => "Ironing",
            Self::Skirt => "Skirt",
            Self::Brim => "Brim",
            Self::Support => "Support",
            Self::SupportInterface => "Support interface",
            Self::SupportIroning => "Support ironing",
            Self::PrimeTower => "Prime tower",
            Self::Flush => "Flush",
            Self::Custom => "Custom",
            Self::Travel => "Travel",
            Self::Retract => "Retract",
            Self::Unretract => "Unretract",
            Self::Wipe => "Wipe",
            Self::Seam => "Seam",
        }
    }

    /// Parse Bambu Studio `; FEATURE: ...` or enum name into an `ExtrusionRole`.
    pub fn from_feature_name(name: &str) -> Self {
        let lower = name.trim().to_ascii_lowercase();
        match lower.as_str() {
            "outer wall" | "external perimeter" | "outerwall" => Self::OuterWall,
            "inner wall" | "perimeter" | "innerwall" => Self::InnerWall,
            "overhang wall" | "overhang perimeter" | "overhangwall" => Self::OverhangWall,
            "sparse infill" | "internal infill" | "infill" | "sparseinfill" => Self::SparseInfill,
            "internal solid infill" | "solid infill" | "solidinfill" => Self::SolidInfill,
            "gap infill" | "gap fill" | "gapinfill" => Self::GapInfill,
            "floating vertical shell" | "floating shell" | "floatingverticalshell" => {
                Self::FloatingVerticalShell
            }
            "top surface" | "top solid infill" | "top" | "topsurface" => Self::TopSurface,
            "bottom surface" | "bottom" | "bottomsurface" => Self::BottomSurface,
            "bridge" | "bridge infill" => Self::Bridge,
            "ironing" => Self::Ironing,
            "skirt" => Self::Skirt,
            "brim" => Self::Brim,
            "support" | "support material" => Self::Support,
            "support interface" | "support material interface" | "supportinterface" => {
                Self::SupportInterface
            }
            "support ironing" | "supportironing" => Self::SupportIroning,
            "prime tower" | "wipe tower" | "primetower" => Self::PrimeTower,
            "flush" => Self::Flush,
            "travel" => Self::Travel,
            "retract" | "retraction" => Self::Retract,
            "unretract" | "unretraction" | "deretract" => Self::Unretract,
            "wipe" => Self::Wipe,
            "seam" => Self::Seam,
            _ => Self::Custom,
        }
    }

    /// True if this move deposits extruded filament as a 3D volumetric bead.
    #[inline]
    pub const fn is_extrusion(self) -> bool {
        !matches!(
            self,
            Self::Travel | Self::Retract | Self::Unretract | Self::Wipe | Self::Seam
        )
    }

    #[inline]
    pub const fn is_travel(self) -> bool {
        matches!(self, Self::Travel)
    }

    #[inline]
    pub const fn is_marker(self) -> bool {
        matches!(
            self,
            Self::Retract | Self::Unretract | Self::Wipe | Self::Seam
        )
    }

    #[inline]
    pub const fn is_waste(self) -> bool {
        matches!(self, Self::PrimeTower | Self::Flush)
    }

    #[inline]
    pub fn line_type_color(self) -> [f32; 3] {
        role_line_type_color(self)
    }
}

/// Rich per-move record produced from G-code processing or slice geometry.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ToolpathMove {
    pub start: Vec3,
    pub end: Vec3,
    pub role: ExtrusionRole,
    pub speed_mm_s: f32,
    pub volumetric_flow_mm3_s: f32,
    pub layer_index: u32,
    pub layer_z: f32,
    pub layer_time_s: f32,
    pub fan_percent: f32,
    pub extruder_id: u8,
    pub filament_id: u8,
    pub line_width_mm: f32,
    pub layer_height_mm: f32,
    /// Extruded filament delta (mm). When `<= 0.0` on an extrusion move, derived from
    /// segment length and bead cross-section.
    pub e_delta_mm: f32,
    /// Move duration (s). When `<= 0.0`, derived from `length / speed`.
    pub time_s: f32,
}

impl ToolpathMove {
    /// Construct from raw array coordinates & `u8` fan percent (matches `elysian-gcode::ProcessedMove` 1:1).
    #[allow(clippy::too_many_arguments)]
    pub fn from_processed(
        from: [f32; 3],
        to: [f32; 3],
        role: ExtrusionRole,
        speed_mm_s: f32,
        volumetric_flow_mm3_s: f32,
        layer_index: u32,
        layer_z: f32,
        layer_time_s: f32,
        fan_percent: u8,
        extruder_id: u8,
        filament_id: u8,
        line_width_mm: f32,
        layer_height_mm: f32,
        e_delta_mm: f32,
        time_s: f32,
    ) -> Self {
        Self {
            start: Vec3::from(from),
            end: Vec3::from(to),
            role,
            speed_mm_s,
            volumetric_flow_mm3_s,
            layer_index,
            layer_z,
            layer_time_s,
            fan_percent: f32::from(fan_percent.min(100)),
            extruder_id,
            filament_id,
            line_width_mm,
            layer_height_mm,
            e_delta_mm,
            time_s,
        }
    }

    #[inline]
    pub fn length_mm(&self) -> f32 {
        self.start.distance(self.end)
    }

    /// Effective move duration in seconds.
    #[inline]
    pub fn effective_duration_s(&self) -> f32 {
        if self.time_s.is_finite() && self.time_s > 0.0 {
            return self.time_s;
        }
        let len = self.length_mm();
        if len <= 1e-6 || !self.speed_mm_s.is_finite() || self.speed_mm_s <= 1e-4 {
            0.0
        } else {
            len / self.speed_mm_s
        }
    }

    /// Stadium cross-section area (mm²) matching Slic3r's capsule extrusion model.
    #[inline]
    pub fn cross_section_mm2(&self) -> f32 {
        let w = self.line_width_mm.max(0.05);
        let h = self.layer_height_mm.max(0.02);
        let flat = (w - h).max(0.0);
        flat * h + std::f32::consts::FRAC_PI_4 * h * h
    }

    /// Effective volumetric flow rate (mm³/s).
    #[inline]
    pub fn effective_volumetric_flow(&self) -> f32 {
        if self.volumetric_flow_mm3_s.is_finite() && self.volumetric_flow_mm3_s > 0.0 {
            return self.volumetric_flow_mm3_s;
        }
        if !self.role.is_extrusion() {
            return 0.0;
        }
        self.cross_section_mm2() * self.speed_mm_s.max(0.0)
    }

    /// Effective extruded filament length (mm) for a given filament diameter.
    #[inline]
    pub fn effective_filament_mm(&self, filament_diameter_mm: f32) -> f32 {
        if !self.role.is_extrusion() {
            return 0.0;
        }
        if self.e_delta_mm.is_finite() && self.e_delta_mm > 0.0 {
            return self.e_delta_mm;
        }
        let r = (filament_diameter_mm.max(0.1)) * 0.5;
        let fil_area = std::f32::consts::PI * r * r;
        let vol_mm3 = self.cross_section_mm2() * self.length_mm();
        vol_mm3 / fil_area
    }
}

/// Structured input mirroring `elysian-gcode::ProcessedToolpath` so callers can pass
/// processed G-code moves + authoritative statistics in one call without a crate cycle.
#[derive(Debug, Clone, Default)]
pub struct ProcessedToolpathInput {
    pub moves: Vec<ToolpathMove>,
    pub layer_zs: Vec<f32>,
    pub layer_times_s: Vec<f32>,
    pub layer_move_ends: Vec<usize>,
    pub filaments: Vec<FilamentMeta>,
    pub overrides: Option<ExternalSummaryOverrides>,
}

/// Visibility filter controlling individual feature types, travels, and markers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PreviewVisibility {
    mask: u32,
}

impl Default for PreviewVisibility {
    fn default() -> Self {
        let mut mask = 0u32;
        for &role in ExtrusionRole::EXTRUSION_ROLES {
            mask |= role.bit();
        }
        // Bambu Studio default: show all extrusions + seam markers; hide travels/retractions/wipes until toggled.
        mask |= ExtrusionRole::Seam.bit();
        Self { mask }
    }
}

impl PreviewVisibility {
    /// All extrusions, travels, and markers visible.
    pub fn all() -> Self {
        let mut mask = 0u32;
        for &role in ExtrusionRole::ALL {
            mask |= role.bit();
        }
        Self { mask }
    }

    /// Nothing visible.
    pub fn none() -> Self {
        Self { mask: 0 }
    }

    /// Raw bitmask representation (stable across frames for GPU cache keys).
    #[inline]
    pub const fn bits(self) -> u32 {
        self.mask
    }

    #[inline]
    pub const fn is_visible(self, role: ExtrusionRole) -> bool {
        (self.mask & role.bit()) != 0
    }

    #[inline]
    pub fn set_visible(&mut self, role: ExtrusionRole, visible: bool) {
        if visible {
            self.mask |= role.bit();
        } else {
            self.mask &= !role.bit();
        }
    }

    #[inline]
    pub fn toggle(&mut self, role: ExtrusionRole) {
        self.mask ^= role.bit();
    }

    #[inline]
    pub const fn show_travel(self) -> bool {
        self.is_visible(ExtrusionRole::Travel)
    }

    #[inline]
    pub fn set_show_travel(&mut self, show: bool) {
        self.set_visible(ExtrusionRole::Travel, show);
    }

    #[inline]
    pub const fn show_retractions(self) -> bool {
        self.is_visible(ExtrusionRole::Retract)
    }

    #[inline]
    pub fn set_show_retractions(&mut self, show: bool) {
        self.set_visible(ExtrusionRole::Retract, show);
    }

    #[inline]
    pub const fn show_unretractions(self) -> bool {
        self.is_visible(ExtrusionRole::Unretract)
    }

    #[inline]
    pub fn set_show_unretractions(&mut self, show: bool) {
        self.set_visible(ExtrusionRole::Unretract, show);
    }

    #[inline]
    pub const fn show_wipes(self) -> bool {
        self.is_visible(ExtrusionRole::Wipe)
    }

    #[inline]
    pub fn set_show_wipes(&mut self, show: bool) {
        self.set_visible(ExtrusionRole::Wipe, show);
    }

    #[inline]
    pub const fn show_seams(self) -> bool {
        self.is_visible(ExtrusionRole::Seam)
    }

    #[inline]
    pub fn set_show_seams(&mut self, show: bool) {
        self.set_visible(ExtrusionRole::Seam, show);
    }

    /// Apply legacy `hide_infill` / `hide_support` flags without clobbering
    /// sibling roles (`SolidInfill`, `GapInfill`, `SupportInterface`, `SupportIroning`).
    pub fn with_legacy_flags(mut self, hide_infill: bool, hide_support: bool) -> Self {
        if hide_infill {
            self.set_visible(ExtrusionRole::SparseInfill, false);
        }
        if hide_support {
            self.set_visible(ExtrusionRole::Support, false);
        }
        self
    }
}

/// Active layer range (`[min_layer..=max_layer]`) and optional single-layer move cutoff.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SliceRange {
    pub min_layer: usize,
    pub max_layer: usize,
    /// Optional number of moves visible inside `max_layer` (counting from the first move of `max_layer`).
    /// `None` shows all moves in `max_layer`.
    pub max_move_in_layer: Option<usize>,
}

impl SliceRange {
    pub fn full(layer_count: usize) -> Self {
        Self {
            min_layer: 0,
            max_layer: layer_count.saturating_sub(1),
            max_move_in_layer: None,
        }
    }

    pub fn single_layer(layer: usize, max_move_in_layer: Option<usize>) -> Self {
        Self {
            min_layer: layer,
            max_layer: layer,
            max_move_in_layer,
        }
    }
}

/// Legacy flat vertex representation kept for backward compatibility with existing callers.
#[derive(Debug, Clone)]
pub struct ToolpathVertex {
    pub position: Vec3,
    pub role: ExtrusionRole,
}

/// GPU-agnostic toolpath buffer holding both rich per-move records and legacy flat vertices.
#[derive(Debug, Clone, Default)]
pub struct ToolpathBuffer {
    /// Legacy line-list endpoint pairs (2 vertices per move).
    pub vertices: Vec<ToolpathVertex>,
    /// Z height (mm) of each layer.
    pub layer_zs: Vec<f32>,
    /// Cumulative `vertices` end index per layer.
    pub layer_vertex_ends: Vec<usize>,
    /// Rich per-move toolpath data ordered by `(layer_index, move_order)`.
    pub moves: Vec<ToolpathMove>,
    /// Cumulative `moves` end index per layer.
    pub layer_move_ends: Vec<usize>,
    /// Aggregated print statistics & continuous colormap ranges.
    pub summary: SliceSummary,
    /// Loaded filament slot RGB colors (indexed by `filament_id`).
    pub filament_colors: Vec<[f32; 3]>,
    /// Extruder / nozzle RGB colors (indexed by `extruder_id`).
    pub tool_colors: Vec<[f32; 3]>,
}

impl ToolpathBuffer {
    /// Build a `ToolpathBuffer` from `elysian-slicer`'s geometric `SliceResult`.
    /// Populates both rich `moves` (with sensible defaults for width/height/speed) and
    /// backward-compatible `vertices`.
    pub fn from_slice(sliced: &SliceResult) -> Self {
        let mut moves = Vec::new();
        let mut layer_zs = Vec::with_capacity(sliced.layers.len());
        let mut layer_move_ends = Vec::with_capacity(sliced.layers.len());

        for (layer_idx, layer) in sliced.layers.iter().enumerate() {
            let z = layer.print_z_mm as f32;
            let h = (layer.height_mm as f32).max(0.05);
            layer_zs.push(z);
            let idx = layer_idx as u32;

            emit_slice_paths(
                &mut moves,
                &layer.skirt,
                idx,
                z,
                h,
                ExtrusionRole::Skirt,
                true,
            );
            emit_slice_paths(
                &mut moves,
                &layer.brim,
                idx,
                z,
                h,
                ExtrusionRole::Brim,
                true,
            );
            emit_slice_paths(
                &mut moves,
                &layer.prime_tower,
                idx,
                z,
                h,
                ExtrusionRole::PrimeTower,
                true,
            );
            emit_slice_paths(
                &mut moves,
                &layer.support,
                idx,
                z,
                h,
                ExtrusionRole::Support,
                false,
            );
            emit_slice_paths(
                &mut moves,
                &layer.support_interface,
                idx,
                z,
                h,
                ExtrusionRole::SupportInterface,
                false,
            );
            emit_slice_paths(
                &mut moves,
                &layer.outer_walls,
                idx,
                z,
                h,
                ExtrusionRole::OuterWall,
                true,
            );
            emit_slice_paths(
                &mut moves,
                &layer.inner_walls,
                idx,
                z,
                h,
                ExtrusionRole::InnerWall,
                true,
            );
            emit_slice_paths(
                &mut moves,
                &layer.gap_infill,
                idx,
                z,
                h,
                ExtrusionRole::GapInfill,
                false,
            );
            emit_slice_paths(
                &mut moves,
                &layer.infill,
                idx,
                z,
                h,
                ExtrusionRole::SparseInfill,
                false,
            );
            emit_slice_paths(
                &mut moves,
                &layer.combined_infill,
                idx,
                z,
                if layer.combined_infill_height_mm > 0.0 {
                    layer.combined_infill_height_mm as f32
                } else {
                    h
                },
                ExtrusionRole::SparseInfill,
                false,
            );
            emit_slice_paths(
                &mut moves,
                &layer.solid_infill,
                idx,
                z,
                h,
                ExtrusionRole::SolidInfill,
                false,
            );
            emit_slice_paths(
                &mut moves,
                &layer.floating_vertical_shell,
                idx,
                z,
                h,
                ExtrusionRole::FloatingVerticalShell,
                false,
            );
            emit_slice_paths(
                &mut moves,
                &layer.bridge,
                idx,
                z,
                h,
                ExtrusionRole::Bridge,
                false,
            );
            emit_slice_paths(
                &mut moves,
                &layer.bottom_surface,
                idx,
                z,
                h,
                ExtrusionRole::BottomSurface,
                false,
            );
            emit_slice_paths(
                &mut moves,
                &layer.top_surface,
                idx,
                z,
                h,
                ExtrusionRole::TopSurface,
                false,
            );
            emit_slice_paths(
                &mut moves,
                &layer.ironing,
                idx,
                z,
                h,
                ExtrusionRole::Ironing,
                layer.ironing.iter().any(|p| p.len() > 2),
            );
            emit_slice_paths(
                &mut moves,
                &layer.support_ironing,
                idx,
                z,
                h,
                ExtrusionRole::SupportIroning,
                false,
            );

            // Backfill per-layer estimated time onto each move in this layer.
            let start_m = layer_move_ends.last().copied().unwrap_or(0);
            let layer_time: f32 = moves[start_m..]
                .iter()
                .map(ToolpathMove::effective_duration_s)
                .sum();
            for mv in &mut moves[start_m..] {
                mv.layer_time_s = layer_time;
            }
            layer_move_ends.push(moves.len());
        }

        Self::finalize(moves, layer_zs, layer_move_ends, &[], None)
    }

    /// Build a `ToolpathBuffer` directly from structured per-move records.
    pub fn from_moves(moves: Vec<ToolpathMove>) -> Self {
        Self::from_moves_with_filaments(moves, &[])
    }

    /// Build a `ToolpathBuffer` from structured moves and loaded filament metadata (colors/density/cost).
    pub fn from_moves_with_filaments(
        mut moves: Vec<ToolpathMove>,
        filaments: &[FilamentMeta],
    ) -> Self {
        if moves.is_empty() {
            let filament_colors = extract_filament_colors(filaments);
            return Self {
                filament_colors,
                ..Self::default()
            };
        }

        // Ensure layer ordering is monotonic for O(1) layer-range slicing.
        let sorted = moves
            .windows(2)
            .all(|w| w[0].layer_index <= w[1].layer_index);
        if !sorted {
            moves.sort_by_key(|m| m.layer_index);
        }

        let max_layer = moves
            .iter()
            .map(|m| m.layer_index as usize)
            .max()
            .unwrap_or(0);
        let layer_count = max_layer + 1;
        let mut layer_zs = vec![0.0f32; layer_count];
        let mut layer_seen = vec![false; layer_count];
        let mut layer_move_ends = vec![0usize; layer_count];

        for (i, mv) in moves.iter().enumerate() {
            let l = mv.layer_index as usize;
            if !layer_seen[l] || mv.layer_z > layer_zs[l] {
                layer_zs[l] = mv.layer_z;
                layer_seen[l] = true;
            }
            layer_move_ends[l] = i + 1;
        }
        // Fill empty layer slots with previous cumulative end and previous Z.
        let mut running_end = 0usize;
        let mut running_z = 0.0f32;
        for l in 0..layer_count {
            if layer_move_ends[l] < running_end {
                layer_move_ends[l] = running_end;
            } else {
                running_end = layer_move_ends[l];
            }
            if !layer_seen[l] {
                layer_zs[l] = running_z;
            } else {
                running_z = layer_zs[l];
            }
        }

        // Populate `layer_time_s` if moves didn't carry it yet.
        let mut prev_end = 0usize;
        for &end in &layer_move_ends {
            let slice = &mut moves[prev_end..end];
            if slice.iter().all(|m| m.layer_time_s <= 0.0) {
                let lt: f32 = slice.iter().map(ToolpathMove::effective_duration_s).sum();
                for mv in slice {
                    mv.layer_time_s = lt;
                }
            }
            prev_end = end;
        }

        Self::finalize(moves, layer_zs, layer_move_ends, filaments, None)
    }

    /// Build a `ToolpathBuffer` from `ProcessedToolpathInput` (1:1 mapping from `elysian-gcode::ProcessedToolpath`).
    pub fn from_processed_toolpath(input: ProcessedToolpathInput) -> Self {
        let ProcessedToolpathInput {
            mut moves,
            layer_zs,
            layer_times_s,
            layer_move_ends,
            filaments,
            overrides,
        } = input;

        if moves.is_empty() && overrides.is_none() {
            return Self {
                filament_colors: extract_filament_colors(&filaments),
                ..Self::default()
            };
        }

        if !layer_times_s.is_empty() {
            for mv in &mut moves {
                if mv.layer_time_s <= 0.0 {
                    if let Some(&lt) = layer_times_s.get(mv.layer_index as usize) {
                        mv.layer_time_s = lt;
                    }
                }
            }
        }

        if !layer_zs.is_empty() && layer_move_ends.len() == layer_zs.len() {
            Self::finalize(
                moves,
                layer_zs,
                layer_move_ends,
                &filaments,
                overrides.as_ref(),
            )
        } else {
            let mut buf = Self::from_moves_with_filaments(moves, &filaments);
            if let Some(ov) = overrides.as_ref() {
                buf.summary = compute_summary(
                    &buf.moves,
                    buf.layer_zs.len(),
                    &filaments,
                    &buf.filament_colors,
                    Some(ov),
                );
            }
            buf
        }
    }

    fn finalize(
        moves: Vec<ToolpathMove>,
        layer_zs: Vec<f32>,
        layer_move_ends: Vec<usize>,
        filaments: &[FilamentMeta],
        overrides: Option<&ExternalSummaryOverrides>,
    ) -> Self {
        let mut vertices = Vec::with_capacity(moves.len() * 2);
        for mv in &moves {
            vertices.push(ToolpathVertex {
                position: mv.start,
                role: mv.role,
            });
            vertices.push(ToolpathVertex {
                position: mv.end,
                role: mv.role,
            });
        }
        let layer_vertex_ends: Vec<usize> = layer_move_ends.iter().map(|&m| m * 2).collect();
        let filament_colors = extract_filament_colors(filaments);
        let summary = compute_summary(
            &moves,
            layer_zs.len(),
            filaments,
            &filament_colors,
            overrides,
        );
        Self {
            vertices,
            layer_zs,
            layer_vertex_ends,
            moves,
            layer_move_ends,
            summary,
            filament_colors,
            tool_colors: Vec::new(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.moves.is_empty() && self.vertices.is_empty()
    }

    pub fn layer_count(&self) -> usize {
        self.layer_zs.len()
    }

    pub fn move_count(&self) -> usize {
        self.moves.len()
    }

    /// Contiguous range of move indices belonging to `layer`.
    pub fn layer_move_range(&self, layer: usize) -> Range<usize> {
        let Some(&end) = self.layer_move_ends.get(layer) else {
            return 0..0;
        };
        let start = if layer == 0 {
            0
        } else {
            self.layer_move_ends[layer - 1]
        };
        start.min(self.moves.len())..end.min(self.moves.len())
    }

    /// Number of moves in `layer`.
    pub fn moves_in_layer(&self, layer: usize) -> usize {
        self.layer_move_range(layer).len()
    }

    /// Contiguous range of move indices covered by `range` (`[min_layer..=max_layer]` + optional
    /// single-layer move cutoff inside `max_layer`).
    pub fn moves_in_range(&self, range: SliceRange) -> Range<usize> {
        if self.moves.is_empty() || self.layer_move_ends.is_empty() {
            return 0..0;
        }
        let last_layer = self.layer_move_ends.len() - 1;
        let min_l = range.min_layer.min(last_layer);
        let max_l = range.max_layer.min(last_layer);
        if min_l > max_l {
            return 0..0;
        }
        let start = if min_l == 0 {
            0
        } else {
            self.layer_move_ends[min_l - 1]
        };
        let max_layer_start = if max_l == 0 {
            0
        } else {
            self.layer_move_ends[max_l - 1]
        };
        let max_layer_end = self.layer_move_ends[max_l];
        let end = match range.max_move_in_layer {
            Some(cap) => max_layer_start.saturating_add(cap).min(max_layer_end),
            None => max_layer_end,
        };
        let start = start.min(self.moves.len());
        let end = end.min(self.moves.len()).max(start);
        start..end
    }

    /// World-space position of the nozzle at the end of the active playback move range.
    pub fn active_move_endpoint(&self, range: Range<usize>) -> Option<Vec3> {
        if !self.moves.is_empty() {
            let end = range.end.min(self.moves.len());
            if end > range.start {
                return Some(self.moves[end - 1].end);
            }
            if range.start < self.moves.len() {
                return Some(self.moves[range.start].start);
            }
            return None;
        }
        self.vertices.last().map(|v| v.position)
    }

    /// Iterate visible `(move_index, &ToolpathMove)` inside `range` matching `visibility`.
    pub fn visible_moves(
        &self,
        range: SliceRange,
        visibility: PreviewVisibility,
    ) -> impl Iterator<Item = (usize, &ToolpathMove)> {
        let span = self.moves_in_range(range);
        let start = span.start;
        self.moves[span]
            .iter()
            .enumerate()
            .filter(move |(_, mv)| visibility.is_visible(mv.role))
            .map(move |(offset, mv)| (start + offset, mv))
    }

    /// Evaluate the RGB color for `mv` under `scheme`.
    pub fn move_color(&self, mv: &ToolpathMove, scheme: ColorScheme) -> [f32; 3] {
        evaluate_move_color(
            mv,
            scheme,
            &self.summary,
            &self.filament_colors,
            &self.tool_colors,
        )
    }

    /// Build the color legend (stops + min/max ticks or discrete swatches) for `scheme`.
    pub fn legend(&self, scheme: ColorScheme) -> ColorLegend {
        build_legend(
            scheme,
            &self.summary,
            &self.filament_colors,
            &self.tool_colors,
        )
    }

    pub fn summary(&self) -> &SliceSummary {
        &self.summary
    }

    /// Update loaded filament RGB colors (for `ColorScheme::Filament`) and refresh legend/usage colors.
    pub fn set_filament_colors(&mut self, colors: Vec<[f32; 3]>) {
        self.filament_colors = colors;
        for u in &mut self.summary.filament_usage {
            u.color = filament_color_for(u.filament_id, &self.filament_colors);
        }
    }

    /// Override per-extruder / nozzle RGB colors (for `ColorScheme::Tool`).
    pub fn set_tool_colors(&mut self, colors: Vec<[f32; 3]>) {
        self.tool_colors = colors;
    }

    /// Recompute `SliceSummary` with updated filament density / cost / colors.
    pub fn recompute_summary(&mut self, filaments: &[FilamentMeta]) {
        if !filaments.is_empty() {
            self.filament_colors = extract_filament_colors(filaments);
        }
        self.summary = compute_summary(
            &self.moves,
            self.layer_zs.len(),
            filaments,
            &self.filament_colors,
            None,
        );
    }

    pub fn layer_index_for_vertices(&self, vertices: usize) -> usize {
        self.layer_vertex_ends
            .iter()
            .position(|&end| vertices <= end)
            .unwrap_or_else(|| self.layer_zs.len().saturating_sub(1))
    }

    pub fn vertices_for_layer(&self, layer: usize) -> usize {
        self.layer_vertex_ends
            .get(layer)
            .copied()
            .or_else(|| self.layer_vertex_ends.last().copied())
            .unwrap_or(self.vertices.len())
    }

    /// Legacy flat-vertex filter kept for backward compatibility.
    pub fn visible(
        &self,
        max_z: f32,
        max_vertices: usize,
        hide: impl Fn(ExtrusionRole) -> bool,
    ) -> impl Iterator<Item = &ToolpathVertex> {
        self.vertices
            .iter()
            .take(if max_vertices == 0 {
                self.vertices.len()
            } else {
                max_vertices.min(self.vertices.len())
            })
            .filter(move |v| v.position.z <= max_z + 1e-4 && !hide(v.role))
    }
}

fn extract_filament_colors(filaments: &[FilamentMeta]) -> Vec<[f32; 3]> {
    let Some(max_id) = filaments.iter().map(|f| usize::from(f.id)).max() else {
        return Vec::new();
    };
    let mut colors: Vec<[f32; 3]> = (0..=max_id)
        .map(|i| DEFAULT_FILAMENT_COLORS[i % DEFAULT_FILAMENT_COLORS.len()])
        .collect();
    for f in filaments {
        colors[usize::from(f.id)] = f.color;
    }
    colors
}

fn default_speed_for_role(role: ExtrusionRole) -> f32 {
    match role {
        ExtrusionRole::OuterWall => 120.0,
        ExtrusionRole::InnerWall => 180.0,
        ExtrusionRole::OverhangWall => 45.0,
        ExtrusionRole::SparseInfill => 240.0,
        ExtrusionRole::SolidInfill => 200.0,
        ExtrusionRole::GapInfill => 150.0,
        ExtrusionRole::TopSurface => 140.0,
        ExtrusionRole::BottomSurface => 160.0,
        ExtrusionRole::Bridge => 50.0,
        ExtrusionRole::Ironing | ExtrusionRole::SupportIroning => 30.0,
        ExtrusionRole::Support | ExtrusionRole::SupportInterface => 150.0,
        ExtrusionRole::Skirt | ExtrusionRole::Brim => 60.0,
        ExtrusionRole::PrimeTower | ExtrusionRole::Flush => 150.0,
        ExtrusionRole::Travel => 400.0,
        _ => 100.0,
    }
}

fn default_width_for_role(role: ExtrusionRole) -> f32 {
    match role {
        ExtrusionRole::OuterWall => 0.42,
        ExtrusionRole::InnerWall => 0.45,
        ExtrusionRole::SparseInfill => 0.45,
        ExtrusionRole::SolidInfill | ExtrusionRole::TopSurface | ExtrusionRole::BottomSurface => {
            0.42
        }
        ExtrusionRole::Support | ExtrusionRole::SupportInterface => 0.38,
        ExtrusionRole::Ironing | ExtrusionRole::SupportIroning => 0.15,
        _ => 0.42,
    }
}

fn emit_slice_paths(
    moves: &mut Vec<ToolpathMove>,
    paths: &[elysian_geom::Polyline],
    layer_index: u32,
    z: f32,
    layer_height_mm: f32,
    role: ExtrusionRole,
    closed: bool,
) {
    let speed = default_speed_for_role(role);
    let width = default_width_for_role(role);
    let fan = if layer_index == 0 { 0.0 } else { 100.0 };
    for path in paths {
        if path.len() < 2 {
            continue;
        }
        let n = path.len();
        let count = if closed { n } else { n - 1 };
        for i in 0..count {
            let a = point_to_vec3(path[i], z);
            let b = point_to_vec3(path[(i + 1) % n], z);
            let mut mv = ToolpathMove {
                start: a,
                end: b,
                role,
                speed_mm_s: speed,
                volumetric_flow_mm3_s: 0.0,
                layer_index,
                layer_z: z,
                layer_time_s: 0.0,
                fan_percent: fan,
                extruder_id: 0,
                filament_id: 0,
                line_width_mm: width,
                layer_height_mm,
                e_delta_mm: 0.0,
                time_s: 0.0,
            };
            mv.volumetric_flow_mm3_s = mv.effective_volumetric_flow();
            mv.time_s = mv.effective_duration_s();
            moves.push(mv);
        }
    }
}

fn point_to_vec3(p: elysian_geom::Point, z: f32) -> Vec3 {
    Vec3::new(unscale(p.x) as f32, unscale(p.y) as f32, z)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[allow(clippy::too_many_arguments)]
    fn sample_move(
        layer: u32,
        start: [f32; 3],
        end: [f32; 3],
        role: ExtrusionRole,
        speed: f32,
        flow: f32,
        fan: u8,
        extruder: u8,
        filament: u8,
        layer_time: f32,
    ) -> ToolpathMove {
        ToolpathMove::from_processed(
            start, end, role, speed, flow, layer, end[2], layer_time, fan, extruder, filament,
            0.42, 0.20, 0.0, 0.0,
        )
    }

    fn build_rich_buffer() -> ToolpathBuffer {
        let moves = vec![
            // Layer 0: T0 / Filament 0, fan 0%
            sample_move(
                0,
                [0.0, 0.0, 0.2],
                [20.0, 0.0, 0.2],
                ExtrusionRole::OuterWall,
                60.0,
                5.0,
                0,
                0,
                0,
                10.0,
            ),
            sample_move(
                0,
                [20.0, 0.0, 0.2],
                [20.0, 20.0, 0.2],
                ExtrusionRole::InnerWall,
                120.0,
                10.0,
                0,
                0,
                0,
                10.0,
            ),
            sample_move(
                0,
                [20.0, 20.0, 0.2],
                [20.0, 20.0, 0.2],
                ExtrusionRole::Retract,
                40.0,
                0.0,
                0,
                0,
                0,
                10.0,
            ),
            sample_move(
                0,
                [20.0, 20.0, 0.2],
                [0.0, 20.0, 0.2],
                ExtrusionRole::Travel,
                400.0,
                0.0,
                0,
                0,
                0,
                10.0,
            ),
            // Layer 1: switch to T1 / Filament 1, prime tower + flush + sparse infill + seam, fan 100%
            sample_move(
                1,
                [0.0, 0.0, 0.4],
                [10.0, 0.0, 0.4],
                ExtrusionRole::Flush,
                100.0,
                8.0,
                50,
                1,
                1,
                25.0,
            ),
            sample_move(
                1,
                [10.0, 0.0, 0.4],
                [30.0, 0.0, 0.4],
                ExtrusionRole::PrimeTower,
                150.0,
                12.0,
                100,
                1,
                1,
                25.0,
            ),
            sample_move(
                1,
                [0.0, 0.0, 0.4],
                [20.0, 0.0, 0.4],
                ExtrusionRole::SparseInfill,
                240.0,
                20.0,
                100,
                1,
                1,
                25.0,
            ),
            sample_move(
                1,
                [20.0, 0.0, 0.4],
                [20.0, 0.0, 0.4],
                ExtrusionRole::Seam,
                0.0,
                0.0,
                100,
                1,
                1,
                25.0,
            ),
            sample_move(
                1,
                [20.0, 0.0, 0.4],
                [18.0, 0.0, 0.4],
                ExtrusionRole::Wipe,
                80.0,
                0.0,
                100,
                1,
                1,
                25.0,
            ),
            sample_move(
                1,
                [18.0, 0.0, 0.4],
                [18.0, 0.0, 0.4],
                ExtrusionRole::Unretract,
                40.0,
                0.0,
                100,
                1,
                1,
                25.0,
            ),
        ];

        let filaments = vec![
            FilamentMeta {
                id: 0,
                name: "Bambu PLA Basic Orange".into(),
                color: [1.0, 0.4, 0.1],
                diameter_mm: 1.75,
                density_g_cm3: 1.24,
                cost_per_kg: 25.0,
            },
            FilamentMeta {
                id: 1,
                name: "Bambu PLA Matte Blue".into(),
                color: [0.1, 0.4, 0.9],
                diameter_mm: 1.75,
                density_g_cm3: 1.30,
                cost_per_kg: 30.0,
            },
        ];

        ToolpathBuffer::from_moves_with_filaments(moves, &filaments)
    }

    #[test]
    fn all_seven_color_schemes_and_legends_work() {
        let buf = build_rich_buffer();
        assert_eq!(ColorScheme::ALL.len(), 7);

        // 1. LineType
        assert_eq!(
            buf.move_color(&buf.moves[0], ColorScheme::LineType),
            ExtrusionRole::OuterWall.line_type_color()
        );
        assert_ne!(
            buf.move_color(&buf.moves[0], ColorScheme::LineType),
            buf.move_color(&buf.moves[6], ColorScheme::LineType)
        );
        match buf.legend(ColorScheme::LineType) {
            ColorLegend::Discrete { scheme, entries } => {
                assert_eq!(scheme, ColorScheme::LineType);
                assert!(!entries.is_empty());
            }
            _ => panic!("LineType legend must be discrete"),
        }

        // 2. Speed: 60 mm/s (min -> blue) vs 240 mm/s (max -> red); travel (400 mm/s) excluded from range!
        assert_eq!(buf.summary.speed_range, (60.0, 240.0));
        let slow = buf.move_color(&buf.moves[0], ColorScheme::Speed);
        let fast = buf.move_color(&buf.moves[6], ColorScheme::Speed);
        assert!(slow[2] > slow[0], "slow speed should be blue-ish: {slow:?}");
        assert!(fast[0] > fast[2], "fast speed should be red-ish: {fast:?}");
        match buf.legend(ColorScheme::Speed) {
            ColorLegend::Continuous {
                min,
                max,
                unit,
                stops,
                ..
            } => {
                assert_eq!((min, max), (60.0, 240.0));
                assert_eq!(unit, "mm/s");
                assert_eq!(stops.len(), 6);
                assert_eq!(stops.first().unwrap().value, 60.0);
                assert_eq!(stops.last().unwrap().value, 240.0);
            }
            _ => panic!("Speed legend must be continuous"),
        }

        // 3. Flow: 5.0 (min -> blue) vs 20.0 (max -> red)
        assert_eq!(buf.summary.flow_range, (5.0, 20.0));
        let low_flow = buf.move_color(&buf.moves[0], ColorScheme::Flow);
        let high_flow = buf.move_color(&buf.moves[6], ColorScheme::Flow);
        assert!(low_flow[2] > low_flow[0]);
        assert!(high_flow[0] > high_flow[2]);
        match buf.legend(ColorScheme::Flow) {
            ColorLegend::Continuous { unit, min, max, .. } => {
                assert_eq!(unit, "mm³/s");
                assert_eq!((min, max), (5.0, 20.0));
            }
            _ => panic!("Flow legend must be continuous"),
        }

        // 4. LayerTime: 10.0s (min -> blue) vs 25.0s (max -> red)
        assert_eq!(buf.summary.layer_time_range, (10.0, 25.0));
        let short_lt = buf.move_color(&buf.moves[0], ColorScheme::LayerTime);
        let long_lt = buf.move_color(&buf.moves[6], ColorScheme::LayerTime);
        assert!(short_lt[2] > short_lt[0]);
        assert!(long_lt[0] > long_lt[2]);

        // 5. FanSpeed: 0% (blue) vs 100% (red)
        assert_eq!(buf.summary.fan_range, (0.0, 100.0));
        let fan0 = buf.move_color(&buf.moves[0], ColorScheme::FanSpeed);
        let fan100 = buf.move_color(&buf.moves[6], ColorScheme::FanSpeed);
        assert!(fan0[2] > fan0[0]);
        assert!(fan100[0] > fan100[2]);

        // 6. Filament: uses loaded custom RGBs
        assert_eq!(
            buf.move_color(&buf.moves[0], ColorScheme::Filament),
            [1.0, 0.4, 0.1]
        );
        assert_eq!(
            buf.move_color(&buf.moves[6], ColorScheme::Filament),
            [0.1, 0.4, 0.9]
        );
        match buf.legend(ColorScheme::Filament) {
            ColorLegend::Discrete { entries, .. } => assert_eq!(entries.len(), 2),
            _ => panic!("Filament legend must be discrete"),
        }

        // 7. Tool: H2C Left (T0) vs Right (T1) distinct colors
        let t0 = buf.move_color(&buf.moves[0], ColorScheme::Tool);
        let t1 = buf.move_color(&buf.moves[6], ColorScheme::Tool);
        assert_ne!(t0, t1);
        match buf.legend(ColorScheme::Tool) {
            ColorLegend::Discrete { entries, .. } => {
                assert_eq!(entries.len(), 2);
                assert!(entries[0].label.contains("Left Nozzle"));
                assert!(entries[1].label.contains("Right Nozzle"));
            }
            _ => panic!("Tool legend must be discrete"),
        }

        // Markers retain their distinct colors across schemes
        assert_eq!(
            buf.move_color(&buf.moves[2], ColorScheme::Speed),
            ExtrusionRole::Retract.line_type_color()
        );
        assert_eq!(
            buf.move_color(&buf.moves[7], ColorScheme::Flow),
            ExtrusionRole::Seam.line_type_color()
        );
    }

    #[test]
    fn visibility_filtering_toggles_individual_roles_and_markers() {
        let buf = build_rich_buffer();
        let full = SliceRange::full(buf.layer_count());

        // Default visibility: all extrusions + Seam visible; Travel/Retract/Unretract/Wipe hidden
        let default_vis = PreviewVisibility::default();
        let roles: Vec<ExtrusionRole> = buf
            .visible_moves(full, default_vis)
            .map(|(_, m)| m.role)
            .collect();
        assert!(roles.contains(&ExtrusionRole::OuterWall));
        assert!(roles.contains(&ExtrusionRole::SparseInfill));
        assert!(roles.contains(&ExtrusionRole::Seam));
        assert!(!roles.contains(&ExtrusionRole::Travel));
        assert!(!roles.contains(&ExtrusionRole::Retract));
        assert!(!roles.contains(&ExtrusionRole::Unretract));
        assert!(!roles.contains(&ExtrusionRole::Wipe));

        // Turn on travel & retractions, hide OuterWall
        let mut custom = default_vis;
        custom.set_show_travel(true);
        custom.set_show_retractions(true);
        custom.set_show_wipes(true);
        custom.set_show_unretractions(true);
        custom.set_show_seams(false);
        custom.set_visible(ExtrusionRole::OuterWall, false);
        let roles: Vec<ExtrusionRole> = buf
            .visible_moves(full, custom)
            .map(|(_, m)| m.role)
            .collect();
        assert!(!roles.contains(&ExtrusionRole::OuterWall));
        assert!(!roles.contains(&ExtrusionRole::Seam));
        assert!(roles.contains(&ExtrusionRole::Travel));
        assert!(roles.contains(&ExtrusionRole::Retract));
        assert!(roles.contains(&ExtrusionRole::Unretract));
        assert!(roles.contains(&ExtrusionRole::Wipe));

        // Legacy hide_infill flag hides SparseInfill only (never clobbers SolidInfill / GapInfill)
        let legacy = PreviewVisibility::default().with_legacy_flags(true, false);
        assert!(!legacy.is_visible(ExtrusionRole::SparseInfill));
        assert!(!legacy.is_visible(ExtrusionRole::Infill));
        assert!(legacy.is_visible(ExtrusionRole::SolidInfill));
        assert!(legacy.is_visible(ExtrusionRole::GapInfill));
        assert!(legacy.is_visible(ExtrusionRole::OuterWall));
    }

    #[test]
    fn layer_range_and_single_layer_move_slicing() {
        let buf = build_rich_buffer();
        assert_eq!(buf.layer_count(), 2);
        assert_eq!(buf.layer_move_range(0), 0..4);
        assert_eq!(buf.layer_move_range(1), 4..10);

        // Only layer 0
        assert_eq!(
            buf.moves_in_range(SliceRange {
                min_layer: 0,
                max_layer: 0,
                max_move_in_layer: None,
            }),
            0..4
        );
        // Only layer 1, capped to first 3 moves within layer 1
        assert_eq!(
            buf.moves_in_range(SliceRange {
                min_layer: 1,
                max_layer: 1,
                max_move_in_layer: Some(3),
            }),
            4..7
        );
        // Layers 0..=1 with layer 1 capped to 2 moves
        assert_eq!(
            buf.moves_in_range(SliceRange {
                min_layer: 0,
                max_layer: 1,
                max_move_in_layer: Some(2),
            }),
            0..6
        );
        // Inverted min > max yields empty range
        assert_eq!(
            buf.moves_in_range(SliceRange {
                min_layer: 1,
                max_layer: 0,
                max_move_in_layer: None,
            }),
            0..0
        );
    }

    #[test]
    fn slice_summary_computes_time_filament_waste_and_h2c_nozzles() {
        let buf = build_rich_buffer();
        let s = buf.summary();

        assert_eq!(s.layer_count, 2);
        assert_eq!(s.total_moves, 10);
        assert!(s.total_time_s > 0.0);
        assert_eq!(s.toolchange_count, 1, "T0/F0 -> T1/F1 is 1 toolchange");

        // Feature breakdown percentages sum to ~100%
        let pct_sum: f32 = s.feature_breakdown.iter().map(|f| f.percent).sum();
        assert!(
            (pct_sum - 100.0).abs() < 0.5,
            "feature percentages should sum to 100%, got {pct_sum}"
        );

        // Filament usage: 2 filaments with non-zero weight/volume/cost
        assert_eq!(s.filament_usage.len(), 2);
        assert!(s.total_filament_mm > 0.0);
        assert!(s.total_filament_cm3 > 0.0);
        assert!(s.total_filament_g > 0.0);
        assert!(s.total_cost > 0.0);

        // Waste: both flush and prime tower accounted for
        assert!(s.flush_waste_mm3 > 0.0);
        assert!(s.flush_waste_g > 0.0);
        assert!(s.prime_tower_waste_mm > 0.0);
        assert!(s.prime_tower_waste_g > 0.0);
        assert!((s.total_waste_g - (s.flush_waste_g + s.prime_tower_waste_g)).abs() < 1e-9);

        // H2C dual nozzle stats
        assert_eq!(s.nozzle_stats.len(), 2);
        assert_eq!(s.nozzle_stats[0].extruder_id, 0);
        assert_eq!(s.nozzle_stats[1].extruder_id, 1);
        assert!(s.nozzle_stats[0].filament_mm > 0.0);
        assert!(s.nozzle_stats[1].filament_mm > 0.0);
    }

    #[test]
    fn from_slice_preserves_backward_compat_and_populates_rich_moves() {
        let p = |x: f64, y: f64| {
            elysian_geom::Point::new(elysian_geom::scale(x), elysian_geom::scale(y))
        };
        let square = vec![p(0.0, 0.0), p(10.0, 0.0), p(10.0, 10.0), p(0.0, 10.0)];
        let layer = elysian_slicer::Layer {
            z_mm: 0.1,
            index: 0,
            height_mm: 0.2,
            print_z_mm: 0.2,
            contours: Vec::new(),
            outer_walls: vec![square.clone()],
            inner_walls: Vec::new(),
            gap_infill: vec![vec![p(1.0, 1.0), p(9.0, 1.0)]],
            infill_region: Vec::new(),
            infill: vec![vec![p(2.0, 2.0), p(8.0, 8.0)]],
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
        let sliced = SliceResult {
            layers: vec![layer],
        };
        let buf = ToolpathBuffer::from_slice(&sliced);

        assert!(!buf.is_empty());
        assert_eq!(buf.layer_zs.len(), 1);
        assert_eq!(buf.moves.len(), 6); // 4 outer wall + 1 gap infill + 1 sparse infill
        assert_eq!(buf.vertices.len(), buf.moves.len() * 2);
        assert_eq!(buf.layer_vertex_ends, vec![12]);
        assert_eq!(buf.layer_move_ends, vec![6]);
        assert!(buf.moves.iter().any(|m| m.role == ExtrusionRole::GapInfill));
        assert!(buf.summary.total_time_s > 0.0);
        assert!(buf.summary.total_filament_g > 0.0);
        assert_eq!(ExtrusionRole::Infill, ExtrusionRole::SparseInfill);
        assert_eq!(ExtrusionRole::Infill.label(), "Sparse infill");
    }

    #[test]
    fn from_processed_toolpath_accepts_authoritative_overrides() {
        let base = build_rich_buffer();
        let input = ProcessedToolpathInput {
            moves: base.moves.clone(),
            layer_zs: base.layer_zs.clone(),
            layer_times_s: vec![10.0, 25.0],
            layer_move_ends: base.layer_move_ends.clone(),
            filaments: Vec::new(),
            overrides: Some(ExternalSummaryOverrides {
                total_time_s: Some(420.0),
                toolchange_count: Some(7),
                total_flush_volume_mm3: Some(500.0),
                total_cost: Some(3.45),
                ..Default::default()
            }),
        };
        let buf = ToolpathBuffer::from_processed_toolpath(input);
        assert_eq!(buf.summary.total_time_s, 420.0);
        assert_eq!(buf.summary.toolchange_count, 7);
        assert!((buf.summary.flush_waste_mm3 - 500.0).abs() < 1e-6);
        assert!((buf.summary.total_cost - 3.45).abs() < 1e-6);
    }

    #[test]
    fn legacy_visibility_flags_do_not_clobber_sibling_roles() {
        let vis = PreviewVisibility::all().with_legacy_flags(true, true);
        assert!(!vis.is_visible(ExtrusionRole::SparseInfill));
        assert!(
            vis.is_visible(ExtrusionRole::SolidInfill),
            "hiding SparseInfill must not hide SolidInfill"
        );
        assert!(
            vis.is_visible(ExtrusionRole::GapInfill),
            "hiding SparseInfill must not hide GapInfill"
        );
        assert!(!vis.is_visible(ExtrusionRole::Support));
        assert!(
            vis.is_visible(ExtrusionRole::SupportInterface),
            "hiding Support must not hide SupportInterface"
        );
        assert!(
            vis.is_visible(ExtrusionRole::SupportIroning),
            "hiding Support must not hide SupportIroning"
        );
    }

    #[test]
    fn active_move_endpoint_tracks_playback_cutoff() {
        let buf = build_rich_buffer();
        let end0 = buf.active_move_endpoint(0..1).expect("first move endpoint");
        assert_eq!(end0, buf.moves[0].end);
        let end_all = buf
            .active_move_endpoint(0..buf.moves.len())
            .expect("last move endpoint");
        assert_eq!(end_all, buf.moves.last().unwrap().end);
    }
}
