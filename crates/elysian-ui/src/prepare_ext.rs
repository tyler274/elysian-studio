//! Extended Prepare-tab state, messages, full 5-tab Process settings + search,
//! per-object/per-volume override editor, object/plate CRUD, planar Cut,
//! MMU Color & Support/Seam Paint, Variable Layer Height, Measure, and Undo/Redo.

use std::collections::{HashMap, VecDeque};

use elysian_config::{
    BrimType, DraftShield, FuzzySkinType, InfillPattern, IroningType, SeamPosition, SeamScarfType,
    SliceSettings, SupportBasePattern, SupportType, SurfacePattern, TopOneWallType, WallGenerator,
};
use elysian_geom::TriangleMesh;
use elysian_gpu::{MeasureOverlay, PlaterTool};
use elysian_model::{
    ray_pick_point, Instance, LayerHeightKnot, LayerHeightProfile, Measurement, Model,
    PrimitiveKind, TrianglePaint, UndoStack, VolumeType,
};
use glam::Vec3;
use iced::widget::{
    button, checkbox, column, container, pick_list, row, slider, text, text_input, Space,
};
use iced::{Alignment, Color, Element, Fill};

use crate::prefs::format_length;
use crate::{theme, Message, PaintKind, ProcessTab};

/// Which extended Prepare tool drawer is open alongside the plater toolbar.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PrepareToolPanel {
    #[default]
    None,
    AddPrimitive,
    Cut,
    ColorPaint,
    SupportSeamPaint,
    VariableLayerHeight,
    Measure,
}

/// Brush mode for Support / Seam / Fuzzy / Color painting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ExtPaintMode {
    #[default]
    Enforcer,
    Blocker,
    Erase,
}

impl ExtPaintMode {
    pub const ALL: [Self; 3] = [Self::Enforcer, Self::Blocker, Self::Erase];
}

impl std::fmt::Display for ExtPaintMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Enforcer => "Enforcer",
            Self::Blocker => "Blocker",
            Self::Erase => "Erase",
        })
    }
}

/// Bambu Studio's 4 support generation modes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SupportStyleChoice {
    #[default]
    NormalAuto,
    TreeAuto,
    NormalManual,
    TreeManual,
}

impl SupportStyleChoice {
    pub const ALL: [Self; 4] = [
        Self::NormalAuto,
        Self::TreeAuto,
        Self::NormalManual,
        Self::TreeManual,
    ];

    pub fn from_settings(s: &SliceSettings) -> Self {
        match (s.support_type, s.support_critical_regions_only) {
            (SupportType::Tree, true) => Self::TreeManual,
            (SupportType::Tree, false) => Self::TreeAuto,
            (SupportType::Classic, true) => Self::NormalManual,
            (SupportType::Classic, false) => Self::NormalAuto,
        }
    }

    pub fn apply(self, s: &mut SliceSettings) {
        match self {
            Self::NormalAuto => {
                s.support_type = SupportType::Classic;
                s.support_critical_regions_only = false;
            }
            Self::TreeAuto => {
                s.support_type = SupportType::Tree;
                s.support_critical_regions_only = false;
            }
            Self::NormalManual => {
                s.support_type = SupportType::Classic;
                s.support_critical_regions_only = true;
            }
            Self::TreeManual => {
                s.support_type = SupportType::Tree;
                s.support_critical_regions_only = true;
            }
        }
    }

    pub fn as_config_str(self) -> &'static str {
        match self {
            Self::NormalAuto => "normal(auto)",
            Self::TreeAuto => "tree(auto)",
            Self::NormalManual => "normal(manual)",
            Self::TreeManual => "tree(manual)",
        }
    }
}

impl std::fmt::Display for SupportStyleChoice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_config_str())
    }
}

/// All 19 supported infill patterns (covers all 17+ Bambu Studio infill patterns).
pub const ALL_INFILL_PATTERNS: [InfillPattern; 19] = [
    InfillPattern::Gyroid,
    InfillPattern::Grid,
    InfillPattern::Rectilinear,
    InfillPattern::Concentric,
    InfillPattern::Honeycomb,
    InfillPattern::Honeycomb3D,
    InfillPattern::Cubic,
    InfillPattern::AdaptiveCubic,
    InfillPattern::SupportCubic,
    InfillPattern::Triangles,
    InfillPattern::Stars,
    InfillPattern::CrossHatch,
    InfillPattern::Lightning,
    InfillPattern::Lattice2D,
    InfillPattern::LockedZag,
    InfillPattern::Hilbert,
    InfillPattern::Archimedean,
    InfillPattern::Octagram,
    InfillPattern::CrossZag,
];

/// Display wrapper for dropdowns in `pick_list` (keeps `elysian-config` untouched).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Choice<T: Copy + PartialEq>(pub T, pub &'static str);

impl<T: Copy + PartialEq> std::fmt::Display for Choice<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.1)
    }
}

pub fn infill_pattern_label(p: InfillPattern) -> &'static str {
    match p {
        InfillPattern::Rectilinear => "Rectilinear",
        InfillPattern::Grid => "Grid",
        InfillPattern::Concentric => "Concentric",
        InfillPattern::Gyroid => "Gyroid",
        InfillPattern::Honeycomb => "Honeycomb",
        InfillPattern::Honeycomb3D => "3D Honeycomb",
        InfillPattern::Lightning => "Lightning",
        InfillPattern::AdaptiveCubic => "Adaptive Cubic",
        InfillPattern::SupportCubic => "Support Cubic",
        InfillPattern::Lattice2D => "2D Lattice",
        InfillPattern::LockedZag => "Locked Zag",
        InfillPattern::Cubic => "Cubic",
        InfillPattern::Triangles => "Triangles",
        InfillPattern::Stars => "Stars",
        InfillPattern::CrossHatch => "Cross Hatch",
        InfillPattern::Hilbert => "Hilbert Curve",
        InfillPattern::Archimedean => "Archimedean Chords",
        InfillPattern::Octagram => "Octagram Spiral",
        InfillPattern::CrossZag => "Cross Zag",
    }
}

pub fn surface_pattern_label(p: SurfacePattern) -> &'static str {
    match p {
        SurfacePattern::Rectilinear => "Rectilinear",
        SurfacePattern::Monotonic => "Monotonic",
        SurfacePattern::MonotonicLine => "Monotonic line",
        SurfacePattern::Concentric => "Concentric",
    }
}

pub fn wall_generator_label(w: WallGenerator) -> &'static str {
    match w {
        WallGenerator::Classic => "Classic",
        WallGenerator::Arachne => "Arachne",
    }
}

pub fn scarf_type_label(t: SeamScarfType) -> &'static str {
    match t {
        SeamScarfType::None => "None",
        SeamScarfType::External => "Contour",
        SeamScarfType::All => "Contour and hole",
    }
}

pub fn ironing_type_label(t: IroningType) -> &'static str {
    match t {
        IroningType::NoIroning => "No ironing",
        IroningType::TopSurfaces => "Top surfaces",
        IroningType::TopmostOnly => "Topmost surface only",
        IroningType::AllSolid => "All solid layers",
    }
}

pub fn support_base_label(p: SupportBasePattern) -> &'static str {
    match p {
        SupportBasePattern::Default => "Default",
        SupportBasePattern::Rectilinear => "Rectilinear",
        SupportBasePattern::RectilinearGrid => "Rectilinear grid",
        SupportBasePattern::Honeycomb => "Honeycomb",
        SupportBasePattern::Lightning => "Lightning",
        SupportBasePattern::None => "Hollow",
    }
}

pub fn brim_type_label(b: BrimType) -> &'static str {
    match b {
        BrimType::AutoBrim => "Auto",
        BrimType::OuterOnly => "Outer brim only",
        BrimType::InnerOnly => "Inner brim only",
        BrimType::OuterAndInner => "Outer and inner brim",
        BrimType::NoBrim => "No-brim",
        BrimType::BrimEars => "Painted / Ears",
    }
}

pub fn draft_shield_label(d: DraftShield) -> &'static str {
    match d {
        DraftShield::Disabled => "Disabled",
        DraftShield::Limited => "Limited",
        DraftShield::Enabled => "Enabled",
    }
}

pub fn fuzzy_skin_label(f: FuzzySkinType) -> &'static str {
    match f {
        FuzzySkinType::None => "None",
        FuzzySkinType::External => "Contour",
        FuzzySkinType::All => "Contour and hole",
        FuzzySkinType::AllWalls => "All walls",
    }
}

/// Float settings directly mapped onto [`SliceSettings`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FloatSetting {
    LayerHeight,
    InitialLayerHeight,
    LineWidth,
    OuterWallLineWidth,
    InnerWallLineWidth,
    TopSurfaceLineWidth,
    SparseInfillLineWidth,
    IroningFlowPct,
    IroningSpeed,
    InfillWallOverlapPct,
    InitialLayerSpeed,
    OuterWallSpeed,
    InnerWallSpeed,
    SparseInfillSpeed,
    InternalSolidInfillSpeed,
    TopSurfaceSpeed,
    BridgeSpeed,
    TravelSpeed,
    DefaultAcceleration,
    OuterWallAcceleration,
    InnerWallAcceleration,
    SupportThresholdAngle,
    SupportTopZDistance,
    SupportBottomZDistance,
    BrimWidth,
    FuzzySkinThickness,
    FuzzySkinPointDistance,
    PrimeTowerWidth,
    PrimeTowerVolume,
}

/// Unsigned integer settings directly mapped onto [`SliceSettings`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UintSetting {
    TopShellLayers,
    BottomShellLayers,
    SupportInterfaceLayers,
    RaftLayers,
    SkirtLoops,
}

/// Boolean settings directly mapped onto [`SliceSettings`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BoolSetting {
    EnableArcFitting,
    DetectThinWalls,
    EnableOverhangSpeed,
    SupportOnBuildPlateOnly,
    EnablePrimeTower,
    FlushIntoInfill,
    FlushIntoObjects,
}

/// Unique identifier for every setting exposed across the 5 Global Process tabs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SettingId {
    // Quality
    LayerHeight,
    InitialLayerHeight,
    LineWidth,
    OuterWallLineWidth,
    InnerWallLineWidth,
    TopSurfaceLineWidth,
    SparseInfillLineWidth,
    WallGenerator,
    SeamPosition,
    ScarfSeam,
    IroningType,
    IroningFlow,
    IroningSpeed,
    ArcFitting,
    AdaptiveLayerHeight,
    // Strength
    WallLoops,
    TopShellLayers,
    TopSurfacePattern,
    BottomShellLayers,
    BottomSurfacePattern,
    SparseInfillDensity,
    SparseInfillPattern,
    InfillWallOverlap,
    DetectThinWalls,
    // Speed
    InitialLayerSpeed,
    OuterWallSpeed,
    InnerWallSpeed,
    SparseInfillSpeed,
    InternalSolidInfillSpeed,
    TopSurfaceSpeed,
    OverhangSlowdown,
    BridgeSpeed,
    TravelSpeed,
    DefaultAcceleration,
    OuterWallAcceleration,
    InnerWallAcceleration,
    NozzleTemp,
    // Support
    EnableSupport,
    SupportType,
    SupportThresholdAngle,
    SupportOnBuildPlateOnly,
    SupportTopZDistance,
    SupportBottomZDistance,
    SupportInterfaceLayers,
    SupportStyle,
    RaftLayers,
    // Others
    BrimType,
    BrimWidth,
    SkirtLoops,
    DraftShield,
    FuzzySkin,
    FuzzySkinThickness,
    FuzzySkinPointDistance,
    PrimeTowerEnable,
    PrimeTowerWidth,
    PrimeTowerVolume,
    PrintSequence,
    FlushIntoInfill,
    FlushIntoObjects,
}

/// Metadata entry for the real cross-tab settings search index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SettingMeta {
    pub id: SettingId,
    pub tab: ProcessTab,
    pub group: &'static str,
    pub label: &'static str,
    pub key: &'static str,
}

/// Complete catalog of every exposed Global Process setting across all 5 tabs.
pub const SETTING_CATALOG: &[SettingMeta] = &[
    // --- Quality ---
    SettingMeta {
        id: SettingId::LayerHeight,
        tab: ProcessTab::Quality,
        group: "Layer height",
        label: "Layer height",
        key: "layer_height",
    },
    SettingMeta {
        id: SettingId::InitialLayerHeight,
        tab: ProcessTab::Quality,
        group: "Layer height",
        label: "Initial layer height",
        key: "initial_layer_print_height",
    },
    SettingMeta {
        id: SettingId::LineWidth,
        tab: ProcessTab::Quality,
        group: "Line width",
        label: "Default line width",
        key: "line_width",
    },
    SettingMeta {
        id: SettingId::OuterWallLineWidth,
        tab: ProcessTab::Quality,
        group: "Line width",
        label: "Outer wall line width",
        key: "outer_wall_line_width",
    },
    SettingMeta {
        id: SettingId::InnerWallLineWidth,
        tab: ProcessTab::Quality,
        group: "Line width",
        label: "Inner wall line width",
        key: "inner_wall_line_width",
    },
    SettingMeta {
        id: SettingId::TopSurfaceLineWidth,
        tab: ProcessTab::Quality,
        group: "Line width",
        label: "Top surface line width",
        key: "top_surface_line_width",
    },
    SettingMeta {
        id: SettingId::SparseInfillLineWidth,
        tab: ProcessTab::Quality,
        group: "Line width",
        label: "Sparse infill line width",
        key: "sparse_infill_line_width",
    },
    SettingMeta {
        id: SettingId::WallGenerator,
        tab: ProcessTab::Quality,
        group: "Wall generator",
        label: "Wall generator (Classic / Arachne)",
        key: "wall_generator",
    },
    SettingMeta {
        id: SettingId::SeamPosition,
        tab: ProcessTab::Quality,
        group: "Seam",
        label: "Seam position",
        key: "seam_position",
    },
    SettingMeta {
        id: SettingId::ScarfSeam,
        tab: ProcessTab::Quality,
        group: "Seam",
        label: "Scarf joint seam",
        key: "seam_slope_type",
    },
    SettingMeta {
        id: SettingId::IroningType,
        tab: ProcessTab::Quality,
        group: "Ironing",
        label: "Ironing type",
        key: "ironing_type",
    },
    SettingMeta {
        id: SettingId::IroningFlow,
        tab: ProcessTab::Quality,
        group: "Ironing",
        label: "Ironing flow",
        key: "ironing_flow",
    },
    SettingMeta {
        id: SettingId::IroningSpeed,
        tab: ProcessTab::Quality,
        group: "Ironing",
        label: "Ironing speed",
        key: "ironing_speed",
    },
    SettingMeta {
        id: SettingId::ArcFitting,
        tab: ProcessTab::Quality,
        group: "Precision",
        label: "Arc fitting",
        key: "enable_arc_fitting",
    },
    SettingMeta {
        id: SettingId::AdaptiveLayerHeight,
        tab: ProcessTab::Quality,
        group: "Variable layer height",
        label: "Adaptive / variable layer height",
        key: "adaptive_layer_height",
    },
    // --- Strength ---
    SettingMeta {
        id: SettingId::WallLoops,
        tab: ProcessTab::Strength,
        group: "Walls",
        label: "Wall loops",
        key: "wall_loops",
    },
    SettingMeta {
        id: SettingId::DetectThinWalls,
        tab: ProcessTab::Strength,
        group: "Walls",
        label: "Detect thin walls",
        key: "detect_thin_wall",
    },
    SettingMeta {
        id: SettingId::TopShellLayers,
        tab: ProcessTab::Strength,
        group: "Top / Bottom shells",
        label: "Top shell layers",
        key: "top_shell_layers",
    },
    SettingMeta {
        id: SettingId::TopSurfacePattern,
        tab: ProcessTab::Strength,
        group: "Top / Bottom shells",
        label: "Top surface pattern",
        key: "top_surface_pattern",
    },
    SettingMeta {
        id: SettingId::BottomShellLayers,
        tab: ProcessTab::Strength,
        group: "Top / Bottom shells",
        label: "Bottom shell layers",
        key: "bottom_shell_layers",
    },
    SettingMeta {
        id: SettingId::BottomSurfacePattern,
        tab: ProcessTab::Strength,
        group: "Top / Bottom shells",
        label: "Bottom surface pattern",
        key: "bottom_surface_pattern",
    },
    SettingMeta {
        id: SettingId::SparseInfillDensity,
        tab: ProcessTab::Strength,
        group: "Sparse infill",
        label: "Sparse infill density",
        key: "sparse_infill_density",
    },
    SettingMeta {
        id: SettingId::SparseInfillPattern,
        tab: ProcessTab::Strength,
        group: "Sparse infill",
        label: "Sparse infill pattern",
        key: "sparse_infill_pattern",
    },
    SettingMeta {
        id: SettingId::InfillWallOverlap,
        tab: ProcessTab::Strength,
        group: "Sparse infill",
        label: "Infill/wall overlap",
        key: "infill_wall_overlap",
    },
    // --- Speed ---
    SettingMeta {
        id: SettingId::InitialLayerSpeed,
        tab: ProcessTab::Speed,
        group: "Initial layer",
        label: "Initial layer speed",
        key: "initial_layer_speed",
    },
    SettingMeta {
        id: SettingId::OuterWallSpeed,
        tab: ProcessTab::Speed,
        group: "Layer speed",
        label: "Outer wall speed",
        key: "outer_wall_speed",
    },
    SettingMeta {
        id: SettingId::InnerWallSpeed,
        tab: ProcessTab::Speed,
        group: "Layer speed",
        label: "Inner wall speed",
        key: "inner_wall_speed",
    },
    SettingMeta {
        id: SettingId::SparseInfillSpeed,
        tab: ProcessTab::Speed,
        group: "Layer speed",
        label: "Sparse infill speed",
        key: "sparse_infill_speed",
    },
    SettingMeta {
        id: SettingId::InternalSolidInfillSpeed,
        tab: ProcessTab::Speed,
        group: "Layer speed",
        label: "Internal solid infill speed",
        key: "internal_solid_infill_speed",
    },
    SettingMeta {
        id: SettingId::TopSurfaceSpeed,
        tab: ProcessTab::Speed,
        group: "Layer speed",
        label: "Top surface speed",
        key: "top_surface_speed",
    },
    SettingMeta {
        id: SettingId::OverhangSlowdown,
        tab: ProcessTab::Speed,
        group: "Overhang & Bridge",
        label: "Slow down for overhangs",
        key: "enable_overhang_speed",
    },
    SettingMeta {
        id: SettingId::BridgeSpeed,
        tab: ProcessTab::Speed,
        group: "Overhang & Bridge",
        label: "Bridge speed",
        key: "bridge_speed",
    },
    SettingMeta {
        id: SettingId::TravelSpeed,
        tab: ProcessTab::Speed,
        group: "Travel",
        label: "Travel speed",
        key: "travel_speed",
    },
    SettingMeta {
        id: SettingId::DefaultAcceleration,
        tab: ProcessTab::Speed,
        group: "Acceleration",
        label: "Normal printing acceleration",
        key: "default_acceleration",
    },
    SettingMeta {
        id: SettingId::OuterWallAcceleration,
        tab: ProcessTab::Speed,
        group: "Acceleration",
        label: "Outer wall acceleration",
        key: "outer_wall_acceleration",
    },
    SettingMeta {
        id: SettingId::InnerWallAcceleration,
        tab: ProcessTab::Speed,
        group: "Acceleration",
        label: "Inner wall acceleration",
        key: "inner_wall_acceleration",
    },
    SettingMeta {
        id: SettingId::NozzleTemp,
        tab: ProcessTab::Speed,
        group: "Temperature",
        label: "Nozzle temperature",
        key: "nozzle_temperature",
    },
    // --- Support ---
    SettingMeta {
        id: SettingId::EnableSupport,
        tab: ProcessTab::Support,
        group: "Support",
        label: "Enable support",
        key: "enable_support",
    },
    SettingMeta {
        id: SettingId::SupportType,
        tab: ProcessTab::Support,
        group: "Support",
        label: "Support type",
        key: "support_type",
    },
    SettingMeta {
        id: SettingId::SupportThresholdAngle,
        tab: ProcessTab::Support,
        group: "Support",
        label: "Threshold angle",
        key: "support_threshold_angle",
    },
    SettingMeta {
        id: SettingId::SupportOnBuildPlateOnly,
        tab: ProcessTab::Support,
        group: "Support",
        label: "On build plate only",
        key: "support_on_build_plate_only",
    },
    SettingMeta {
        id: SettingId::SupportStyle,
        tab: ProcessTab::Support,
        group: "Support",
        label: "Support style / pattern",
        key: "support_base_pattern",
    },
    SettingMeta {
        id: SettingId::SupportTopZDistance,
        tab: ProcessTab::Support,
        group: "Advanced",
        label: "Top Z distance",
        key: "support_top_z_distance",
    },
    SettingMeta {
        id: SettingId::SupportBottomZDistance,
        tab: ProcessTab::Support,
        group: "Advanced",
        label: "Bottom Z distance",
        key: "support_bottom_z_distance",
    },
    SettingMeta {
        id: SettingId::SupportInterfaceLayers,
        tab: ProcessTab::Support,
        group: "Advanced",
        label: "Top interface layers",
        key: "support_interface_layers",
    },
    SettingMeta {
        id: SettingId::RaftLayers,
        tab: ProcessTab::Support,
        group: "Raft",
        label: "Raft layers",
        key: "raft_layers",
    },
    // --- Others ---
    SettingMeta {
        id: SettingId::BrimType,
        tab: ProcessTab::Others,
        group: "Bed adhesion",
        label: "Brim type",
        key: "brim_type",
    },
    SettingMeta {
        id: SettingId::BrimWidth,
        tab: ProcessTab::Others,
        group: "Bed adhesion",
        label: "Brim width",
        key: "brim_width",
    },
    SettingMeta {
        id: SettingId::SkirtLoops,
        tab: ProcessTab::Others,
        group: "Bed adhesion",
        label: "Skirt loops",
        key: "skirt_loops",
    },
    SettingMeta {
        id: SettingId::DraftShield,
        tab: ProcessTab::Others,
        group: "Bed adhesion",
        label: "Draft shield",
        key: "draft_shield",
    },
    SettingMeta {
        id: SettingId::FuzzySkin,
        tab: ProcessTab::Others,
        group: "Special mode",
        label: "Fuzzy skin",
        key: "fuzzy_skin",
    },
    SettingMeta {
        id: SettingId::FuzzySkinThickness,
        tab: ProcessTab::Others,
        group: "Special mode",
        label: "Fuzzy skin thickness",
        key: "fuzzy_skin_thickness",
    },
    SettingMeta {
        id: SettingId::FuzzySkinPointDistance,
        tab: ProcessTab::Others,
        group: "Special mode",
        label: "Fuzzy skin point distance",
        key: "fuzzy_skin_point_distance",
    },
    SettingMeta {
        id: SettingId::PrimeTowerEnable,
        tab: ProcessTab::Others,
        group: "Prime tower",
        label: "Enable prime tower",
        key: "enable_prime_tower",
    },
    SettingMeta {
        id: SettingId::PrimeTowerWidth,
        tab: ProcessTab::Others,
        group: "Prime tower",
        label: "Prime tower width",
        key: "prime_tower_width",
    },
    SettingMeta {
        id: SettingId::PrimeTowerVolume,
        tab: ProcessTab::Others,
        group: "Prime tower",
        label: "Prime volume",
        key: "filament_prime_volume",
    },
    SettingMeta {
        id: SettingId::PrintSequence,
        tab: ProcessTab::Others,
        group: "Print sequence",
        label: "Print sequence (By layer / By object)",
        key: "print_sequence",
    },
    SettingMeta {
        id: SettingId::FlushIntoInfill,
        tab: ProcessTab::Others,
        group: "Flush options",
        label: "Flush into objects' infill",
        key: "flush_into_infill",
    },
    SettingMeta {
        id: SettingId::FlushIntoObjects,
        tab: ProcessTab::Others,
        group: "Flush options",
        label: "Flush into objects",
        key: "flush_into_objects",
    },
];

/// Filter [`SETTING_CATALOG`] across all 5 tabs by label, key, group, or tab name.
pub fn search_settings(query: &str) -> Vec<&'static SettingMeta> {
    let q = query.trim().to_ascii_lowercase();
    if q.is_empty() {
        return Vec::new();
    }
    let terms: Vec<&str> = q.split_whitespace().collect();
    SETTING_CATALOG
        .iter()
        .filter(|meta| {
            let tab = process_tab_title(meta.tab).to_ascii_lowercase();
            let hay = format!(
                "{} {} {} {}",
                meta.label.to_ascii_lowercase(),
                meta.key.to_ascii_lowercase(),
                meta.group.to_ascii_lowercase(),
                tab
            );
            terms.iter().all(|t| hay.contains(t))
        })
        .collect()
}

pub fn process_tab_title(tab: ProcessTab) -> &'static str {
    match tab {
        ProcessTab::Quality => "Quality",
        ProcessTab::Strength => "Strength",
        ProcessTab::Speed => "Speed",
        ProcessTab::Support => "Support",
        ProcessTab::Others => "Others",
    }
}

/// Convert `elysian_model::LayerHeightProfile` to Wave 2 `elysian_slicer::LayerHeightProfile`.
pub fn to_slicer_profile(profile: &LayerHeightProfile) -> elysian_slicer::LayerHeightProfile {
    let knots = profile
        .knots
        .iter()
        .map(|k| elysian_slicer::LayerHeightKnot {
            z_mm: k.z_mm,
            height_mm: k.height_mm,
        })
        .collect();
    elysian_slicer::LayerHeightProfile::from_knots(knots)
}

/// Convert Wave 2 `elysian_slicer::LayerHeightProfile` back into `elysian_model::LayerHeightProfile`.
pub fn from_slicer_profile(
    profile: &elysian_slicer::LayerHeightProfile,
    adaptive_quality: f64,
    smooth_radius_mm: f64,
) -> LayerHeightProfile {
    let knots = profile
        .knots
        .iter()
        .map(|k| LayerHeightKnot {
            z_mm: k.z_mm,
            height_mm: k.height_mm,
        })
        .collect();
    LayerHeightProfile::from_knots(knots, adaptive_quality, smooth_radius_mm)
}

/// Compute an adaptive layer height profile using Wave 2 `elysian-slicer`.
pub fn compute_adaptive_profile(
    mesh: &TriangleMesh,
    settings: &SliceSettings,
    quality_speed: f64,
    smooth_radius_mm: f64,
) -> LayerHeightProfile {
    let sp = elysian_slicer::LayerHeightProfile::adaptive_for_mesh(
        mesh,
        settings,
        quality_speed,
        smooth_radius_mm,
    );
    from_slicer_profile(&sp, quality_speed, smooth_radius_mm)
}

/// Encode a 1-based filament slot index (`1..=18`) into Bambu Studio's bit-packed
/// `paint_color` hex leaf string (`1 -> "4"`, `2 -> "8"`, `3 -> "0C"`, `4 -> "1C"`, ...).
pub fn encode_bambu_paint_color(slot_1based: usize) -> String {
    match slot_1based {
        0 => String::new(),
        1 => "4".to_string(),
        2 => "8".to_string(),
        n => {
            let ext = (n - 3).min(15);
            format!("{ext:X}C")
        }
    }
}

/// Decode a Bambu Studio `paint_color` hex string (leaf or subdivided bit-tree) into a
/// 1-based filament slot index, with graceful fallback for legacy decimal strings (`"1"`/`"2"`).
pub fn decode_bambu_paint_color(raw: &str) -> Option<usize> {
    let s = raw.trim();
    if s.is_empty() || s == "0" {
        return None;
    }
    let mut nibbles: Vec<u8> = Vec::with_capacity(s.len());
    let mut all_hex = true;
    for ch in s.chars().rev() {
        if let Some(d) = ch.to_digit(16) {
            nibbles.push(d as u8);
        } else {
            all_hex = false;
            break;
        }
    }
    if all_hex && !nibbles.is_empty() {
        let mut idx = 0usize;
        if let Some(slot) = decode_bambu_paint_node(&nibbles, &mut idx) {
            return Some(slot);
        }
    }
    // Legacy decimal fallback (e.g. `"1"`, `"2"`, `"3"` written by pre-Wave 5 builds)
    s.parse::<usize>().ok().filter(|&n| n > 0)
}

fn decode_bambu_paint_node(nibbles: &[u8], idx: &mut usize) -> Option<usize> {
    let n0 = *nibbles.get(*idx)?;
    *idx += 1;
    let split = n0 & 0b11;
    let state = (n0 >> 2) & 0b11;
    if split == 0 {
        return match state {
            1 => Some(1),
            2 => Some(2),
            3 => {
                let extra = *nibbles.get(*idx)?;
                *idx += 1;
                Some(3 + usize::from(extra))
            }
            _ => None,
        };
    }
    let children = usize::from(split) + 1;
    let mut found = None;
    for _ in 0..children {
        if let Some(s) = decode_bambu_paint_node(nibbles, idx) {
            if found.is_none() {
                found = Some(s);
            }
        }
    }
    found
}

/// Extended Prepare-tab state owned by `App.prepare_ext`.
#[derive(Debug, Clone)]
pub struct PrepareExtState {
    pub history: UndoStack,
    pub active_tool: PrepareToolPanel,
    /// When `Some(slot_idx)`, the Edit Filament modal is open for that slot.
    pub filament_modal_slot: Option<usize>,
    /// Typed numeric drafts for Global Process settings (`Enter` commits).
    pub setting_drafts: HashMap<SettingId, String>,
    // Add Primitive drawer
    pub primitive_kind: PrimitiveKind,
    pub primitive_size_mm: f32,
    // Planar Cut drawer
    pub cut_z_mm: f32,
    pub cut_keep_lower: bool,
    pub cut_keep_upper: bool,
    pub cut_drop_upper_to_bed: bool,
    // Extended Paint (MMU Color + Support/Seam/Fuzzy Erase + Smart Fill + Height Range)
    pub paint_mode: ExtPaintMode,
    pub paint_smart_fill: bool,
    pub paint_color_slot: usize,
    pub color_paint_active: bool,
    pub paint_height_min_z: f32,
    pub paint_height_max_z: f32,
    paint_stroke_pushed_undo: bool,
    // Variable / Adaptive Layer Height
    pub adaptive_lh_enabled: bool,
    pub adaptive_quality: f64,
    pub adaptive_smooth_radius_mm: f64,
    // Measure tool
    pub measure_snap_vertex: bool,
    pub measure_point_a: Option<Vec3>,
    pub measure_point_b: Option<Vec3>,
    pub measure_last_snapped: bool,
    pub last_measurement: Option<Measurement>,
    /// Live GPU drag baseline: `(object_index, start_instance, local_pivot)` for
    /// zero-rebuild 60fps `scene.set_solid_transform` updates during gizmo drag.
    pub(crate) drag_start_instance: Option<(usize, Instance, Vec3)>,
    // Support style mirror
    pub support_style: SupportStyleChoice,
}

impl Default for PrepareExtState {
    fn default() -> Self {
        Self {
            history: UndoStack::default(),
            active_tool: PrepareToolPanel::None,
            filament_modal_slot: None,
            setting_drafts: HashMap::new(),
            primitive_kind: PrimitiveKind::Cube,
            primitive_size_mm: 20.0,
            cut_z_mm: 10.0,
            cut_keep_lower: true,
            cut_keep_upper: true,
            cut_drop_upper_to_bed: true,
            paint_mode: ExtPaintMode::Enforcer,
            paint_smart_fill: false,
            paint_color_slot: 0,
            color_paint_active: false,
            paint_height_min_z: 0.0,
            paint_height_max_z: 10.0,
            paint_stroke_pushed_undo: false,
            adaptive_lh_enabled: false,
            adaptive_quality: 0.5,
            adaptive_smooth_radius_mm: 2.0,
            measure_snap_vertex: true,
            measure_point_a: None,
            measure_point_b: None,
            measure_last_snapped: false,
            last_measurement: None,
            drag_start_instance: None,
            support_style: SupportStyleChoice::NormalAuto,
        }
    }
}

impl PrepareExtState {
    /// Reset transient tool & history state when a brand-new project/model is loaded.
    pub fn on_model_replaced(&mut self) {
        self.history.clear();
        self.measure_point_a = None;
        self.measure_point_b = None;
        self.last_measurement = None;
        self.color_paint_active = false;
        self.paint_stroke_pushed_undo = false;
        self.setting_drafts.clear();
    }

    pub fn is_measure_active(&self) -> bool {
        self.active_tool == PrepareToolPanel::Measure
    }

    pub fn is_support_seam_paint_active(&self) -> bool {
        self.active_tool == PrepareToolPanel::SupportSeamPaint
    }

    pub fn is_any_paint_active(&self, paint_kind_active: bool) -> bool {
        self.color_paint_active
            || paint_kind_active
            || matches!(
                self.active_tool,
                PrepareToolPanel::ColorPaint | PrepareToolPanel::SupportSeamPaint
            )
    }

    /// Return the active Wave 2 [`elysian_slicer::LayerHeightProfile`] for slicing `plate`,
    /// or `None` if variable/adaptive layer height is disabled.
    pub fn active_slicer_layer_height_profile(
        &self,
        model: Option<&Model>,
        plate: usize,
        settings: &SliceSettings,
    ) -> Option<elysian_slicer::LayerHeightProfile> {
        if let Some(m) = model {
            for idx in m.plate_object_indices(plate) {
                if let Some(profile) = m.objects.get(idx).and_then(|o| o.layer_height_profile()) {
                    return Some(to_slicer_profile(&profile));
                }
            }
            if self.adaptive_lh_enabled {
                if let Some(mesh) = m.mesh_for_plate(plate) {
                    return Some(elysian_slicer::LayerHeightProfile::adaptive_for_mesh(
                        &mesh,
                        settings,
                        self.adaptive_quality,
                        self.adaptive_smooth_radius_mm,
                    ));
                }
            }
        }
        None
    }
}

/// Messages handled by [`crate::App::handle_prepare_ext`].
#[derive(Debug, Clone)]
pub enum PrepareExtMsg {
    // History
    Undo,
    Redo,
    // Object / Volume / Plate CRUD
    AddPrimitive(PrimitiveKind),
    SetPrimitiveKind(PrimitiveKind),
    SetPrimitiveSize(f32),
    DeleteSelectedObject,
    DeleteObject(usize),
    CloneSelectedObject,
    CloneObject(usize),
    AddModifier(usize, PrimitiveKind),
    AddModifierCube,
    AddNegative(usize, PrimitiveKind),
    AddNegativeCube,
    DeleteVolume(usize, usize),
    SplitSelectedToObjects,
    SplitToObjects(usize),
    SplitToParts(usize),
    AddPlate,
    DeletePlate(usize),
    MoveObjectToPlate(usize, usize),
    AssignVolumeFilament {
        object: usize,
        volume: usize,
        filament_1based: i32,
    },
    // Printer / Filament modal
    SetBedType(String),
    OpenFilamentModal(usize),
    CloseFilamentModal,
    // Typed numeric setting drafts
    SetSettingDraft(SettingId, String),
    CommitSettingDraft(SettingId),
    // Tool drawers
    ToggleToolPanel(PrepareToolPanel),
    CloseToolPanel,
    // Planar Cut
    SetCutZ(f32),
    SetCutKeepLower(bool),
    SetCutKeepUpper(bool),
    SetCutDropUpper(bool),
    PerformCut,
    // Extended Paint
    SetExtPaintMode(ExtPaintMode),
    SetSmartFill(bool),
    SetColorPaintSlot(usize),
    ActivateColorPaint(bool),
    ClearColorPaint,
    SetPaintHeightMin(f32),
    SetPaintHeightMax(f32),
    ApplyPaintHeightRange,
    // Measure
    SetMeasureSnap(bool),
    ClearMeasure,
    // Adaptive / Variable Layer Height
    SetAdaptiveLhEnabled(bool),
    SetAdaptiveQuality(f64),
    SetAdaptiveSmoothRadius(f64),
    ComputeAdaptiveLayerHeight,
    ResetAdaptiveLayerHeight,
    // Global Process settings across all 5 tabs
    SetFloat(FloatSetting, f64),
    SetUint(UintSetting, u32),
    SetBool(BoolSetting, bool),
    SetWallGenerator(WallGenerator),
    SetScarfType(SeamScarfType),
    SetIroningType(IroningType),
    SetInfillPattern(InfillPattern),
    SetTopSurfacePattern(SurfacePattern),
    SetBottomSurfacePattern(SurfacePattern),
    SetSupportStyle(SupportStyleChoice),
    SetSupportBasePattern(SupportBasePattern),
    SetBrimType(BrimType),
    SetDraftShield(DraftShield),
    SetFuzzySkin(FuzzySkinType),
    SetPrintSequenceByObject(bool),
    JumpToTab(ProcessTab),
    // Per-object / per-volume overrides (`ModelVolume::config`)
    SetVolumeOverride {
        object: usize,
        volume: usize,
        key: String,
        value: String,
    },
    ResetVolumeOverride {
        object: usize,
        volume: usize,
        key: String,
    },
    ResetAllVolumeOverrides {
        object: usize,
        volume: usize,
    },
}

/// Apply a [`FloatSetting`] mutation directly onto [`SliceSettings`].
pub fn apply_float_setting(s: &mut SliceSettings, field: FloatSetting, value: f64) {
    match field {
        FloatSetting::LayerHeight => s.layer_height_mm = value.clamp(0.04, 0.60),
        FloatSetting::InitialLayerHeight => s.first_layer_height_mm = value.clamp(0.08, 0.60),
        FloatSetting::LineWidth => s.line_width_mm = value.clamp(0.20, 1.20),
        FloatSetting::OuterWallLineWidth => s.outer_wall_line_width_mm = value.clamp(0.0, 1.20),
        FloatSetting::InnerWallLineWidth => s.inner_wall_line_width_mm = value.clamp(0.0, 1.20),
        FloatSetting::TopSurfaceLineWidth => s.top_surface_line_width_mm = value.clamp(0.0, 1.20),
        FloatSetting::SparseInfillLineWidth => {
            s.sparse_infill_line_width_mm = value.clamp(0.0, 1.20)
        }
        FloatSetting::IroningFlowPct => s.ironing_flow = (value / 100.0).clamp(0.01, 0.60),
        FloatSetting::IroningSpeed => s.ironing_speed_mm_s = value.clamp(5.0, 200.0),
        FloatSetting::InfillWallOverlapPct => {
            s.infill_wall_overlap = (value / 100.0).clamp(0.0, 0.50)
        }
        FloatSetting::InitialLayerSpeed => s.first_layer_speed_mm_s = value.clamp(5.0, 250.0),
        FloatSetting::OuterWallSpeed => s.print_speed_mm_s = value.clamp(10.0, 500.0),
        FloatSetting::InnerWallSpeed => s.inner_wall_speed_mm_s = value.clamp(10.0, 600.0),
        FloatSetting::SparseInfillSpeed => s.infill_speed_mm_s = value.clamp(10.0, 600.0),
        FloatSetting::InternalSolidInfillSpeed => {
            s.solid_infill_speed_mm_s = value.clamp(10.0, 500.0)
        }
        FloatSetting::TopSurfaceSpeed => s.top_surface_speed_mm_s = value.clamp(10.0, 400.0),
        FloatSetting::BridgeSpeed => s.bridge_speed_mm_s = value.clamp(5.0, 200.0),
        FloatSetting::TravelSpeed => s.travel_speed_mm_s = value.clamp(50.0, 1000.0),
        FloatSetting::DefaultAcceleration => {
            s.default_acceleration_mm_s2 = value.clamp(200.0, 25000.0)
        }
        FloatSetting::OuterWallAcceleration => {
            s.outer_wall_acceleration_mm_s2 = value.clamp(0.0, 20000.0)
        }
        FloatSetting::InnerWallAcceleration => {
            s.inner_wall_acceleration_mm_s2 = value.clamp(0.0, 20000.0)
        }
        FloatSetting::SupportThresholdAngle => {
            s.support_threshold_angle_deg = value.clamp(0.0, 85.0)
        }
        FloatSetting::SupportTopZDistance => s.support_top_z_distance_mm = value.clamp(0.0, 0.80),
        FloatSetting::SupportBottomZDistance => {
            s.support_bottom_z_distance_mm = value.clamp(0.0, 0.80)
        }
        FloatSetting::BrimWidth => s.brim_width_mm = value.clamp(0.0, 25.0),
        FloatSetting::FuzzySkinThickness => s.fuzzy_skin_thickness_mm = value.clamp(0.05, 1.50),
        FloatSetting::FuzzySkinPointDistance => {
            s.fuzzy_skin_point_distance_mm = value.clamp(0.10, 2.50)
        }
        FloatSetting::PrimeTowerWidth => s.prime_tower_width_mm = value.clamp(10.0, 100.0),
        FloatSetting::PrimeTowerVolume => s.filament_prime_volume = value.clamp(5.0, 150.0),
    }
}

/// Apply a [`UintSetting`] mutation directly onto [`SliceSettings`].
pub fn apply_uint_setting(s: &mut SliceSettings, field: UintSetting, value: u32) {
    match field {
        UintSetting::TopShellLayers => s.top_shell_layers = value.min(20),
        UintSetting::BottomShellLayers => s.bottom_shell_layers = value.min(20),
        UintSetting::SupportInterfaceLayers => s.support_interface_layers = value.min(8),
        UintSetting::RaftLayers => s.raft_layers = value.min(8),
        UintSetting::SkirtLoops => s.skirt_loops = value.min(12),
    }
}

/// Apply a [`BoolSetting`] mutation directly onto [`SliceSettings`].
pub fn apply_bool_setting(s: &mut SliceSettings, field: BoolSetting, value: bool) {
    match field {
        BoolSetting::EnableArcFitting => s.enable_arc_fitting = value,
        BoolSetting::DetectThinWalls => s.detect_thin_wall = value,
        BoolSetting::EnableOverhangSpeed => s.enable_overhang_speed = value,
        BoolSetting::SupportOnBuildPlateOnly => s.support_on_build_plate_only = value,
        BoolSetting::EnablePrimeTower => s.enable_prime_tower = value,
        BoolSetting::FlushIntoInfill => s.flush_into_infill = value,
        BoolSetting::FlushIntoObjects => s.flush_into_objects = value,
    }
}

/// Write a per-volume override into `ModelVolume::config`.
pub fn set_volume_override(
    model: &mut Model,
    object: usize,
    volume: usize,
    key: &str,
    value: &str,
) -> bool {
    let Some(obj) = model.objects.get_mut(object) else {
        return false;
    };
    if obj.volumes.is_empty() {
        obj.volumes = obj.volumes_or_mesh();
    }
    let Some(vol) = obj.volumes.get_mut(volume) else {
        return false;
    };
    vol.config.insert(key.to_string(), value.to_string());
    true
}

/// Remove a single per-volume override key (reset to global).
pub fn reset_volume_override(model: &mut Model, object: usize, volume: usize, key: &str) -> bool {
    let Some(obj) = model.objects.get_mut(object) else {
        return false;
    };
    let Some(vol) = obj.volumes.get_mut(volume) else {
        return false;
    };
    vol.config.remove(key).is_some()
}

/// Clear all per-volume override keys (preserving `layer_height_profile`).
pub fn reset_all_volume_overrides(model: &mut Model, object: usize, volume: usize) -> usize {
    let Some(obj) = model.objects.get_mut(object) else {
        return 0;
    };
    let Some(vol) = obj.volumes.get_mut(volume) else {
        return 0;
    };
    let before = vol.config.len();
    vol.config
        .retain(|k, _| k == elysian_model::LAYER_HEIGHT_PROFILE_KEY);
    before.saturating_sub(vol.config.len())
}

/// Count active user overrides on a volume (excluding internal layer-height metadata).
pub fn count_volume_overrides(vol: &elysian_model::ModelVolume) -> usize {
    vol.config
        .keys()
        .filter(|k| k.as_str() != elysian_model::LAYER_HEIGHT_PROFILE_KEY)
        .count()
}

/// Flood-fill triangles connected to `seed` whose face normals stay within `max_angle_deg`.
pub fn smart_fill_triangles(mesh: &TriangleMesh, seed: usize, max_angle_deg: f32) -> Vec<usize> {
    let n_tris = mesh.indices.len();
    if seed >= n_tris {
        return Vec::new();
    }
    let cos_thresh = max_angle_deg.to_radians().cos();
    let normals: Vec<Vec3> = mesh
        .indices
        .iter()
        .map(|tri| {
            let [a, b, c] = mesh.triangle(*tri);
            (b - a).cross(c - a).normalize_or_zero()
        })
        .collect();
    let seed_n = normals[seed];
    if seed_n.length_squared() < 1e-8 {
        return vec![seed];
    }

    // Build edge-adjacency map using quantized vertices so STL soups also flood-fill cleanly.
    let q = |v: Vec3| -> (i64, i64, i64) {
        (
            (v.x * 1000.0).round() as i64,
            (v.y * 1000.0).round() as i64,
            (v.z * 1000.0).round() as i64,
        )
    };
    type QuantizedVertex = (i64, i64, i64);
    let mut edge_tris: HashMap<(QuantizedVertex, QuantizedVertex), Vec<usize>> = HashMap::new();
    for (ti, tri) in mesh.indices.iter().enumerate() {
        let [a, b, c] = mesh.triangle(*tri);
        let ks = [q(a), q(b), q(c)];
        for (u, v) in [(ks[0], ks[1]), (ks[1], ks[2]), (ks[2], ks[0])] {
            let key = if u <= v { (u, v) } else { (v, u) };
            edge_tris.entry(key).or_default().push(ti);
        }
    }

    let mut visited = vec![false; n_tris];
    let mut queue = VecDeque::new();
    visited[seed] = true;
    queue.push_back(seed);
    let mut out = Vec::new();

    while let Some(ti) = queue.pop_front() {
        out.push(ti);
        let [a, b, c] = mesh.triangle(mesh.indices[ti]);
        let ks = [q(a), q(b), q(c)];
        for (u, v) in [(ks[0], ks[1]), (ks[1], ks[2]), (ks[2], ks[0])] {
            let key = if u <= v { (u, v) } else { (v, u) };
            if let Some(neighbors) = edge_tris.get(&key) {
                for &nb in neighbors {
                    if !visited[nb] && normals[nb].dot(seed_n) >= cos_thresh {
                        visited[nb] = true;
                        queue.push_back(nb);
                    }
                }
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------
// App integration methods (handlers + views)
// ---------------------------------------------------------------------------

impl crate::App {
    /// Snapshot the current model onto `prepare_ext.history` before a mutating edit.
    pub(crate) fn push_undo_snapshot(&mut self, label: impl Into<String>) {
        self.ensure_model();
        if let Some(model) = self.model.as_deref() {
            self.prepare_ext.history.push(
                label,
                model,
                self.plate,
                self.selected_object,
                self.selected_volume,
            );
        }
    }

    pub(crate) fn refresh_object_aabbs_and_scene(&mut self) {
        if let Some(model) = self.model.as_deref() {
            self.object_aabbs = model.object_aabbs();
            if model.objects.is_empty() {
                self.selected_object = 0;
                self.selected_volume = 0;
            } else {
                self.selected_object = self.selected_object.min(model.objects.len() - 1);
                let vc = model.objects[self.selected_object].volumes.len();
                self.selected_volume = if vc == 0 {
                    0
                } else {
                    self.selected_volume.min(vc - 1)
                };
            }
            if !model.plates.is_empty() {
                self.plate = self.plate.min(model.plates.len() - 1);
            } else {
                self.plate = 0;
            }
            if let Some(mesh) = model.mesh_for_plate(self.plate) {
                self.scene.mesh = mesh;
            } else {
                self.scene.mesh = TriangleMesh::default();
            }
        }
        self.sync_scene_mesh();
    }

    /// Central update dispatcher for [`Message::PrepareExt`].
    pub(crate) fn handle_prepare_ext(&mut self, msg: PrepareExtMsg) {
        match msg {
            PrepareExtMsg::Undo => {
                self.ensure_model();
                let current = self.model.as_deref().cloned();
                if let Some(cur) = current {
                    if let Some(snap) = self.prepare_ext.history.undo(
                        &cur,
                        self.plate,
                        self.selected_object,
                        self.selected_volume,
                    ) {
                        self.status = format!("Undo: {}", snap.label);
                        self.model = Some(std::sync::Arc::new(snap.model));
                        self.plate = snap.active_plate;
                        self.selected_object = snap.selected_object;
                        self.selected_volume = snap.selected_volume;
                        self.refresh_object_aabbs_and_scene();
                    }
                }
            }
            PrepareExtMsg::Redo => {
                self.ensure_model();
                let current = self.model.as_deref().cloned();
                if let Some(cur) = current {
                    if let Some(snap) = self.prepare_ext.history.redo(
                        &cur,
                        self.plate,
                        self.selected_object,
                        self.selected_volume,
                    ) {
                        self.status = format!("Redo: {}", snap.label);
                        self.model = Some(std::sync::Arc::new(snap.model));
                        self.plate = snap.active_plate;
                        self.selected_object = snap.selected_object;
                        self.selected_volume = snap.selected_volume;
                        self.refresh_object_aabbs_and_scene();
                    }
                }
            }
            PrepareExtMsg::SetPrimitiveKind(kind) => {
                self.prepare_ext.primitive_kind = kind;
                self.prepare_ext.primitive_size_mm = kind.default_size_mm();
            }
            PrepareExtMsg::SetPrimitiveSize(size) => {
                self.prepare_ext.primitive_size_mm = size.clamp(2.0, 200.0);
            }
            PrepareExtMsg::AddPrimitive(kind) => {
                self.push_undo_snapshot(format!("Add {}", kind.label()));
                let bed = self.scene.bed.clone();
                let plate = self.plate;
                let size = self.prepare_ext.primitive_size_mm.clamp(2.0, 200.0);
                if let Some(model) = self.model_mut() {
                    let idx = model.add_primitive(plate, kind, size, &bed);
                    self.selected_object = idx;
                    self.selected_volume = 0;
                    self.status = format!("Added {} ({size:.0} mm)", kind.label());
                }
                self.refresh_object_aabbs_and_scene();
            }
            PrepareExtMsg::DeleteSelectedObject => {
                let idx = self.selected_object;
                self.handle_prepare_ext(PrepareExtMsg::DeleteObject(idx));
            }
            PrepareExtMsg::DeleteObject(idx) => {
                self.push_undo_snapshot("Delete object");
                if let Some(model) = self.model_mut() {
                    if model.delete_object(idx) {
                        self.status = "Deleted object".into();
                    }
                }
                self.refresh_object_aabbs_and_scene();
            }
            PrepareExtMsg::CloneSelectedObject => {
                let idx = self.selected_object;
                self.handle_prepare_ext(PrepareExtMsg::CloneObject(idx));
            }
            PrepareExtMsg::CloneObject(idx) => {
                self.push_undo_snapshot("Clone object");
                let bed = self.scene.bed.clone();
                let plate = self.plate;
                if let Some(model) = self.model_mut() {
                    if let Some(new_idx) = model.clone_object(plate, idx, &bed) {
                        self.selected_object = new_idx;
                        self.selected_volume = 0;
                        self.status = "Cloned object".into();
                    }
                }
                self.refresh_object_aabbs_and_scene();
            }
            PrepareExtMsg::AddModifier(obj_idx, kind) => {
                self.push_undo_snapshot("Add modifier volume");
                if let Some(model) = self.model_mut() {
                    if let Some(vi) = model.add_modifier_volume(obj_idx, kind, 12.0) {
                        self.selected_object = obj_idx;
                        self.selected_volume = vi;
                        self.status = format!("Added {} modifier", kind.label());
                    }
                }
                self.refresh_object_aabbs_and_scene();
            }
            PrepareExtMsg::AddModifierCube => {
                let idx = self.selected_object;
                self.handle_prepare_ext(PrepareExtMsg::AddModifier(idx, PrimitiveKind::Cube));
            }
            PrepareExtMsg::AddNegative(obj_idx, kind) => {
                self.push_undo_snapshot("Add negative volume");
                if let Some(model) = self.model_mut() {
                    if let Some(vi) = model.add_negative_volume(obj_idx, kind, 10.0) {
                        self.selected_object = obj_idx;
                        self.selected_volume = vi;
                        self.status = format!("Added {} negative volume", kind.label());
                    }
                }
                self.refresh_object_aabbs_and_scene();
            }
            PrepareExtMsg::AddNegativeCube => {
                let idx = self.selected_object;
                self.handle_prepare_ext(PrepareExtMsg::AddNegative(idx, PrimitiveKind::Cube));
            }
            PrepareExtMsg::DeleteVolume(obj_idx, vol_idx) => {
                self.push_undo_snapshot("Delete volume");
                if let Some(model) = self.model_mut() {
                    if model.delete_volume(obj_idx, vol_idx) {
                        self.status = "Deleted volume".into();
                    } else {
                        self.status = "Cannot delete last model part".into();
                    }
                }
                self.refresh_object_aabbs_and_scene();
            }
            PrepareExtMsg::SplitSelectedToObjects => {
                let idx = self.selected_object;
                self.handle_prepare_ext(PrepareExtMsg::SplitToObjects(idx));
            }
            PrepareExtMsg::SplitToObjects(idx) => {
                self.push_undo_snapshot("Split to objects");
                let plate = self.plate;
                if let Some(model) = self.model_mut() {
                    let ids = model.split_to_objects(plate, idx);
                    if ids.is_empty() {
                        self.status = "Object is a single connected shell".into();
                    } else {
                        self.selected_object = ids[0];
                        self.selected_volume = 0;
                        self.status = format!("Split into {} objects", ids.len());
                    }
                }
                self.refresh_object_aabbs_and_scene();
            }
            PrepareExtMsg::SplitToParts(idx) => {
                self.push_undo_snapshot("Split to parts");
                if let Some(model) = self.model_mut() {
                    let count = model.split_to_parts(idx);
                    self.status = format!("Object has {count} part(s)");
                }
                self.refresh_object_aabbs_and_scene();
            }
            PrepareExtMsg::AddPlate => {
                self.push_undo_snapshot("Add plate");
                if let Some(model) = self.model_mut() {
                    let idx = model.add_plate(None);
                    self.plate = idx;
                    self.status = format!("Added Plate {}", idx + 1);
                }
                self.refresh_object_aabbs_and_scene();
            }
            PrepareExtMsg::DeletePlate(plate_idx) => {
                self.push_undo_snapshot("Delete plate");
                let deleted_len = self
                    .model_mut()
                    .and_then(|model| model.delete_plate(plate_idx).then_some(model.plates.len()));
                if let Some(new_len) = deleted_len {
                    self.plate = self.plate.min(new_len.saturating_sub(1));
                    self.status = format!("Deleted Plate {}", plate_idx + 1);
                } else {
                    self.status = "Cannot delete the last plate".into();
                }
                self.refresh_object_aabbs_and_scene();
            }
            PrepareExtMsg::MoveObjectToPlate(obj_idx, target_plate) => {
                self.push_undo_snapshot("Move object to plate");
                if let Some(model) = self.model_mut() {
                    if model.move_object_to_plate(obj_idx, target_plate) {
                        self.status = format!("Moved object to Plate {}", target_plate + 1);
                    }
                }
                self.refresh_object_aabbs_and_scene();
            }
            PrepareExtMsg::AssignVolumeFilament {
                object,
                volume,
                filament_1based,
            } => {
                self.push_undo_snapshot("Assign filament");
                if let Some(model) = self.model_mut() {
                    if filament_1based <= 0 {
                        reset_volume_override(model, object, volume, "extruder");
                    } else {
                        set_volume_override(
                            model,
                            object,
                            volume,
                            "extruder",
                            &filament_1based.to_string(),
                        );
                    }
                    self.status = if filament_1based <= 0 {
                        "Filament reset to default".into()
                    } else {
                        format!("Assigned Filament #{filament_1based}")
                    };
                }
                self.sync_scene_mesh();
            }
            PrepareExtMsg::SetBedType(bed_type) => {
                self.settings.curr_bed_type = bed_type.clone();
                self.settings.resolve_bed_temps_from_plate();
                self.status = format!(
                    "Build plate: {bed_type} (bed {}°C)",
                    self.settings.bed_temperature_c
                );
            }
            PrepareExtMsg::OpenFilamentModal(slot) => {
                if !self.filament_slots.is_empty() {
                    let idx = slot.min(self.filament_slots.len() - 1);
                    self.active_filament = idx;
                    self.prepare_ext.filament_modal_slot = Some(idx);
                }
            }
            PrepareExtMsg::CloseFilamentModal => {
                self.prepare_ext.filament_modal_slot = None;
            }
            PrepareExtMsg::SetSettingDraft(id, draft) => {
                self.prepare_ext.setting_drafts.insert(id, draft);
            }
            PrepareExtMsg::CommitSettingDraft(id) => {
                self.commit_setting_draft(id);
            }
            PrepareExtMsg::ToggleToolPanel(panel) => {
                if self.prepare_ext.active_tool == panel {
                    self.close_all_prepare_tools();
                } else {
                    self.prepare_ext.active_tool = panel;
                    // Opening a modal/viewport tool resets any active transform gizmo cleanly.
                    if matches!(
                        panel,
                        PrepareToolPanel::Cut
                            | PrepareToolPanel::ColorPaint
                            | PrepareToolPanel::SupportSeamPaint
                            | PrepareToolPanel::Measure
                    ) {
                        self.scene.tool = PlaterTool::Orbit;
                        self.sync_gizmo();
                    }
                    if panel == PrepareToolPanel::Cut {
                        if let Some(aabb) = self.selected_world_aabb() {
                            self.prepare_ext.cut_z_mm = (aabb.min.z + aabb.max.z) * 0.5;
                        }
                    }
                    if panel == PrepareToolPanel::ColorPaint {
                        self.prepare_ext.color_paint_active = true;
                        self.paint_kind = None;
                        self.refresh_color_paint_overlay();
                    } else {
                        self.prepare_ext.color_paint_active = false;
                    }
                    if panel == PrepareToolPanel::SupportSeamPaint {
                        if self.paint_kind.is_none() {
                            self.paint_kind = Some(PaintKind::Support);
                        }
                        self.refresh_paint_overlay();
                    } else if panel != PrepareToolPanel::ColorPaint {
                        self.paint_kind = None;
                        self.refresh_paint_overlay();
                    }
                    if panel == PrepareToolPanel::Measure {
                        self.paint_kind = None;
                        self.status = "Measure: click two points on the model".into();
                    }
                    self.sync_prepare_gpu_overlays();
                }
            }
            PrepareExtMsg::CloseToolPanel => {
                self.close_all_prepare_tools();
            }
            PrepareExtMsg::SetCutZ(z) => {
                self.prepare_ext.cut_z_mm = z.max(0.1);
                self.sync_prepare_gpu_overlays();
            }
            PrepareExtMsg::SetCutKeepLower(v) => self.prepare_ext.cut_keep_lower = v,
            PrepareExtMsg::SetCutKeepUpper(v) => self.prepare_ext.cut_keep_upper = v,
            PrepareExtMsg::SetCutDropUpper(v) => self.prepare_ext.cut_drop_upper_to_bed = v,
            PrepareExtMsg::PerformCut => {
                self.push_undo_snapshot("Planar cut");
                let bed = self.scene.bed.clone();
                let plate = self.plate;
                let obj_idx = self.selected_object;
                let cut_z = self.prepare_ext.cut_z_mm;
                let keep_lo = self.prepare_ext.cut_keep_lower;
                let keep_hi = self.prepare_ext.cut_keep_upper;
                let drop_hi = self.prepare_ext.cut_drop_upper_to_bed;
                let cut_res = self.model_mut().and_then(|m| {
                    m.cut_object_at_z(plate, obj_idx, cut_z, keep_lo, keep_hi, drop_hi, &bed)
                });
                match cut_res {
                    Some(ids) => {
                        self.selected_object = ids[0];
                        self.selected_volume = 0;
                        self.status = format!("Cut at Z={cut_z:.1} mm → {} part(s)", ids.len());
                    }
                    None => {
                        self.status = format!("Cut plane Z={cut_z:.1} mm did not intersect object");
                    }
                }
                self.refresh_object_aabbs_and_scene();
            }
            PrepareExtMsg::SetExtPaintMode(mode) => {
                self.prepare_ext.paint_mode = mode;
                self.paint_blocker = mode == ExtPaintMode::Blocker;
            }
            PrepareExtMsg::SetSmartFill(v) => {
                self.prepare_ext.paint_smart_fill = v;
            }
            PrepareExtMsg::SetColorPaintSlot(slot) => {
                self.prepare_ext.paint_color_slot = slot;
                self.prepare_ext.color_paint_active = true;
                self.paint_kind = None;
                self.refresh_color_paint_overlay();
                self.sync_prepare_gpu_overlays();
            }
            PrepareExtMsg::ActivateColorPaint(on) => {
                self.prepare_ext.color_paint_active = on;
                if on {
                    self.paint_kind = None;
                    self.refresh_color_paint_overlay();
                } else {
                    self.refresh_paint_overlay();
                }
                self.sync_prepare_gpu_overlays();
            }
            PrepareExtMsg::ClearColorPaint => {
                self.push_undo_snapshot("Clear color paint");
                let idx = self.selected_object;
                if let Some(obj) = self.model_mut().and_then(|m| m.objects.get_mut(idx)) {
                    for vol in &mut obj.volumes {
                        vol.triangle_color.clear();
                    }
                }
                self.refresh_color_paint_overlay();
                self.status = "Cleared MMU color paint".into();
            }
            PrepareExtMsg::SetPaintHeightMin(z) => {
                self.prepare_ext.paint_height_min_z = z.max(0.0);
                if self.prepare_ext.paint_height_max_z < self.prepare_ext.paint_height_min_z {
                    self.prepare_ext.paint_height_max_z = self.prepare_ext.paint_height_min_z;
                }
            }
            PrepareExtMsg::SetPaintHeightMax(z) => {
                self.prepare_ext.paint_height_max_z = z.max(self.prepare_ext.paint_height_min_z);
            }
            PrepareExtMsg::ApplyPaintHeightRange => {
                self.apply_paint_height_range();
            }
            PrepareExtMsg::SetMeasureSnap(v) => {
                self.prepare_ext.measure_snap_vertex = v;
            }
            PrepareExtMsg::ClearMeasure => {
                self.prepare_ext.measure_point_a = None;
                self.prepare_ext.measure_point_b = None;
                self.prepare_ext.last_measurement = None;
                self.sync_prepare_gpu_overlays();
                self.status = "Measurement cleared".into();
            }
            PrepareExtMsg::SetAdaptiveLhEnabled(on) => {
                self.prepare_ext.adaptive_lh_enabled = on;
                if on {
                    self.compute_adaptive_lh_for_selected();
                }
            }
            PrepareExtMsg::SetAdaptiveQuality(q) => {
                self.prepare_ext.adaptive_quality = q.clamp(0.0, 1.0);
            }
            PrepareExtMsg::SetAdaptiveSmoothRadius(r) => {
                self.prepare_ext.adaptive_smooth_radius_mm = r.clamp(0.0, 10.0);
            }
            PrepareExtMsg::ComputeAdaptiveLayerHeight => {
                self.prepare_ext.adaptive_lh_enabled = true;
                self.compute_adaptive_lh_for_selected();
            }
            PrepareExtMsg::ResetAdaptiveLayerHeight => {
                self.push_undo_snapshot("Reset variable layer height");
                let idx = self.selected_object;
                if let Some(obj) = self.model_mut().and_then(|m| m.objects.get_mut(idx)) {
                    obj.set_layer_height_profile(None);
                }
                self.prepare_ext.adaptive_lh_enabled = false;
                self.status = "Variable layer height reset to uniform".into();
            }
            PrepareExtMsg::SetFloat(field, val) => {
                apply_float_setting(&mut self.settings, field, val);
                if let Some(id) = setting_id_for_float(field) {
                    self.prepare_ext.setting_drafts.remove(&id);
                }
            }
            PrepareExtMsg::SetUint(field, val) => {
                apply_uint_setting(&mut self.settings, field, val);
            }
            PrepareExtMsg::SetBool(field, val) => {
                apply_bool_setting(&mut self.settings, field, val);
            }
            PrepareExtMsg::SetWallGenerator(gen) => {
                self.settings.wall_generator = gen;
            }
            PrepareExtMsg::SetScarfType(t) => {
                self.settings.seam_slope_type = t;
            }
            PrepareExtMsg::SetIroningType(t) => {
                self.settings.ironing_type = t;
            }
            PrepareExtMsg::SetInfillPattern(p) => {
                self.settings.infill_pattern = p;
            }
            PrepareExtMsg::SetTopSurfacePattern(p) => {
                self.settings.top_surface_pattern = p;
            }
            PrepareExtMsg::SetBottomSurfacePattern(p) => {
                self.settings.bottom_surface_pattern = p;
            }
            PrepareExtMsg::SetSupportStyle(style) => {
                self.prepare_ext.support_style = style;
                style.apply(&mut self.settings);
            }
            PrepareExtMsg::SetSupportBasePattern(p) => {
                self.settings.support_base_pattern = p;
            }
            PrepareExtMsg::SetBrimType(b) => {
                self.settings.brim_type = b;
            }
            PrepareExtMsg::SetDraftShield(d) => {
                self.settings.draft_shield = d;
            }
            PrepareExtMsg::SetFuzzySkin(f) => {
                self.settings.fuzzy_skin = f;
            }
            PrepareExtMsg::SetPrintSequenceByObject(by_obj) => {
                self.by_object = by_obj;
                self.settings.print_sequence = if by_obj {
                    "by object".into()
                } else {
                    "by layer".into()
                };
            }
            PrepareExtMsg::JumpToTab(tab) => {
                self.quality_tab = tab;
                self.process_search.clear();
            }
            PrepareExtMsg::SetVolumeOverride {
                object,
                volume,
                key,
                value,
            } => {
                self.push_undo_snapshot(format!("Override {key}"));
                if let Some(model) = self.model_mut() {
                    set_volume_override(model, object, volume, &key, &value);
                    self.status = format!("Override {key} = {value}");
                }
            }
            PrepareExtMsg::ResetVolumeOverride {
                object,
                volume,
                key,
            } => {
                self.push_undo_snapshot(format!("Reset {key}"));
                if let Some(model) = self.model_mut() {
                    reset_volume_override(model, object, volume, &key);
                    self.status = format!("Reset {key} to global");
                }
            }
            PrepareExtMsg::ResetAllVolumeOverrides { object, volume } => {
                self.push_undo_snapshot("Reset all volume overrides");
                if let Some(model) = self.model_mut() {
                    let removed = reset_all_volume_overrides(model, object, volume);
                    self.status = format!("Reset {removed} override(s) to global");
                }
            }
        }
    }

    /// Sync 3D Cut plane, Measure overlay, and Paint brush/stroke modes onto `ViewportScene`.
    pub(crate) fn sync_prepare_gpu_overlays(&mut self) {
        self.scene.cut_plane_z = (self.prepare_ext.active_tool == PrepareToolPanel::Cut)
            .then_some(self.prepare_ext.cut_z_mm);
        let measure_on = self.prepare_ext.active_tool == PrepareToolPanel::Measure;
        self.scene.measure_mode = measure_on;
        self.scene.measure_overlay = if measure_on {
            self.prepare_ext.measure_point_a.map(|a| MeasureOverlay {
                point_a: a,
                point_b: self.prepare_ext.measure_point_b,
            })
        } else {
            None
        };
        let paint_on = self.prepare_ext.color_paint_active || self.paint_kind.is_some();
        self.scene.paint_stroke_mode = paint_on;
        if !paint_on {
            self.scene.paint_brush_cursor = None;
        }
    }

    /// Close any open Prepare tool drawer, paint mode, or filament modal cleanly.
    pub(crate) fn close_all_prepare_tools(&mut self) {
        self.prepare_ext.active_tool = PrepareToolPanel::None;
        self.prepare_ext.filament_modal_slot = None;
        self.prepare_ext.color_paint_active = false;
        self.prepare_ext.paint_stroke_pushed_undo = false;
        self.paint_kind = None;
        self.refresh_paint_overlay();
        self.sync_prepare_gpu_overlays();
    }

    fn commit_setting_draft(&mut self, id: SettingId) {
        let Some(raw) = self.prepare_ext.setting_drafts.remove(&id) else {
            return;
        };
        let cleaned = raw
            .trim()
            .trim_end_matches("mm/s²")
            .trim_end_matches("mm/s")
            .trim_end_matches("mm³")
            .trim_end_matches("mm")
            .trim_end_matches("°C")
            .trim_end_matches('°')
            .trim_end_matches('%')
            .trim();
        let Ok(val) = cleaned.parse::<f64>() else {
            return;
        };
        if !val.is_finite() {
            return;
        }
        match id {
            SettingId::LayerHeight => {
                apply_float_setting(&mut self.settings, FloatSetting::LayerHeight, val)
            }
            SettingId::InitialLayerHeight => {
                apply_float_setting(&mut self.settings, FloatSetting::InitialLayerHeight, val)
            }
            SettingId::LineWidth => {
                apply_float_setting(&mut self.settings, FloatSetting::LineWidth, val)
            }
            SettingId::OuterWallLineWidth => {
                apply_float_setting(&mut self.settings, FloatSetting::OuterWallLineWidth, val)
            }
            SettingId::InnerWallLineWidth => {
                apply_float_setting(&mut self.settings, FloatSetting::InnerWallLineWidth, val)
            }
            SettingId::TopSurfaceLineWidth => {
                apply_float_setting(&mut self.settings, FloatSetting::TopSurfaceLineWidth, val)
            }
            SettingId::SparseInfillLineWidth => {
                apply_float_setting(&mut self.settings, FloatSetting::SparseInfillLineWidth, val)
            }
            SettingId::IroningFlow => {
                apply_float_setting(&mut self.settings, FloatSetting::IroningFlowPct, val)
            }
            SettingId::IroningSpeed => {
                apply_float_setting(&mut self.settings, FloatSetting::IroningSpeed, val)
            }
            SettingId::SparseInfillDensity => {
                let frac = if val > 1.0 { val / 100.0 } else { val };
                self.settings.infill_density = frac.clamp(0.0, 1.0);
            }
            SettingId::InfillWallOverlap => {
                apply_float_setting(&mut self.settings, FloatSetting::InfillWallOverlapPct, val)
            }
            SettingId::InitialLayerSpeed => {
                apply_float_setting(&mut self.settings, FloatSetting::InitialLayerSpeed, val)
            }
            SettingId::OuterWallSpeed => {
                apply_float_setting(&mut self.settings, FloatSetting::OuterWallSpeed, val)
            }
            SettingId::InnerWallSpeed => {
                apply_float_setting(&mut self.settings, FloatSetting::InnerWallSpeed, val)
            }
            SettingId::SparseInfillSpeed => {
                apply_float_setting(&mut self.settings, FloatSetting::SparseInfillSpeed, val)
            }
            SettingId::InternalSolidInfillSpeed => apply_float_setting(
                &mut self.settings,
                FloatSetting::InternalSolidInfillSpeed,
                val,
            ),
            SettingId::TopSurfaceSpeed => {
                apply_float_setting(&mut self.settings, FloatSetting::TopSurfaceSpeed, val)
            }
            SettingId::BridgeSpeed => {
                apply_float_setting(&mut self.settings, FloatSetting::BridgeSpeed, val)
            }
            SettingId::TravelSpeed => {
                apply_float_setting(&mut self.settings, FloatSetting::TravelSpeed, val)
            }
            SettingId::DefaultAcceleration => {
                apply_float_setting(&mut self.settings, FloatSetting::DefaultAcceleration, val)
            }
            SettingId::OuterWallAcceleration => {
                apply_float_setting(&mut self.settings, FloatSetting::OuterWallAcceleration, val)
            }
            SettingId::InnerWallAcceleration => {
                apply_float_setting(&mut self.settings, FloatSetting::InnerWallAcceleration, val)
            }
            SettingId::NozzleTemp => {
                self.settings.temperature_c = val.round().clamp(150.0, 350.0) as u16;
            }
            SettingId::SupportThresholdAngle => {
                apply_float_setting(&mut self.settings, FloatSetting::SupportThresholdAngle, val)
            }
            SettingId::SupportTopZDistance => {
                apply_float_setting(&mut self.settings, FloatSetting::SupportTopZDistance, val)
            }
            SettingId::SupportBottomZDistance => apply_float_setting(
                &mut self.settings,
                FloatSetting::SupportBottomZDistance,
                val,
            ),
            SettingId::BrimWidth => {
                apply_float_setting(&mut self.settings, FloatSetting::BrimWidth, val)
            }
            SettingId::FuzzySkinThickness => {
                apply_float_setting(&mut self.settings, FloatSetting::FuzzySkinThickness, val)
            }
            SettingId::FuzzySkinPointDistance => apply_float_setting(
                &mut self.settings,
                FloatSetting::FuzzySkinPointDistance,
                val,
            ),
            SettingId::PrimeTowerWidth => {
                apply_float_setting(&mut self.settings, FloatSetting::PrimeTowerWidth, val)
            }
            SettingId::PrimeTowerVolume => {
                apply_float_setting(&mut self.settings, FloatSetting::PrimeTowerVolume, val)
            }
            _ => {}
        }
    }

    fn compute_adaptive_lh_for_selected(&mut self) {
        self.ensure_model();
        self.push_undo_snapshot("Compute adaptive layer height");
        let idx = self.selected_object;
        let quality = self.prepare_ext.adaptive_quality;
        let radius = self.prepare_ext.adaptive_smooth_radius_mm;
        let settings = self.settings.clone();
        let profile = self.model.as_deref().and_then(|m| {
            let obj = m.objects.get(idx)?;
            let inst = obj.instances.first().copied().unwrap_or_default();
            let world = inst.apply_to_mesh(&obj.printable_mesh());
            Some(compute_adaptive_profile(&world, &settings, quality, radius))
        });
        if let Some(p) = profile {
            let summary = p.summary_label();
            if let Some(obj) = self.model_mut().and_then(|m| m.objects.get_mut(idx)) {
                obj.set_layer_height_profile(Some(&p));
            }
            self.status = format!("Adaptive LH: {summary}");
        }
    }

    /// Viewport click handler for the Measure tool.
    pub(crate) fn measure_pick(&mut self, ndc_x: f32, ndc_y: f32, aspect: f32) {
        self.ensure_model();
        let (origin, dir) = self.scene.camera.ray_from_ndc(ndc_x, ndc_y, aspect);
        let snap = if self.prepare_ext.measure_snap_vertex {
            2.5
        } else {
            0.0
        };
        let picked = ray_pick_point(&self.scene.mesh, origin, dir, snap).or_else(|| {
            self.scene
                .camera
                .hit_z0(ndc_x, ndc_y, aspect)
                .map(|p| (p, false))
        });
        let Some((pt, snapped)) = picked else {
            self.status = "Measure: no surface under cursor".into();
            return;
        };
        self.prepare_ext.measure_last_snapped = snapped;
        if self.prepare_ext.measure_point_a.is_none() || self.prepare_ext.measure_point_b.is_some()
        {
            self.prepare_ext.measure_point_a = Some(pt);
            self.prepare_ext.measure_point_b = None;
            self.prepare_ext.last_measurement = None;
            self.status = format!(
                "Measure A = ({:.2}, {:.2}, {:.2}){}",
                pt.x,
                pt.y,
                pt.z,
                if snapped { " [vertex]" } else { "" }
            );
        } else if let Some(a) = self.prepare_ext.measure_point_a {
            self.prepare_ext.measure_point_b = Some(pt);
            let m = Measurement::between(a, pt);
            self.status = m.summary();
            self.prepare_ext.last_measurement = Some(m);
        }
        self.sync_prepare_gpu_overlays();
    }

    /// Reset continuous paint-stroke undo latch (call at pointer press or release).
    pub(crate) fn ext_paint_stroke_begin(&mut self) {
        self.prepare_ext.paint_stroke_pushed_undo = false;
    }

    /// Continuous brush stroke point during pointer drag in paint mode.
    pub(crate) fn ext_paint_stroke(&mut self, ndc_x: f32, ndc_y: f32, aspect: f32) -> bool {
        let push_undo = !self.prepare_ext.paint_stroke_pushed_undo;
        let handled = self.ext_paint_pick_inner(ndc_x, ndc_y, aspect, push_undo);
        if handled && push_undo {
            self.prepare_ext.paint_stroke_pushed_undo = true;
        }
        handled
    }

    /// Extended viewport click handler for MMU Color Paint, Erase mode, and Smart Fill.
    pub(crate) fn ext_paint_pick(&mut self, ndc_x: f32, ndc_y: f32, aspect: f32) -> bool {
        self.ext_paint_pick_inner(ndc_x, ndc_y, aspect, true)
    }

    fn ext_paint_pick_inner(
        &mut self,
        ndc_x: f32,
        ndc_y: f32,
        aspect: f32,
        push_undo: bool,
    ) -> bool {
        let color_mode = self.prepare_ext.color_paint_active;
        let support_active = self.paint_kind.is_some();
        if !color_mode && !support_active {
            return false;
        }
        let (origin, dir) = self.scene.camera.ray_from_ndc(ndc_x, ndc_y, aspect);
        let Some(hit) = self.scene.pick_triangle(origin, dir) else {
            self.status = "no triangle under cursor".into();
            return true;
        };
        self.ensure_model();
        let tris = if self.prepare_ext.paint_smart_fill {
            smart_fill_triangles(&self.scene.mesh, hit, 35.0)
        } else if self.brush_mm > 0.51 {
            let [a, b, c] = self.scene.mesh.triangle(self.scene.mesh.indices[hit]);
            let centroid = (a + b + c) / 3.0;
            let mut near = self.scene.triangles_near(centroid, self.brush_mm);
            if !near.contains(&hit) {
                near.push(hit);
            }
            near
        } else {
            vec![hit]
        };

        if color_mode {
            if push_undo {
                self.push_undo_snapshot("Color paint");
            }
            let erase = self.prepare_ext.paint_mode == ExtPaintMode::Erase;
            let tag = if erase {
                String::new()
            } else {
                encode_bambu_paint_color(self.prepare_ext.paint_color_slot + 1)
            };
            let mut painted = 0usize;
            for tri in tris {
                if self.paint_color_one(tri, &tag) {
                    painted += 1;
                }
            }
            self.refresh_color_paint_overlay();
            self.status = if erase {
                format!("Erased color on {painted} triangle(s)")
            } else {
                format!(
                    "Color-painted Filament #{} on {painted} triangle(s)",
                    self.prepare_ext.paint_color_slot + 1
                )
            };
            return true;
        }

        if let Some(kind) = self.paint_kind {
            if push_undo {
                self.push_undo_snapshot("Paint stroke");
            }
            let paint = match self.prepare_ext.paint_mode {
                ExtPaintMode::Enforcer => TrianglePaint::Enforcer,
                ExtPaintMode::Blocker => TrianglePaint::Blocker,
                ExtPaintMode::Erase => TrianglePaint::None,
            };
            let mut painted = 0usize;
            for tri in tris {
                if self.paint_kind_on_plate(kind, tri, paint) {
                    painted += 1;
                }
            }
            self.refresh_paint_overlay();
            self.status = format!(
                "Painted {kind:?} ({:?}) ×{painted}",
                self.prepare_ext.paint_mode
            );
            return true;
        }
        false
    }

    fn paint_kind_on_plate(&mut self, kind: PaintKind, tri: usize, paint: TrianglePaint) -> bool {
        let plate = self.plate;
        let Some(model) = self.model_mut() else {
            return false;
        };
        let plate_objs = model.plate_object_indices(plate);
        let mut remaining = tri;
        for oi in plate_objs {
            let Some(obj) = model.objects.get_mut(oi) else {
                continue;
            };
            if obj.volumes.is_empty() {
                obj.volumes = obj.volumes_or_mesh();
            }
            if obj.volumes.iter().all(|v| v.hidden) {
                continue;
            }
            let obj_tris: usize = obj
                .volumes
                .iter()
                .filter(|v| !v.hidden && v.volume_type.is_model_part())
                .map(|v| v.mesh.indices.len())
                .sum();
            let inst_count = obj.instances.len().max(1);
            let total = obj_tris.saturating_mul(inst_count);
            if remaining >= total {
                remaining -= total;
                continue;
            }
            if obj_tris == 0 {
                continue;
            }
            let mut local = remaining % obj_tris;
            for vol in &mut obj.volumes {
                if vol.hidden || !vol.volume_type.is_model_part() {
                    continue;
                }
                let n = vol.mesh.indices.len();
                if local >= n {
                    local -= n;
                    continue;
                }
                let target = match kind {
                    PaintKind::Support => &mut vol.triangle_support,
                    PaintKind::Seam => &mut vol.triangle_seam,
                    PaintKind::Fuzzy => &mut vol.triangle_fuzzy_skin,
                };
                if target.len() < n {
                    *target = vec![TrianglePaint::None; n];
                }
                target[local] = paint;
                return true;
            }
        }
        false
    }

    fn paint_color_one(&mut self, tri: usize, tag: &str) -> bool {
        let plate = self.plate;
        let Some(model) = self.model_mut() else {
            return false;
        };
        let plate_objs = model.plate_object_indices(plate);
        let mut remaining = tri;
        for oi in plate_objs {
            let Some(obj) = model.objects.get_mut(oi) else {
                continue;
            };
            if obj.volumes.is_empty() {
                obj.volumes = obj.volumes_or_mesh();
            }
            if obj.volumes.iter().all(|v| v.hidden) {
                continue;
            }
            let obj_tris: usize = obj
                .volumes
                .iter()
                .filter(|v| !v.hidden && v.volume_type.is_model_part())
                .map(|v| v.mesh.indices.len())
                .sum();
            let inst_count = obj.instances.len().max(1);
            let total = obj_tris.saturating_mul(inst_count);
            if remaining >= total {
                remaining -= total;
                continue;
            }
            if obj_tris == 0 {
                continue;
            }
            let mut local = remaining % obj_tris;
            for vol in &mut obj.volumes {
                if vol.hidden || !vol.volume_type.is_model_part() {
                    continue;
                }
                let n = vol.mesh.indices.len();
                if local >= n {
                    local -= n;
                    continue;
                }
                if vol.triangle_color.len() < n {
                    vol.triangle_color = vec![String::new(); n];
                }
                vol.triangle_color[local] = tag.to_string();
                return true;
            }
        }
        false
    }

    fn apply_paint_height_range(&mut self) {
        self.ensure_model();
        let min_z = self.prepare_ext.paint_height_min_z;
        let max_z = self.prepare_ext.paint_height_max_z;
        let color_mode = self.prepare_ext.color_paint_active;
        let kind = self.paint_kind;
        if !color_mode && kind.is_none() {
            self.status = "Select a paint tool first".into();
            return;
        }
        self.push_undo_snapshot("Height-range paint");
        let idx = self.selected_object;
        let mode = self.prepare_ext.paint_mode;
        let color_tag = if mode == ExtPaintMode::Erase {
            String::new()
        } else {
            encode_bambu_paint_color(self.prepare_ext.paint_color_slot + 1)
        };
        let paint_val = match mode {
            ExtPaintMode::Enforcer => TrianglePaint::Enforcer,
            ExtPaintMode::Blocker => TrianglePaint::Blocker,
            ExtPaintMode::Erase => TrianglePaint::None,
        };
        let mut count = 0usize;
        if let Some(obj) = self.model_mut().and_then(|m| m.objects.get_mut(idx)) {
            if obj.volumes.is_empty() {
                obj.volumes = obj.volumes_or_mesh();
            }
            let inst = obj.instances.first().copied().unwrap_or_default();
            for vol in &mut obj.volumes {
                if vol.hidden || !vol.volume_type.is_model_part() {
                    continue;
                }
                let world = inst.apply_to_mesh(&vol.mesh);
                let n = world.indices.len();
                for ti in 0..n {
                    let [a, b, c] = world.triangle(world.indices[ti]);
                    let cz = (a.z + b.z + c.z) / 3.0;
                    if cz < min_z || cz > max_z {
                        continue;
                    }
                    count += 1;
                    if color_mode {
                        if vol.triangle_color.len() < n {
                            vol.triangle_color = vec![String::new(); n];
                        }
                        vol.triangle_color[ti] = color_tag.clone();
                    } else if let Some(k) = kind {
                        let target = match k {
                            PaintKind::Support => &mut vol.triangle_support,
                            PaintKind::Seam => &mut vol.triangle_seam,
                            PaintKind::Fuzzy => &mut vol.triangle_fuzzy_skin,
                        };
                        if target.len() < n {
                            *target = vec![TrianglePaint::None; n];
                        }
                        target[ti] = paint_val;
                    }
                }
            }
        }
        if color_mode {
            self.refresh_color_paint_overlay();
        } else {
            self.refresh_paint_overlay();
        }
        self.status = format!("Height-range Z [{min_z:.1}..{max_z:.1} mm]: painted {count} tri(s)");
    }

    pub(crate) fn refresh_color_paint_overlay(&mut self) {
        self.sync_keep_solid();
        let mut overlay = Vec::new();
        let Some(model) = &self.model else {
            self.scene.paint_overlay = overlay;
            return;
        };
        let mut offset = 0usize;
        for oi in model.plate_object_indices(self.plate) {
            let Some(obj) = model.objects.get(oi) else {
                continue;
            };
            if !obj.volumes.is_empty() && obj.volumes.iter().all(|v| v.hidden) {
                continue;
            }
            let inst_count = obj.instances.len().max(1);
            for _ in 0..inst_count {
                if obj.volumes.is_empty() {
                    offset += obj.mesh.indices.len();
                    continue;
                }
                for vol in &obj.volumes {
                    if vol.hidden || !vol.volume_type.is_model_part() {
                        continue;
                    }
                    let n = vol.mesh.indices.len();
                    for (i, hex) in vol.triangle_color.iter().enumerate().take(n) {
                        let Some(slot_1based) = decode_bambu_paint_color(hex) else {
                            continue;
                        };
                        let colour_str = self
                            .filament_slots
                            .get(slot_1based.saturating_sub(1))
                            .map(|s| s.colour.as_str())
                            .unwrap_or("#00AE42FF");
                        let rgb = parse_hex_rgb_f32(colour_str);
                        overlay.push((offset + i, rgb));
                    }
                    offset += n;
                }
            }
        }
        self.scene.paint_overlay = overlay;
        self.sync_keep_solid();
    }

    // -----------------------------------------------------------------------
    // Global 5-Tab Process Settings + Real Search Views (for sidebar.rs)
    // -----------------------------------------------------------------------

    /// Render the full Global Process body (either live Search results or the active tab).
    pub(crate) fn process_global_body(&self) -> Element<'_, Message> {
        if !self.process_search.trim().is_empty() {
            return self.process_search_results();
        }
        match self.quality_tab {
            ProcessTab::Quality => self.ext_quality_tab(),
            ProcessTab::Strength => self.ext_strength_tab(),
            ProcessTab::Speed => self.ext_speed_tab(),
            ProcessTab::Support => self.ext_support_tab(),
            ProcessTab::Others => self.ext_others_tab(),
        }
    }

    fn process_search_results(&self) -> Element<'_, Message> {
        let tok = theme::tokens();
        let hits = search_settings(&self.process_search);
        if hits.is_empty() {
            return column![text(format!(
                "No settings matching \"{}\"",
                self.process_search.trim()
            ))
            .size(12)
            .color(tok.text_muted),]
            .spacing(4)
            .into();
        }
        let mut col = column![text(format!("{} setting(s) found", hits.len()))
            .size(11)
            .color(tok.accent),]
        .spacing(6);

        let mut last_header: Option<(ProcessTab, &str)> = None;
        for meta in hits {
            let hdr = (meta.tab, meta.group);
            if last_header != Some(hdr) {
                last_header = Some(hdr);
                let tab = meta.tab;
                col = col.push(
                    container(
                        row![
                            text(format!("{} › {}", process_tab_title(tab), meta.group))
                                .size(11)
                                .color(tok.warn),
                            Space::new().width(Fill),
                            button(text("Open").size(10).color(tok.text_muted))
                                .padding([1, 5])
                                .style(|_, st| theme::quiet(st))
                                .on_press(Message::PrepareExt(PrepareExtMsg::JumpToTab(tab))),
                        ]
                        .align_y(Alignment::Center),
                    )
                    .padding([3, 6])
                    .width(Fill)
                    .style(|_| theme::chip()),
                );
            }
            col = col.push(self.render_setting_widget(meta.id));
        }
        col.into()
    }

    fn setting_draft_or(&self, id: SettingId, fallback: String) -> String {
        self.prepare_ext
            .setting_drafts
            .get(&id)
            .cloned()
            .unwrap_or(fallback)
    }

    fn render_setting_widget(&self, id: SettingId) -> Element<'_, Message> {
        let s = &self.settings;
        match id {
            SettingId::LayerHeight => float_slider_with_input(
                "Layer height",
                id,
                self.setting_draft_or(id, format!("{:.2}", s.layer_height_mm)),
                "mm",
                0.04..=0.40,
                0.02,
                s.layer_height_mm,
                Message::LayerHeight,
            ),
            SettingId::InitialLayerHeight => float_slider_with_input(
                "Initial layer height",
                id,
                self.setting_draft_or(id, format!("{:.2}", s.first_layer_height_mm)),
                "mm",
                0.08..=0.40,
                0.02,
                s.first_layer_height_mm,
                Message::FirstLayerHeight,
            ),
            SettingId::LineWidth => float_slider_with_input(
                "Default line width",
                id,
                self.setting_draft_or(id, format!("{:.2}", s.line_width_mm)),
                "mm",
                0.20..=1.00,
                0.02,
                s.line_width_mm,
                |v| Message::PrepareExt(PrepareExtMsg::SetFloat(FloatSetting::LineWidth, v)),
            ),
            SettingId::OuterWallLineWidth => float_slider_with_input(
                "Outer wall width",
                id,
                self.setting_draft_or(
                    id,
                    if s.outer_wall_line_width_mm <= 0.001 {
                        format!("{:.2}", s.line_width_mm)
                    } else {
                        format!("{:.2}", s.outer_wall_line_width_mm)
                    },
                ),
                "mm",
                0.0..=1.00,
                0.02,
                s.outer_wall_line_width_mm,
                |v| {
                    Message::PrepareExt(PrepareExtMsg::SetFloat(
                        FloatSetting::OuterWallLineWidth,
                        v,
                    ))
                },
            ),
            SettingId::InnerWallLineWidth => float_slider_with_input(
                "Inner wall width",
                id,
                self.setting_draft_or(
                    id,
                    if s.inner_wall_line_width_mm <= 0.001 {
                        format!("{:.2}", s.line_width_mm)
                    } else {
                        format!("{:.2}", s.inner_wall_line_width_mm)
                    },
                ),
                "mm",
                0.0..=1.00,
                0.02,
                s.inner_wall_line_width_mm,
                |v| {
                    Message::PrepareExt(PrepareExtMsg::SetFloat(
                        FloatSetting::InnerWallLineWidth,
                        v,
                    ))
                },
            ),
            SettingId::TopSurfaceLineWidth => float_slider_with_input(
                "Top surface width",
                id,
                self.setting_draft_or(
                    id,
                    if s.top_surface_line_width_mm <= 0.001 {
                        format!("{:.2}", s.line_width_mm)
                    } else {
                        format!("{:.2}", s.top_surface_line_width_mm)
                    },
                ),
                "mm",
                0.0..=1.00,
                0.02,
                s.top_surface_line_width_mm,
                |v| {
                    Message::PrepareExt(PrepareExtMsg::SetFloat(
                        FloatSetting::TopSurfaceLineWidth,
                        v,
                    ))
                },
            ),
            SettingId::SparseInfillLineWidth => float_slider_with_input(
                "Sparse infill width",
                id,
                self.setting_draft_or(
                    id,
                    if s.sparse_infill_line_width_mm <= 0.001 {
                        format!("{:.2}", s.line_width_mm)
                    } else {
                        format!("{:.2}", s.sparse_infill_line_width_mm)
                    },
                ),
                "mm",
                0.0..=1.00,
                0.02,
                s.sparse_infill_line_width_mm,
                |v| {
                    Message::PrepareExt(PrepareExtMsg::SetFloat(
                        FloatSetting::SparseInfillLineWidth,
                        v,
                    ))
                },
            ),
            SettingId::WallGenerator => {
                let opts = vec![
                    Choice(
                        WallGenerator::Classic,
                        wall_generator_label(WallGenerator::Classic),
                    ),
                    Choice(
                        WallGenerator::Arachne,
                        wall_generator_label(WallGenerator::Arachne),
                    ),
                ];
                labeled_pick(
                    "Wall generator",
                    opts,
                    Choice(s.wall_generator, wall_generator_label(s.wall_generator)),
                    |c| Message::PrepareExt(PrepareExtMsg::SetWallGenerator(c.0)),
                )
            }
            SettingId::SeamPosition => {
                let opts = vec![
                    Choice(SeamPosition::Aligned, "Aligned"),
                    Choice(SeamPosition::Rear, "Back / Rear"),
                    Choice(SeamPosition::Nearest, "Nearest"),
                    Choice(SeamPosition::Random, "Random"),
                ];
                let sel = opts
                    .iter()
                    .copied()
                    .find(|c| c.0 == s.seam)
                    .unwrap_or(opts[0]);
                labeled_pick("Seam position", opts, sel, |c| Message::Seam(c.0))
            }
            SettingId::ScarfSeam => {
                let opts = vec![
                    Choice(SeamScarfType::None, scarf_type_label(SeamScarfType::None)),
                    Choice(
                        SeamScarfType::External,
                        scarf_type_label(SeamScarfType::External),
                    ),
                    Choice(SeamScarfType::All, scarf_type_label(SeamScarfType::All)),
                ];
                column![
                    checkbox(s.seam_slope_type.is_enabled())
                        .label("Enable scarf seam")
                        .on_toggle(|on| {
                            Message::PrepareExt(PrepareExtMsg::SetScarfType(if on {
                                SeamScarfType::External
                            } else {
                                SeamScarfType::None
                            }))
                        })
                        .style(theme::tick),
                    labeled_pick(
                        "Scarf seam type",
                        opts,
                        Choice(s.seam_slope_type, scarf_type_label(s.seam_slope_type)),
                        |c| Message::PrepareExt(PrepareExtMsg::SetScarfType(c.0)),
                    ),
                ]
                .spacing(4)
                .into()
            }
            SettingId::IroningType => {
                let opts = vec![
                    Choice(
                        IroningType::NoIroning,
                        ironing_type_label(IroningType::NoIroning),
                    ),
                    Choice(
                        IroningType::TopSurfaces,
                        ironing_type_label(IroningType::TopSurfaces),
                    ),
                    Choice(
                        IroningType::TopmostOnly,
                        ironing_type_label(IroningType::TopmostOnly),
                    ),
                    Choice(
                        IroningType::AllSolid,
                        ironing_type_label(IroningType::AllSolid),
                    ),
                ];
                labeled_pick(
                    "Ironing type",
                    opts,
                    Choice(s.ironing_type, ironing_type_label(s.ironing_type)),
                    |c| Message::PrepareExt(PrepareExtMsg::SetIroningType(c.0)),
                )
            }
            SettingId::IroningFlow => float_slider(
                "Ironing flow",
                format!("{:.0}%", s.ironing_flow * 100.0),
                5.0..=40.0,
                1.0,
                s.ironing_flow * 100.0,
                |v| Message::PrepareExt(PrepareExtMsg::SetFloat(FloatSetting::IroningFlowPct, v)),
            ),
            SettingId::IroningSpeed => float_slider(
                "Ironing speed",
                format!("{:.0} mm/s", s.ironing_speed_mm_s),
                10.0..=150.0,
                5.0,
                s.ironing_speed_mm_s,
                |v| Message::PrepareExt(PrepareExtMsg::SetFloat(FloatSetting::IroningSpeed, v)),
            ),
            SettingId::ArcFitting => checkbox(s.enable_arc_fitting)
                .label("Arc fitting (G2/G3)")
                .on_toggle(|v| {
                    Message::PrepareExt(PrepareExtMsg::SetBool(BoolSetting::EnableArcFitting, v))
                })
                .style(theme::tick)
                .into(),
            SettingId::AdaptiveLayerHeight => self.adaptive_lh_controls(),
            SettingId::WallLoops => {
                uint_stepper("Wall loops", s.wall_loops, 1, 12, Message::WallLoops)
            }
            SettingId::TopShellLayers => {
                uint_stepper("Top shell layers", s.top_shell_layers, 0, 20, |v| {
                    Message::PrepareExt(PrepareExtMsg::SetUint(UintSetting::TopShellLayers, v))
                })
            }
            SettingId::TopSurfacePattern => {
                let opts = surface_pattern_choices();
                labeled_pick(
                    "Top surface pattern",
                    opts,
                    Choice(
                        s.top_surface_pattern,
                        surface_pattern_label(s.top_surface_pattern),
                    ),
                    |c| Message::PrepareExt(PrepareExtMsg::SetTopSurfacePattern(c.0)),
                )
            }
            SettingId::BottomShellLayers => {
                uint_stepper("Bottom shell layers", s.bottom_shell_layers, 0, 20, |v| {
                    Message::PrepareExt(PrepareExtMsg::SetUint(UintSetting::BottomShellLayers, v))
                })
            }
            SettingId::BottomSurfacePattern => {
                let opts = surface_pattern_choices();
                labeled_pick(
                    "Bottom surface pattern",
                    opts,
                    Choice(
                        s.bottom_surface_pattern,
                        surface_pattern_label(s.bottom_surface_pattern),
                    ),
                    |c| Message::PrepareExt(PrepareExtMsg::SetBottomSurfacePattern(c.0)),
                )
            }
            SettingId::SparseInfillDensity => float_slider_with_input(
                "Sparse infill density",
                id,
                self.setting_draft_or(id, format!("{:.0}", s.infill_density * 100.0)),
                "%",
                0.0..=1.0,
                0.01,
                s.infill_density,
                Message::Infill,
            ),
            SettingId::SparseInfillPattern => {
                let opts: Vec<_> = ALL_INFILL_PATTERNS
                    .iter()
                    .copied()
                    .map(|p| Choice(p, infill_pattern_label(p)))
                    .collect();
                labeled_pick(
                    "Sparse infill pattern",
                    opts,
                    Choice(s.infill_pattern, infill_pattern_label(s.infill_pattern)),
                    |c| Message::PrepareExt(PrepareExtMsg::SetInfillPattern(c.0)),
                )
            }
            SettingId::InfillWallOverlap => float_slider(
                "Infill/wall overlap",
                format!("{:.0}%", s.infill_wall_overlap * 100.0),
                0.0..=50.0,
                1.0,
                s.infill_wall_overlap * 100.0,
                |v| {
                    Message::PrepareExt(PrepareExtMsg::SetFloat(
                        FloatSetting::InfillWallOverlapPct,
                        v,
                    ))
                },
            ),
            SettingId::DetectThinWalls => checkbox(s.detect_thin_wall)
                .label("Detect thin walls")
                .on_toggle(|v| {
                    Message::PrepareExt(PrepareExtMsg::SetBool(BoolSetting::DetectThinWalls, v))
                })
                .style(theme::tick)
                .into(),
            SettingId::InitialLayerSpeed => float_slider(
                "Initial layer speed",
                format!("{:.0} mm/s", s.first_layer_speed_mm_s),
                10.0..=200.0,
                5.0,
                s.first_layer_speed_mm_s,
                |v| {
                    Message::PrepareExt(PrepareExtMsg::SetFloat(FloatSetting::InitialLayerSpeed, v))
                },
            ),
            SettingId::OuterWallSpeed => float_slider_with_input(
                "Outer wall speed",
                id,
                self.setting_draft_or(id, format!("{:.0}", s.print_speed_mm_s)),
                "mm/s",
                10.0..=400.0,
                5.0,
                s.print_speed_mm_s,
                |v| Message::PrepareExt(PrepareExtMsg::SetFloat(FloatSetting::OuterWallSpeed, v)),
            ),
            SettingId::InnerWallSpeed => float_slider_with_input(
                "Inner wall speed",
                id,
                self.setting_draft_or(id, format!("{:.0}", s.inner_wall_speed_mm_s)),
                "mm/s",
                10.0..=500.0,
                5.0,
                s.inner_wall_speed_mm_s,
                |v| Message::PrepareExt(PrepareExtMsg::SetFloat(FloatSetting::InnerWallSpeed, v)),
            ),
            SettingId::SparseInfillSpeed => float_slider_with_input(
                "Sparse infill speed",
                id,
                self.setting_draft_or(id, format!("{:.0}", s.infill_speed_mm_s)),
                "mm/s",
                10.0..=600.0,
                10.0,
                s.infill_speed_mm_s,
                |v| {
                    Message::PrepareExt(PrepareExtMsg::SetFloat(FloatSetting::SparseInfillSpeed, v))
                },
            ),
            SettingId::InternalSolidInfillSpeed => float_slider(
                "Internal solid infill",
                format!("{:.0} mm/s", s.solid_infill_speed_mm_s),
                10.0..=500.0,
                10.0,
                s.solid_infill_speed_mm_s,
                |v| {
                    Message::PrepareExt(PrepareExtMsg::SetFloat(
                        FloatSetting::InternalSolidInfillSpeed,
                        v,
                    ))
                },
            ),
            SettingId::TopSurfaceSpeed => float_slider(
                "Top surface speed",
                format!("{:.0} mm/s", s.top_surface_speed_mm_s),
                10.0..=400.0,
                5.0,
                s.top_surface_speed_mm_s,
                |v| Message::PrepareExt(PrepareExtMsg::SetFloat(FloatSetting::TopSurfaceSpeed, v)),
            ),
            SettingId::OverhangSlowdown => checkbox(s.enable_overhang_speed)
                .label("Slow down for overhangs")
                .on_toggle(|v| {
                    Message::PrepareExt(PrepareExtMsg::SetBool(BoolSetting::EnableOverhangSpeed, v))
                })
                .style(theme::tick)
                .into(),
            SettingId::BridgeSpeed => float_slider(
                "Bridge speed",
                format!("{:.0} mm/s", s.bridge_speed_mm_s),
                5.0..=150.0,
                5.0,
                s.bridge_speed_mm_s,
                |v| Message::PrepareExt(PrepareExtMsg::SetFloat(FloatSetting::BridgeSpeed, v)),
            ),
            SettingId::TravelSpeed => float_slider_with_input(
                "Travel speed",
                id,
                self.setting_draft_or(id, format!("{:.0}", s.travel_speed_mm_s)),
                "mm/s",
                50.0..=1000.0,
                10.0,
                s.travel_speed_mm_s,
                |v| Message::PrepareExt(PrepareExtMsg::SetFloat(FloatSetting::TravelSpeed, v)),
            ),
            SettingId::DefaultAcceleration => float_slider_with_input(
                "Normal printing accel",
                id,
                self.setting_draft_or(id, format!("{:.0}", s.default_acceleration_mm_s2)),
                "mm/s²",
                500.0..=20000.0,
                250.0,
                s.default_acceleration_mm_s2,
                |v| {
                    Message::PrepareExt(PrepareExtMsg::SetFloat(
                        FloatSetting::DefaultAcceleration,
                        v,
                    ))
                },
            ),
            SettingId::OuterWallAcceleration => float_slider(
                "Outer wall accel",
                fmt_auto_accel(
                    s.outer_wall_acceleration_mm_s2,
                    s.default_acceleration_mm_s2,
                ),
                0.0..=20000.0,
                250.0,
                s.outer_wall_acceleration_mm_s2,
                |v| {
                    Message::PrepareExt(PrepareExtMsg::SetFloat(
                        FloatSetting::OuterWallAcceleration,
                        v,
                    ))
                },
            ),
            SettingId::InnerWallAcceleration => float_slider(
                "Inner wall accel",
                fmt_auto_accel(
                    s.inner_wall_acceleration_mm_s2,
                    s.default_acceleration_mm_s2,
                ),
                0.0..=20000.0,
                250.0,
                s.inner_wall_acceleration_mm_s2,
                |v| {
                    Message::PrepareExt(PrepareExtMsg::SetFloat(
                        FloatSetting::InnerWallAcceleration,
                        v,
                    ))
                },
            ),
            SettingId::NozzleTemp => float_slider_with_input(
                "Nozzle temp",
                id,
                self.setting_draft_or(id, format!("{}", s.temperature_c)),
                "°C",
                180.0..=300.0,
                1.0,
                f64::from(s.temperature_c),
                Message::NozzleTemp,
            ),
            SettingId::EnableSupport => checkbox(s.enable_support)
                .label("Enable support")
                .on_toggle(Message::EnableSupport)
                .style(theme::tick)
                .into(),
            SettingId::SupportType => {
                let current = SupportStyleChoice::from_settings(s);
                labeled_pick("Type", SupportStyleChoice::ALL.to_vec(), current, |v| {
                    Message::PrepareExt(PrepareExtMsg::SetSupportStyle(v))
                })
            }
            SettingId::SupportThresholdAngle => float_slider_with_input(
                "Threshold angle",
                id,
                self.setting_draft_or(id, format!("{:.0}", s.support_threshold_angle_deg)),
                "°",
                0.0..=85.0,
                1.0,
                s.support_threshold_angle_deg,
                |v| {
                    Message::PrepareExt(PrepareExtMsg::SetFloat(
                        FloatSetting::SupportThresholdAngle,
                        v,
                    ))
                },
            ),
            SettingId::SupportOnBuildPlateOnly => checkbox(s.support_on_build_plate_only)
                .label("On build plate only")
                .on_toggle(|v| {
                    Message::PrepareExt(PrepareExtMsg::SetBool(
                        BoolSetting::SupportOnBuildPlateOnly,
                        v,
                    ))
                })
                .style(theme::tick)
                .into(),
            SettingId::SupportStyle => {
                let opts = vec![
                    Choice(
                        SupportBasePattern::Default,
                        support_base_label(SupportBasePattern::Default),
                    ),
                    Choice(
                        SupportBasePattern::Rectilinear,
                        support_base_label(SupportBasePattern::Rectilinear),
                    ),
                    Choice(
                        SupportBasePattern::RectilinearGrid,
                        support_base_label(SupportBasePattern::RectilinearGrid),
                    ),
                    Choice(
                        SupportBasePattern::Honeycomb,
                        support_base_label(SupportBasePattern::Honeycomb),
                    ),
                    Choice(
                        SupportBasePattern::Lightning,
                        support_base_label(SupportBasePattern::Lightning),
                    ),
                    Choice(
                        SupportBasePattern::None,
                        support_base_label(SupportBasePattern::None),
                    ),
                ];
                labeled_pick(
                    "Support style",
                    opts,
                    Choice(
                        s.support_base_pattern,
                        support_base_label(s.support_base_pattern),
                    ),
                    |c| Message::PrepareExt(PrepareExtMsg::SetSupportBasePattern(c.0)),
                )
            }
            SettingId::SupportTopZDistance => float_slider(
                "Top Z distance",
                format!("{:.2} mm", s.support_top_z_distance_mm),
                0.0..=0.60,
                0.02,
                s.support_top_z_distance_mm,
                |v| {
                    Message::PrepareExt(PrepareExtMsg::SetFloat(
                        FloatSetting::SupportTopZDistance,
                        v,
                    ))
                },
            ),
            SettingId::SupportBottomZDistance => float_slider(
                "Bottom Z distance",
                format!("{:.2} mm", s.support_bottom_z_distance_mm),
                0.0..=0.60,
                0.02,
                s.support_bottom_z_distance_mm,
                |v| {
                    Message::PrepareExt(PrepareExtMsg::SetFloat(
                        FloatSetting::SupportBottomZDistance,
                        v,
                    ))
                },
            ),
            SettingId::SupportInterfaceLayers => uint_stepper(
                "Top interface layers",
                s.support_interface_layers,
                0,
                6,
                |v| {
                    Message::PrepareExt(PrepareExtMsg::SetUint(
                        UintSetting::SupportInterfaceLayers,
                        v,
                    ))
                },
            ),
            SettingId::RaftLayers => uint_stepper("Raft layers", s.raft_layers, 0, 6, |v| {
                Message::PrepareExt(PrepareExtMsg::SetUint(UintSetting::RaftLayers, v))
            }),
            SettingId::BrimType => {
                let opts = vec![
                    Choice(BrimType::AutoBrim, brim_type_label(BrimType::AutoBrim)),
                    Choice(BrimType::OuterOnly, brim_type_label(BrimType::OuterOnly)),
                    Choice(BrimType::InnerOnly, brim_type_label(BrimType::InnerOnly)),
                    Choice(
                        BrimType::OuterAndInner,
                        brim_type_label(BrimType::OuterAndInner),
                    ),
                    Choice(BrimType::NoBrim, brim_type_label(BrimType::NoBrim)),
                    Choice(BrimType::BrimEars, brim_type_label(BrimType::BrimEars)),
                ];
                labeled_pick(
                    "Brim type",
                    opts,
                    Choice(s.brim_type, brim_type_label(s.brim_type)),
                    |c| Message::PrepareExt(PrepareExtMsg::SetBrimType(c.0)),
                )
            }
            SettingId::BrimWidth => float_slider_with_input(
                "Brim width",
                id,
                self.setting_draft_or(id, format!("{:.1}", s.brim_width_mm)),
                "mm",
                0.0..=20.0,
                0.5,
                s.brim_width_mm,
                |v| Message::PrepareExt(PrepareExtMsg::SetFloat(FloatSetting::BrimWidth, v)),
            ),
            SettingId::SkirtLoops => uint_stepper("Skirt loops", s.skirt_loops, 0, 10, |v| {
                Message::PrepareExt(PrepareExtMsg::SetUint(UintSetting::SkirtLoops, v))
            }),
            SettingId::DraftShield => {
                let opts = vec![
                    Choice(
                        DraftShield::Disabled,
                        draft_shield_label(DraftShield::Disabled),
                    ),
                    Choice(
                        DraftShield::Limited,
                        draft_shield_label(DraftShield::Limited),
                    ),
                    Choice(
                        DraftShield::Enabled,
                        draft_shield_label(DraftShield::Enabled),
                    ),
                ];
                labeled_pick(
                    "Draft shield",
                    opts,
                    Choice(s.draft_shield, draft_shield_label(s.draft_shield)),
                    |c| Message::PrepareExt(PrepareExtMsg::SetDraftShield(c.0)),
                )
            }
            SettingId::FuzzySkin => {
                let opts = vec![
                    Choice(FuzzySkinType::None, fuzzy_skin_label(FuzzySkinType::None)),
                    Choice(
                        FuzzySkinType::External,
                        fuzzy_skin_label(FuzzySkinType::External),
                    ),
                    Choice(FuzzySkinType::All, fuzzy_skin_label(FuzzySkinType::All)),
                    Choice(
                        FuzzySkinType::AllWalls,
                        fuzzy_skin_label(FuzzySkinType::AllWalls),
                    ),
                ];
                labeled_pick(
                    "Fuzzy skin",
                    opts,
                    Choice(s.fuzzy_skin, fuzzy_skin_label(s.fuzzy_skin)),
                    |c| Message::PrepareExt(PrepareExtMsg::SetFuzzySkin(c.0)),
                )
            }
            SettingId::FuzzySkinThickness => float_slider(
                "Fuzzy thickness",
                format!("{:.2} mm", s.fuzzy_skin_thickness_mm),
                0.05..=1.50,
                0.05,
                s.fuzzy_skin_thickness_mm,
                |v| {
                    Message::PrepareExt(PrepareExtMsg::SetFloat(
                        FloatSetting::FuzzySkinThickness,
                        v,
                    ))
                },
            ),
            SettingId::FuzzySkinPointDistance => float_slider(
                "Fuzzy point dist",
                format!("{:.2} mm", s.fuzzy_skin_point_distance_mm),
                0.10..=2.00,
                0.05,
                s.fuzzy_skin_point_distance_mm,
                |v| {
                    Message::PrepareExt(PrepareExtMsg::SetFloat(
                        FloatSetting::FuzzySkinPointDistance,
                        v,
                    ))
                },
            ),
            SettingId::PrimeTowerEnable => checkbox(s.enable_prime_tower)
                .label("Enable prime tower")
                .on_toggle(|v| {
                    Message::PrepareExt(PrepareExtMsg::SetBool(BoolSetting::EnablePrimeTower, v))
                })
                .style(theme::tick)
                .into(),
            SettingId::PrimeTowerWidth => float_slider(
                "Prime tower width",
                format!("{:.0} mm", s.prime_tower_width_mm),
                10.0..=80.0,
                1.0,
                s.prime_tower_width_mm,
                |v| Message::PrepareExt(PrepareExtMsg::SetFloat(FloatSetting::PrimeTowerWidth, v)),
            ),
            SettingId::PrimeTowerVolume => float_slider(
                "Prime volume",
                format!("{:.0} mm³", s.filament_prime_volume),
                5.0..=120.0,
                5.0,
                s.filament_prime_volume,
                |v| Message::PrepareExt(PrepareExtMsg::SetFloat(FloatSetting::PrimeTowerVolume, v)),
            ),
            SettingId::PrintSequence => {
                let opts = vec![Choice(false, "By layer"), Choice(true, "By object")];
                let sel = if self.by_object { opts[1] } else { opts[0] };
                labeled_pick("Print sequence", opts, sel, |c| {
                    Message::PrepareExt(PrepareExtMsg::SetPrintSequenceByObject(c.0))
                })
            }
            SettingId::FlushIntoInfill => checkbox(s.flush_into_infill)
                .label("Flush into objects' infill")
                .on_toggle(|v| {
                    Message::PrepareExt(PrepareExtMsg::SetBool(BoolSetting::FlushIntoInfill, v))
                })
                .style(theme::tick)
                .into(),
            SettingId::FlushIntoObjects => checkbox(s.flush_into_objects)
                .label("Flush into objects")
                .on_toggle(|v| {
                    Message::PrepareExt(PrepareExtMsg::SetBool(BoolSetting::FlushIntoObjects, v))
                })
                .style(theme::tick)
                .into(),
        }
    }

    fn adaptive_lh_controls(&self) -> Element<'_, Message> {
        let profile_summary = self
            .model
            .as_deref()
            .and_then(|m| m.objects.get(self.selected_object))
            .and_then(|o| o.layer_height_profile())
            .map(|p| p.summary_label())
            .unwrap_or_else(|| "Uniform".into());
        let mut col = column![
            checkbox(self.prepare_ext.adaptive_lh_enabled)
                .label("Variable layer height")
                .on_toggle(|v| Message::PrepareExt(PrepareExtMsg::SetAdaptiveLhEnabled(v)))
                .style(theme::tick),
            float_slider(
                "Quality / Speed",
                format!("{:.2}", self.prepare_ext.adaptive_quality),
                0.0..=1.0,
                0.05,
                self.prepare_ext.adaptive_quality,
                |v| Message::PrepareExt(PrepareExtMsg::SetAdaptiveQuality(v)),
            ),
            float_slider(
                "Smooth radius",
                format!("{:.1} mm", self.prepare_ext.adaptive_smooth_radius_mm),
                0.0..=10.0,
                0.5,
                self.prepare_ext.adaptive_smooth_radius_mm,
                |v| Message::PrepareExt(PrepareExtMsg::SetAdaptiveSmoothRadius(v)),
            ),
            row![
                button(text("Adaptive").size(11))
                    .padding([3, 8])
                    .style(|_, st| theme::quiet(st))
                    .on_press(Message::PrepareExt(
                        PrepareExtMsg::ComputeAdaptiveLayerHeight
                    )),
                button(text("Reset").size(11))
                    .padding([3, 8])
                    .style(|_, st| theme::quiet(st))
                    .on_press(Message::PrepareExt(PrepareExtMsg::ResetAdaptiveLayerHeight)),
            ]
            .spacing(4),
            text(format!("Profile: {profile_summary}"))
                .size(11)
                .color(theme::text_muted_color()),
        ]
        .spacing(4);
        if self.prepare_ext.adaptive_lh_enabled {
            col = col.push(
                text(format!(
                    "Range {:.2}–{:.2} mm",
                    self.settings.min_layer_height_mm, self.settings.max_layer_height_mm
                ))
                .size(11)
                .color(theme::tokens().accent),
            );
        }
        col.into()
    }

    fn ext_quality_tab(&self) -> Element<'_, Message> {
        column![
            group_header("Layer height"),
            self.render_setting_widget(SettingId::LayerHeight),
            self.render_setting_widget(SettingId::InitialLayerHeight),
            group_header("Line width"),
            self.render_setting_widget(SettingId::LineWidth),
            self.render_setting_widget(SettingId::OuterWallLineWidth),
            self.render_setting_widget(SettingId::InnerWallLineWidth),
            self.render_setting_widget(SettingId::TopSurfaceLineWidth),
            self.render_setting_widget(SettingId::SparseInfillLineWidth),
            group_header("Wall generator & Precision"),
            self.render_setting_widget(SettingId::WallGenerator),
            self.render_setting_widget(SettingId::ArcFitting),
            checkbox(self.settings.precise_outer_wall)
                .label("Precise wall")
                .on_toggle(Message::PreciseOuterWall)
                .style(theme::tick),
            checkbox(self.settings.only_one_wall_first_layer)
                .label("Only one wall first layer")
                .on_toggle(Message::OnlyOneWallFirst)
                .style(theme::tick),
            checkbox(self.settings.top_one_wall == TopOneWallType::AllTop)
                .label("Only one wall on top")
                .on_toggle(Message::OnlyOneWallTop)
                .style(theme::tick),
            group_header("Seam"),
            self.render_setting_widget(SettingId::SeamPosition),
            checkbox(self.settings.seam_placement_away_from_overhangs)
                .label("Staggered inner seams")
                .on_toggle(Message::SeamAway)
                .style(theme::tick),
            self.render_setting_widget(SettingId::ScarfSeam),
            checkbox(self.settings.seam_slope_conditional)
                .label("Scarf conditional corners")
                .on_toggle(Message::ScarfConditional)
                .style(theme::tick),
            checkbox(self.settings.seam_slope_entire_loop)
                .label("Scarf entire wall")
                .on_toggle(Message::ScarfEntireLoop)
                .style(theme::tick),
            checkbox(self.settings.seam_slope_inner_walls)
                .label("Scarf inner walls")
                .on_toggle(Message::ScarfInnerWalls)
                .style(theme::tick),
            group_header("Ironing"),
            self.render_setting_widget(SettingId::IroningType),
            self.render_setting_widget(SettingId::IroningFlow),
            self.render_setting_widget(SettingId::IroningSpeed),
            group_header("Variable layer height"),
            self.render_setting_widget(SettingId::AdaptiveLayerHeight),
        ]
        .spacing(5)
        .into()
    }

    fn ext_strength_tab(&self) -> Element<'_, Message> {
        column![
            group_header("Walls"),
            self.render_setting_widget(SettingId::WallLoops),
            self.render_setting_widget(SettingId::DetectThinWalls),
            group_header("Top / Bottom shells"),
            self.render_setting_widget(SettingId::TopShellLayers),
            self.render_setting_widget(SettingId::TopSurfacePattern),
            self.render_setting_widget(SettingId::BottomShellLayers),
            self.render_setting_widget(SettingId::BottomSurfacePattern),
            group_header("Sparse infill"),
            self.render_setting_widget(SettingId::SparseInfillDensity),
            self.render_setting_widget(SettingId::SparseInfillPattern),
            self.render_setting_widget(SettingId::InfillWallOverlap),
        ]
        .spacing(5)
        .into()
    }

    fn ext_speed_tab(&self) -> Element<'_, Message> {
        column![
            group_header("Initial layer"),
            self.render_setting_widget(SettingId::InitialLayerSpeed),
            group_header("Other layers speed"),
            self.render_setting_widget(SettingId::OuterWallSpeed),
            self.render_setting_widget(SettingId::InnerWallSpeed),
            self.render_setting_widget(SettingId::SparseInfillSpeed),
            self.render_setting_widget(SettingId::InternalSolidInfillSpeed),
            self.render_setting_widget(SettingId::TopSurfaceSpeed),
            group_header("Overhang & Bridge"),
            self.render_setting_widget(SettingId::OverhangSlowdown),
            self.render_setting_widget(SettingId::BridgeSpeed),
            group_header("Travel & Acceleration"),
            self.render_setting_widget(SettingId::TravelSpeed),
            self.render_setting_widget(SettingId::DefaultAcceleration),
            self.render_setting_widget(SettingId::OuterWallAcceleration),
            self.render_setting_widget(SettingId::InnerWallAcceleration),
            group_header("Temperature"),
            self.render_setting_widget(SettingId::NozzleTemp),
        ]
        .spacing(5)
        .into()
    }

    fn ext_support_tab(&self) -> Element<'_, Message> {
        column![
            group_header("Support"),
            self.render_setting_widget(SettingId::EnableSupport),
            self.render_setting_widget(SettingId::SupportType),
            self.render_setting_widget(SettingId::SupportThresholdAngle),
            self.render_setting_widget(SettingId::SupportOnBuildPlateOnly),
            self.render_setting_widget(SettingId::SupportStyle),
            group_header("Advanced"),
            self.render_setting_widget(SettingId::SupportTopZDistance),
            self.render_setting_widget(SettingId::SupportBottomZDistance),
            self.render_setting_widget(SettingId::SupportInterfaceLayers),
            group_header("Raft"),
            self.render_setting_widget(SettingId::RaftLayers),
        ]
        .spacing(5)
        .into()
    }

    fn ext_others_tab(&self) -> Element<'_, Message> {
        column![
            group_header("Bed adhesion"),
            self.render_setting_widget(SettingId::BrimType),
            self.render_setting_widget(SettingId::BrimWidth),
            self.render_setting_widget(SettingId::SkirtLoops),
            self.render_setting_widget(SettingId::DraftShield),
            group_header("Fuzzy skin"),
            self.render_setting_widget(SettingId::FuzzySkin),
            self.render_setting_widget(SettingId::FuzzySkinThickness),
            self.render_setting_widget(SettingId::FuzzySkinPointDistance),
            group_header("Prime tower"),
            self.render_setting_widget(SettingId::PrimeTowerEnable),
            self.render_setting_widget(SettingId::PrimeTowerWidth),
            self.render_setting_widget(SettingId::PrimeTowerVolume),
            group_header("Print sequence & Flush"),
            self.render_setting_widget(SettingId::PrintSequence),
            self.render_setting_widget(SettingId::FlushIntoInfill),
            self.render_setting_widget(SettingId::FlushIntoObjects),
            group_header("Viewport"),
            checkbox(self.scene.realistic)
                .label("Realistic preview")
                .on_toggle(Message::Realistic)
                .style(theme::tick),
            button(text("Reset camera").size(11))
                .padding([3, 8])
                .style(|_, st| theme::quiet(st))
                .on_press(Message::ResetCamera),
        ]
        .spacing(5)
        .into()
    }

    // -----------------------------------------------------------------------
    // Objects Mode: Plate -> Object -> Volume Tree + Per-Volume Override Editor
    // -----------------------------------------------------------------------

    pub(crate) fn objects_tree_and_overrides(&self) -> Element<'_, Message> {
        let tok = theme::tokens();
        let Some(model) = &self.model else {
            return column![
                text("No objects on plate").size(12).color(tok.text_muted),
                button(text("+ Add Cube").size(11))
                    .padding([3, 8])
                    .style(|_, st| theme::quiet(st))
                    .on_press(Message::PrepareExt(PrepareExtMsg::AddPrimitive(
                        PrimitiveKind::Cube
                    ))),
            ]
            .spacing(6)
            .into();
        };

        let mut col = column![row![
            text("Plates & Objects")
                .size(theme::BODY_SIZE)
                .color(tok.text),
            Space::new().width(Fill),
            button(text("+ Plate").size(11))
                .padding([2, 6])
                .style(|_, st| theme::quiet(st))
                .on_press(Message::PrepareExt(PrepareExtMsg::AddPlate)),
        ]
        .align_y(Alignment::Center),]
        .spacing(5);

        let plate_count = model.plates.len().max(1);
        for pi in 0..plate_count {
            let pname = model
                .plates
                .get(pi)
                .map(|p| p.name.clone())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| format!("Plate {}", pi + 1));
            let obj_indices = model.plate_object_indices(pi);
            let is_cur_plate = pi == self.plate;

            let mut plate_hdr = row![
                button(
                    text(format!("{pname} ({})", obj_indices.len()))
                        .size(11)
                        .color(if is_cur_plate { tok.warn } else { tok.text })
                )
                .padding([2, 6])
                .style(|_, st| theme::quiet(st))
                .on_press(Message::Plate(pi)),
                Space::new().width(Fill),
            ]
            .spacing(4)
            .align_y(Alignment::Center);
            if plate_count > 1 {
                plate_hdr = plate_hdr.push(
                    button(text("×").size(11))
                        .padding([2, 6])
                        .style(|_, st| theme::quiet(st))
                        .on_press(Message::PrepareExt(PrepareExtMsg::DeletePlate(pi))),
                );
            }
            col = col.push(plate_hdr);

            for oi in obj_indices {
                let Some(obj) = model.objects.get(oi) else {
                    continue;
                };
                let selected = oi == self.selected_object;
                let name = if obj.name.is_empty() {
                    format!("Object {}", oi + 1)
                } else {
                    obj.name.clone()
                };
                let total_ov: usize = obj.volumes.iter().map(count_volume_overrides).sum();
                let badge = if total_ov > 0 {
                    format!(" ●{total_ov}")
                } else {
                    String::new()
                };
                col = col.push(
                    button(
                        text(format!("  {name}{badge}"))
                            .size(12)
                            .color(if selected { Color::WHITE } else { tok.text }),
                    )
                    .width(Fill)
                    .padding([3, 6])
                    .style(move |_, st| theme::process_tab(selected, st))
                    .on_press(Message::SelectObject(oi)),
                );

                if !selected {
                    continue;
                }

                // Inline Object CRUD actions (2 neat rows of 3 compact buttons to fit 260px)
                col = col.push(
                    row![
                        mini_btn("Clone", Message::PrepareExt(PrepareExtMsg::CloneObject(oi))),
                        mini_btn(
                            "Delete",
                            Message::PrepareExt(PrepareExtMsg::DeleteObject(oi))
                        ),
                        mini_btn(
                            "Split",
                            Message::PrepareExt(PrepareExtMsg::SplitToObjects(oi))
                        ),
                    ]
                    .spacing(4),
                );
                col = col.push(
                    row![
                        mini_btn(
                            "+Mod",
                            Message::PrepareExt(PrepareExtMsg::AddModifier(
                                oi,
                                PrimitiveKind::Cube
                            ))
                        ),
                        mini_btn(
                            "+Neg",
                            Message::PrepareExt(PrepareExtMsg::AddNegative(
                                oi,
                                PrimitiveKind::Cube
                            ))
                        ),
                        mini_btn(
                            "Cut",
                            Message::PrepareExt(PrepareExtMsg::ToggleToolPanel(
                                PrepareToolPanel::Cut
                            ))
                        ),
                    ]
                    .spacing(4),
                );

                // Volumes under selected object
                for (vi, vol) in obj.volumes.iter().enumerate() {
                    let v_sel = vi == self.selected_volume;
                    let kind_tag = match vol.volume_type {
                        VolumeType::ModelPart => "Part",
                        VolumeType::Modifier => "Mod",
                        VolumeType::Negative => "Neg",
                        VolumeType::SupportEnforcer => "Sup+",
                        VolumeType::SupportBlocker => "Sup-",
                    };
                    let v_ov = count_volume_overrides(vol);
                    let dot = if v_ov > 0 { " ●" } else { "" };
                    let hidden = if vol.hidden { " [H]" } else { "" };
                    let v_label = if vol.name.is_empty() {
                        format!("v{}", vi + 1)
                    } else {
                        vol.name.clone()
                    };
                    let mut v_row = row![button(
                        text(format!("    [{kind_tag}] {v_label}{dot}{hidden}"))
                            .size(11)
                            .color(if v_sel { Color::WHITE } else { tok.text_muted }),
                    )
                    .width(Fill)
                    .padding([2, 6])
                    .style(move |_, st| theme::process_tab(v_sel, st))
                    .on_press(Message::SelectVolume(vi)),]
                    .spacing(3)
                    .align_y(Alignment::Center);
                    if !vol.volume_type.is_model_part()
                        || obj
                            .volumes
                            .iter()
                            .filter(|v| v.volume_type.is_model_part())
                            .count()
                            > 1
                    {
                        v_row = v_row.push(
                            button(text("×").size(10))
                                .padding([2, 5])
                                .style(|_, st| theme::quiet(st))
                                .on_press(Message::PrepareExt(PrepareExtMsg::DeleteVolume(oi, vi))),
                        );
                    }
                    col = col.push(v_row);
                }

                // Selected volume controls + filament picker + override editor
                if let Some(vol) = obj.volumes.get(self.selected_volume) {
                    let vi = self.selected_volume;
                    col = col.push(
                        checkbox(vol.hidden)
                            .label("Hide volume")
                            .on_toggle(Message::HideVolume)
                            .style(theme::tick),
                    );
                    col = col.push(self.volume_filament_picker(oi, vi, vol));
                    col = col.push(self.volume_override_editor(oi, vi, vol));
                }
            }
        }

        col.into()
    }

    fn volume_filament_picker(
        &self,
        object: usize,
        volume: usize,
        vol: &elysian_model::ModelVolume,
    ) -> Element<'_, Message> {
        let mut options: Vec<String> = vec!["Default (inherit)".into()];
        let dual = self.settings.nozzle_count() > 1;
        for (i, slot) in self.filament_slots.iter().enumerate() {
            let nozzle_tag = if dual {
                let phys = self
                    .settings
                    .physical_extruder_map
                    .get(i)
                    .copied()
                    .unwrap_or(0);
                if phys == 1 {
                    " [R]"
                } else {
                    " [L]"
                }
            } else {
                ""
            };
            options.push(format!("#{} {}{}", i + 1, slot.name, nozzle_tag));
        }
        let current_ext = vol
            .config
            .get("extruder")
            .and_then(|s| s.parse::<i32>().ok())
            .unwrap_or(0);
        let selected = if current_ext > 0 && (current_ext as usize) < options.len() {
            options[current_ext as usize].clone()
        } else {
            options[0].clone()
        };
        column![
            text("Filament").size(11).color(theme::text_muted_color()),
            pick_list(options, Some(selected), move |choice| {
                let fil = choice
                    .strip_prefix('#')
                    .and_then(|rest| rest.split_whitespace().next())
                    .and_then(|n| n.parse::<i32>().ok())
                    .unwrap_or(0);
                Message::PrepareExt(PrepareExtMsg::AssignVolumeFilament {
                    object,
                    volume,
                    filament_1based: fil,
                })
            })
            .width(Fill)
            .padding([3, 6])
            .text_size(11)
            .style(theme::choice)
            .menu_style(theme::menu),
        ]
        .spacing(2)
        .into()
    }

    fn volume_override_editor(
        &self,
        object: usize,
        volume: usize,
        vol: &elysian_model::ModelVolume,
    ) -> Element<'_, Message> {
        let effective = vol.object_settings(&self.settings);
        let ov_count = count_volume_overrides(vol);

        let tok = theme::tokens();
        let mut hdr = row![
            text(if ov_count > 0 {
                format!("Overrides ({ov_count})")
            } else {
                "Overrides (global)".into()
            })
            .size(12)
            .color(if ov_count > 0 { tok.warn } else { tok.text }),
            Space::new().width(Fill),
        ]
        .align_y(Alignment::Center);
        if ov_count > 0 {
            hdr = hdr.push(
                button(text("Reset all").size(10))
                    .padding([2, 6])
                    .style(|_, st| theme::quiet(st))
                    .on_press(Message::PrepareExt(
                        PrepareExtMsg::ResetAllVolumeOverrides { object, volume },
                    )),
            );
        }

        let mut col = column![hdr].spacing(5);

        // Wall loops override
        let wall_mod = vol.config.contains_key("wall_loops");
        col = col.push(override_stepper(
            "Wall loops",
            wall_mod,
            effective.wall_loops,
            1,
            12,
            object,
            volume,
            "wall_loops",
        ));

        // Sparse infill density override
        let inf_mod = vol.config.contains_key("sparse_infill_density");
        col = col.push(override_row_header(
            "Sparse infill",
            format!("{:.0}%", effective.infill_density * 100.0),
            inf_mod,
            object,
            volume,
            "sparse_infill_density",
        ));
        col = col.push(
            slider(0.0..=100.0, effective.infill_density * 100.0, move |v| {
                Message::PrepareExt(PrepareExtMsg::SetVolumeOverride {
                    object,
                    volume,
                    key: "sparse_infill_density".into(),
                    value: format!("{:.0}%", v),
                })
            })
            .step(5.0)
            .style(theme::range),
        );

        // Sparse infill pattern override
        let pat_mod = vol.config.contains_key("sparse_infill_pattern");
        col = col.push(override_row_header(
            "Infill pattern",
            infill_pattern_label(effective.infill_pattern).into(),
            pat_mod,
            object,
            volume,
            "sparse_infill_pattern",
        ));
        let infill_opts: Vec<_> = ALL_INFILL_PATTERNS
            .iter()
            .copied()
            .map(|p| Choice(p, infill_pattern_label(p)))
            .collect();
        col = col.push(
            pick_list(
                infill_opts,
                Some(Choice(
                    effective.infill_pattern,
                    infill_pattern_label(effective.infill_pattern),
                )),
                move |c| {
                    Message::PrepareExt(PrepareExtMsg::SetVolumeOverride {
                        object,
                        volume,
                        key: "sparse_infill_pattern".into(),
                        value: c.0.as_str().into(),
                    })
                },
            )
            .width(Fill)
            .padding([3, 6])
            .text_size(11)
            .style(theme::choice)
            .menu_style(theme::menu),
        );

        // Top / Bottom shell layers overrides
        col = col.push(override_stepper(
            "Top shells",
            vol.config.contains_key("top_shell_layers"),
            effective.top_shell_layers,
            0,
            20,
            object,
            volume,
            "top_shell_layers",
        ));
        col = col.push(override_stepper(
            "Bottom shells",
            vol.config.contains_key("bottom_shell_layers"),
            effective.bottom_shell_layers,
            0,
            20,
            object,
            volume,
            "bottom_shell_layers",
        ));

        // Outer wall speed override
        let spd_mod = vol.config.contains_key("outer_wall_speed");
        col = col.push(override_row_header(
            "Outer wall speed",
            format!("{:.0} mm/s", effective.print_speed_mm_s),
            spd_mod,
            object,
            volume,
            "outer_wall_speed",
        ));
        col = col.push(
            slider(10.0..=400.0, effective.print_speed_mm_s, move |v| {
                Message::PrepareExt(PrepareExtMsg::SetVolumeOverride {
                    object,
                    volume,
                    key: "outer_wall_speed".into(),
                    value: format!("{:.0}", v),
                })
            })
            .step(5.0)
            .style(theme::range),
        );

        // Object-level Support & Brim overrides (for ModelPart)
        if vol.volume_type.is_model_part() {
            let sup_mod = vol.config.contains_key("enable_support");
            col = col.push(override_bool_row(
                "Enable support",
                effective.enable_support,
                sup_mod,
                object,
                volume,
                "enable_support",
            ));

            let lh_mod = vol.config.contains_key("layer_height");
            col = col.push(override_row_header(
                "Layer height",
                format!("{:.2} mm", effective.layer_height_mm),
                lh_mod,
                object,
                volume,
                "layer_height",
            ));
            col = col.push(
                slider(0.04..=0.40, effective.layer_height_mm, move |v| {
                    Message::PrepareExt(PrepareExtMsg::SetVolumeOverride {
                        object,
                        volume,
                        key: "layer_height".into(),
                        value: format!("{:.2}", v),
                    })
                })
                .step(0.02)
                .style(theme::range),
            );
        }

        // Ironing & Fuzzy skin overrides
        let iron_mod = vol.config.contains_key("ironing_type");
        col = col.push(override_row_header(
            "Ironing",
            ironing_type_label(effective.ironing_type).into(),
            iron_mod,
            object,
            volume,
            "ironing_type",
        ));
        let iron_opts = vec![
            Choice(
                IroningType::NoIroning,
                ironing_type_label(IroningType::NoIroning),
            ),
            Choice(
                IroningType::TopSurfaces,
                ironing_type_label(IroningType::TopSurfaces),
            ),
            Choice(
                IroningType::TopmostOnly,
                ironing_type_label(IroningType::TopmostOnly),
            ),
            Choice(
                IroningType::AllSolid,
                ironing_type_label(IroningType::AllSolid),
            ),
        ];
        col = col.push(
            pick_list(
                iron_opts,
                Some(Choice(
                    effective.ironing_type,
                    ironing_type_label(effective.ironing_type),
                )),
                move |c| {
                    Message::PrepareExt(PrepareExtMsg::SetVolumeOverride {
                        object,
                        volume,
                        key: "ironing_type".into(),
                        value: c.0.as_str().into(),
                    })
                },
            )
            .width(Fill)
            .padding([3, 6])
            .text_size(11)
            .style(theme::choice)
            .menu_style(theme::menu),
        );

        let fuzzy_mod = vol.config.contains_key("fuzzy_skin");
        col = col.push(override_row_header(
            "Fuzzy skin",
            fuzzy_skin_label(effective.fuzzy_skin).into(),
            fuzzy_mod,
            object,
            volume,
            "fuzzy_skin",
        ));
        let fuzzy_opts = vec![
            Choice(FuzzySkinType::None, fuzzy_skin_label(FuzzySkinType::None)),
            Choice(
                FuzzySkinType::External,
                fuzzy_skin_label(FuzzySkinType::External),
            ),
            Choice(FuzzySkinType::All, fuzzy_skin_label(FuzzySkinType::All)),
            Choice(
                FuzzySkinType::AllWalls,
                fuzzy_skin_label(FuzzySkinType::AllWalls),
            ),
        ];
        col = col.push(
            pick_list(
                fuzzy_opts,
                Some(Choice(
                    effective.fuzzy_skin,
                    fuzzy_skin_label(effective.fuzzy_skin),
                )),
                move |c| {
                    Message::PrepareExt(PrepareExtMsg::SetVolumeOverride {
                        object,
                        volume,
                        key: "fuzzy_skin".into(),
                        value: c.0.as_str().into(),
                    })
                },
            )
            .width(Fill)
            .padding([3, 6])
            .text_size(11)
            .style(theme::choice)
            .menu_style(theme::menu),
        );

        container(col)
            .padding(6)
            .width(Fill)
            .style(|_| theme::card())
            .into()
    }

    // -----------------------------------------------------------------------
    // Active Prepare Tool Drawer (shown beside plater_toolbar when open)
    // -----------------------------------------------------------------------

    pub(crate) fn active_prepare_tool_drawer(&self) -> Option<Element<'_, Message>> {
        let body: Element<'_, Message> = match self.prepare_ext.active_tool {
            PrepareToolPanel::None => return None,
            PrepareToolPanel::AddPrimitive => self.drawer_add_primitive(),
            PrepareToolPanel::Cut => self.drawer_cut(),
            PrepareToolPanel::ColorPaint => self.drawer_color_paint(),
            PrepareToolPanel::SupportSeamPaint => self.drawer_support_seam_paint(),
            PrepareToolPanel::VariableLayerHeight => self.drawer_variable_lh(),
            PrepareToolPanel::Measure => self.drawer_measure(),
        };
        Some(
            container(body)
                .padding(8)
                .width(216)
                .style(|_| theme::card())
                .into(),
        )
    }

    fn drawer_header(title: &'static str) -> Element<'static, Message> {
        let tok = theme::tokens();
        row![
            text(title).size(theme::BODY_SIZE).color(tok.text),
            Space::new().width(Fill),
            button(text("×").size(12))
                .padding([1, 6])
                .style(|_, st| theme::quiet(st))
                .on_press(Message::PrepareExt(PrepareExtMsg::CloseToolPanel)),
        ]
        .align_y(Alignment::Center)
        .into()
    }

    fn drawer_add_primitive(&self) -> Element<'_, Message> {
        let kind = self.prepare_ext.primitive_kind;
        let units = self.prefs_state.prefs.units;
        column![
            Self::drawer_header("Add Primitive"),
            pick_list(PrimitiveKind::ALL.to_vec(), Some(kind), |k| {
                Message::PrepareExt(PrepareExtMsg::SetPrimitiveKind(k))
            })
            .width(Fill)
            .padding([3, 6])
            .text_size(12)
            .style(theme::choice)
            .menu_style(theme::menu),
            float_slider(
                "Size",
                format_length(self.prepare_ext.primitive_size_mm, units),
                4.0..=120.0,
                2.0,
                f64::from(self.prepare_ext.primitive_size_mm),
                |v| Message::PrepareExt(PrepareExtMsg::SetPrimitiveSize(v as f32)),
            ),
            button(
                text(format!("Add {}", kind.label()))
                    .size(12)
                    .color(Color::WHITE)
            )
            .width(Fill)
            .padding([4, 8])
            .style(|_, st| theme::print_plate(st))
            .on_press(Message::PrepareExt(PrepareExtMsg::AddPrimitive(kind))),
        ]
        .spacing(6)
        .into()
    }

    fn drawer_cut(&self) -> Element<'_, Message> {
        let max_z = self
            .selected_world_aabb()
            .map(|a| a.max.z.max(2.0))
            .unwrap_or(50.0);
        let cur_z = self.prepare_ext.cut_z_mm.clamp(0.2, max_z);
        let units = self.prefs_state.prefs.units;
        column![
            Self::drawer_header("Planar Cut"),
            float_slider(
                "Cut Z height",
                format_length(cur_z, units),
                0.2..=f64::from(max_z),
                0.5,
                f64::from(cur_z),
                |v| Message::PrepareExt(PrepareExtMsg::SetCutZ(v as f32)),
            ),
            checkbox(self.prepare_ext.cut_keep_lower)
                .label("Keep Lower")
                .on_toggle(|v| Message::PrepareExt(PrepareExtMsg::SetCutKeepLower(v)))
                .style(theme::tick),
            checkbox(self.prepare_ext.cut_keep_upper)
                .label("Keep Upper")
                .on_toggle(|v| Message::PrepareExt(PrepareExtMsg::SetCutKeepUpper(v)))
                .style(theme::tick),
            checkbox(self.prepare_ext.cut_drop_upper_to_bed)
                .label("Drop Upper to bed")
                .on_toggle(|v| Message::PrepareExt(PrepareExtMsg::SetCutDropUpper(v)))
                .style(theme::tick),
            button(text("Perform Cut").size(12).color(Color::WHITE))
                .width(Fill)
                .padding([4, 8])
                .style(|_, st| theme::print_plate(st))
                .on_press(Message::PrepareExt(PrepareExtMsg::PerformCut)),
        ]
        .spacing(6)
        .into()
    }

    fn drawer_color_paint(&self) -> Element<'_, Message> {
        let tok = theme::tokens();
        let mut swatches = row![].spacing(4);
        let count = self.filament_slots.len().clamp(1, 6);
        for i in 0..count {
            let active = self.prepare_ext.paint_color_slot == i
                && self.prepare_ext.paint_mode != ExtPaintMode::Erase;
            let colour_hex = self
                .filament_slots
                .get(i)
                .map(|s| s.colour.as_str())
                .unwrap_or("#00AE42FF");
            let rgb = parse_hex_rgb_f32(colour_hex);
            let bg = Color::from_rgb(rgb[0], rgb[1], rgb[2]);
            let border_col = if active {
                Color::WHITE
            } else {
                tok.card_border
            };
            swatches = swatches.push(
                button(text(format!("{}", i + 1)).size(11).color(Color::WHITE))
                    .padding([4, 8])
                    .style(move |_, _| button::Style {
                        background: Some(iced::Background::Color(bg)),
                        text_color: Color::WHITE,
                        border: iced::Border {
                            color: border_col,
                            width: if active { 2.0 } else { 1.0 },
                            radius: theme::RADIUS.into(),
                        },
                        ..button::Style::default()
                    })
                    .on_press(Message::PrepareExt(PrepareExtMsg::SetColorPaintSlot(i))),
            );
        }
        column![
            Self::drawer_header("MMU Color Paint"),
            text("Filament slot").size(11).color(tok.text_muted),
            swatches,
            float_slider(
                "Brush size",
                format!("{:.1} mm", self.brush_mm),
                0.5..=12.0,
                0.5,
                f64::from(self.brush_mm),
                |v| Message::BrushRadius(v as f32),
            ),
            checkbox(self.prepare_ext.paint_mode == ExtPaintMode::Erase)
                .label("Erase")
                .on_toggle(|on| {
                    Message::PrepareExt(PrepareExtMsg::SetExtPaintMode(if on {
                        ExtPaintMode::Erase
                    } else {
                        ExtPaintMode::Enforcer
                    }))
                })
                .style(theme::tick),
            checkbox(self.prepare_ext.paint_smart_fill)
                .label("Smart Fill (angle)")
                .on_toggle(|v| Message::PrepareExt(PrepareExtMsg::SetSmartFill(v)))
                .style(theme::tick),
            row![
                mini_btn(
                    "Height fill",
                    Message::PrepareExt(PrepareExtMsg::ApplyPaintHeightRange)
                ),
                mini_btn("Clear", Message::PrepareExt(PrepareExtMsg::ClearColorPaint)),
            ]
            .spacing(4),
        ]
        .spacing(5)
        .into()
    }

    fn drawer_support_seam_paint(&self) -> Element<'_, Message> {
        let max_z = self
            .selected_world_aabb()
            .map(|a| a.max.z.max(5.0))
            .unwrap_or(50.0);
        column![
            Self::drawer_header("Support / Seam Paint"),
            row![
                mini_btn("Support", Message::PaintSupport),
                mini_btn("Seam", Message::PaintSeam),
                mini_btn("Fuzzy", Message::PaintFuzzy),
            ]
            .spacing(4),
            pick_list(
                ExtPaintMode::ALL.to_vec(),
                Some(self.prepare_ext.paint_mode),
                |m| Message::PrepareExt(PrepareExtMsg::SetExtPaintMode(m))
            )
            .width(Fill)
            .padding([3, 6])
            .text_size(11)
            .style(theme::choice)
            .menu_style(theme::menu),
            float_slider(
                "Brush",
                format!("{:.1} mm", self.brush_mm),
                0.5..=12.0,
                0.5,
                f64::from(self.brush_mm),
                |v| Message::BrushRadius(v as f32),
            ),
            checkbox(self.prepare_ext.paint_smart_fill)
                .label("Smart Fill")
                .on_toggle(|v| Message::PrepareExt(PrepareExtMsg::SetSmartFill(v)))
                .style(theme::tick),
            float_slider(
                "Range Z min",
                format!("{:.1} mm", self.prepare_ext.paint_height_min_z),
                0.0..=f64::from(max_z),
                0.5,
                f64::from(self.prepare_ext.paint_height_min_z.min(max_z)),
                |v| Message::PrepareExt(PrepareExtMsg::SetPaintHeightMin(v as f32)),
            ),
            float_slider(
                "Range Z max",
                format!("{:.1} mm", self.prepare_ext.paint_height_max_z),
                0.0..=f64::from(max_z),
                0.5,
                f64::from(self.prepare_ext.paint_height_max_z.min(max_z)),
                |v| Message::PrepareExt(PrepareExtMsg::SetPaintHeightMax(v as f32)),
            ),
            row![
                mini_btn(
                    "Apply Range",
                    Message::PrepareExt(PrepareExtMsg::ApplyPaintHeightRange)
                ),
                mini_btn("Off", Message::PaintClear),
            ]
            .spacing(4),
        ]
        .spacing(5)
        .into()
    }

    fn drawer_variable_lh(&self) -> Element<'_, Message> {
        column![
            Self::drawer_header("Variable Layer Height"),
            self.adaptive_lh_controls(),
        ]
        .spacing(6)
        .into()
    }

    fn drawer_measure(&self) -> Element<'_, Message> {
        let tok = theme::tokens();
        let units = self.prefs_state.prefs.units;
        let mut col = column![
            Self::drawer_header("Measure"),
            checkbox(self.prepare_ext.measure_snap_vertex)
                .label("Snap to vertex")
                .on_toggle(|v| Message::PrepareExt(PrepareExtMsg::SetMeasureSnap(v)))
                .style(theme::tick),
        ]
        .spacing(5);

        if let Some(a) = self.prepare_ext.measure_point_a {
            col = col.push(
                text(format!(
                    "A: ({}, {}, {})",
                    format_length(a.x, units),
                    format_length(a.y, units),
                    format_length(a.z, units)
                ))
                .size(11)
                .color(tok.text_muted),
            );
        } else {
            col = col.push(
                text("Click point A on model")
                    .size(11)
                    .color(tok.text_muted),
            );
        }
        if let Some(m) = self.prepare_ext.last_measurement {
            col = col.push(
                text(format!(
                    "B: ({}, {}, {})",
                    format_length(m.point_b.x, units),
                    format_length(m.point_b.y, units),
                    format_length(m.point_b.z, units)
                ))
                .size(11)
                .color(tok.text_muted),
            );
            col = col.push(
                text(format!("Distance: {}", format_length(m.distance_mm, units)))
                    .size(13)
                    .color(tok.accent),
            );
            col = col.push(
                text(format!(
                    "ΔX {} · ΔY {} · ΔZ {}",
                    format_length(m.delta.x, units),
                    format_length(m.delta.y, units),
                    format_length(m.delta.z, units)
                ))
                .size(11)
                .color(tok.text),
            );
            col = col.push(
                text(format!(
                    "XY {} · Elev {:.1}°",
                    format_length(m.horizontal_mm, units),
                    m.elevation_deg
                ))
                .size(11)
                .color(tok.text_muted),
            );
        }
        col = col.push(
            button(text("Clear").size(11))
                .width(Fill)
                .padding([3, 8])
                .style(|_, st| theme::quiet(st))
                .on_press(Message::PrepareExt(PrepareExtMsg::ClearMeasure)),
        );
        col.into()
    }
}

// ---------------------------------------------------------------------------
// Small UI helper builders
// ---------------------------------------------------------------------------

fn setting_id_for_float(field: FloatSetting) -> Option<SettingId> {
    Some(match field {
        FloatSetting::LayerHeight => SettingId::LayerHeight,
        FloatSetting::InitialLayerHeight => SettingId::InitialLayerHeight,
        FloatSetting::LineWidth => SettingId::LineWidth,
        FloatSetting::OuterWallLineWidth => SettingId::OuterWallLineWidth,
        FloatSetting::InnerWallLineWidth => SettingId::InnerWallLineWidth,
        FloatSetting::TopSurfaceLineWidth => SettingId::TopSurfaceLineWidth,
        FloatSetting::SparseInfillLineWidth => SettingId::SparseInfillLineWidth,
        FloatSetting::IroningFlowPct => SettingId::IroningFlow,
        FloatSetting::IroningSpeed => SettingId::IroningSpeed,
        FloatSetting::InfillWallOverlapPct => SettingId::InfillWallOverlap,
        FloatSetting::InitialLayerSpeed => SettingId::InitialLayerSpeed,
        FloatSetting::OuterWallSpeed => SettingId::OuterWallSpeed,
        FloatSetting::InnerWallSpeed => SettingId::InnerWallSpeed,
        FloatSetting::SparseInfillSpeed => SettingId::SparseInfillSpeed,
        FloatSetting::InternalSolidInfillSpeed => SettingId::InternalSolidInfillSpeed,
        FloatSetting::TopSurfaceSpeed => SettingId::TopSurfaceSpeed,
        FloatSetting::BridgeSpeed => SettingId::BridgeSpeed,
        FloatSetting::TravelSpeed => SettingId::TravelSpeed,
        FloatSetting::DefaultAcceleration => SettingId::DefaultAcceleration,
        FloatSetting::OuterWallAcceleration => SettingId::OuterWallAcceleration,
        FloatSetting::InnerWallAcceleration => SettingId::InnerWallAcceleration,
        FloatSetting::SupportThresholdAngle => SettingId::SupportThresholdAngle,
        FloatSetting::SupportTopZDistance => SettingId::SupportTopZDistance,
        FloatSetting::SupportBottomZDistance => SettingId::SupportBottomZDistance,
        FloatSetting::BrimWidth => SettingId::BrimWidth,
        FloatSetting::FuzzySkinThickness => SettingId::FuzzySkinThickness,
        FloatSetting::FuzzySkinPointDistance => SettingId::FuzzySkinPointDistance,
        FloatSetting::PrimeTowerWidth => SettingId::PrimeTowerWidth,
        FloatSetting::PrimeTowerVolume => SettingId::PrimeTowerVolume,
    })
}

fn group_header(title: &'static str) -> Element<'static, Message> {
    let tok = theme::tokens();
    container(text(title).size(12).color(tok.accent))
        .padding([3, 6])
        .width(Fill)
        .style(|_| theme::chip())
        .into()
}

fn mini_btn(label: &'static str, msg: Message) -> Element<'static, Message> {
    button(text(label).size(11))
        .padding([3, 6])
        .width(Fill)
        .style(|_, st| theme::quiet(st))
        .on_press(msg)
        .into()
}

fn float_slider<'a>(
    label: &'static str,
    value_text: String,
    range: std::ops::RangeInclusive<f64>,
    step: f64,
    value: f64,
    on_change: impl Fn(f64) -> Message + 'a,
) -> Element<'a, Message> {
    let tok = theme::tokens();
    let clamped = value.clamp(*range.start(), *range.end());
    column![
        row![
            text(label).size(11).color(tok.text_muted),
            Space::new().width(Fill),
            text(value_text).size(11).color(tok.text),
        ]
        .align_y(Alignment::Center),
        slider(range, clamped, on_change)
            .step(step)
            .style(theme::range),
    ]
    .spacing(2)
    .into()
}

#[allow(clippy::too_many_arguments)]
fn float_slider_with_input<'a>(
    label: &'static str,
    id: SettingId,
    draft_value: String,
    unit: &'static str,
    range: std::ops::RangeInclusive<f64>,
    step: f64,
    value: f64,
    on_change: impl Fn(f64) -> Message + 'a,
) -> Element<'a, Message> {
    let tok = theme::tokens();
    let clamped = value.clamp(*range.start(), *range.end());
    let input = text_input("", &draft_value)
        .on_input(move |s| Message::PrepareExt(PrepareExtMsg::SetSettingDraft(id, s)))
        .on_submit(Message::PrepareExt(PrepareExtMsg::CommitSettingDraft(id)))
        .width(56)
        .size(11)
        .padding([2, 4])
        .style(theme::field);
    column![
        row![
            text(label).size(11).color(tok.text_muted),
            Space::new().width(Fill),
            input,
            text(unit).size(10).color(tok.text_muted),
        ]
        .spacing(4)
        .align_y(Alignment::Center),
        slider(range, clamped, on_change)
            .step(step)
            .style(theme::range),
    ]
    .spacing(2)
    .into()
}

fn uint_stepper<'a>(
    label: &'static str,
    value: u32,
    min: u32,
    max: u32,
    on_change: impl Fn(u32) -> Message + 'a,
) -> Element<'a, Message> {
    let tok = theme::tokens();
    let dec = value.saturating_sub(1).max(min);
    let inc = value.saturating_add(1).min(max);
    row![
        text(label).size(11).color(tok.text_muted),
        Space::new().width(Fill),
        button(text("-").size(11))
            .padding([2, 7])
            .style(|_, st| theme::quiet(st))
            .on_press(on_change(dec)),
        text(format!("{value}")).size(12).color(tok.text),
        button(text("+").size(11))
            .padding([2, 7])
            .style(|_, st| theme::quiet(st))
            .on_press(on_change(inc)),
    ]
    .spacing(6)
    .align_y(Alignment::Center)
    .into()
}

fn labeled_pick<'a, T>(
    label: &'static str,
    options: Vec<T>,
    selected: T,
    on_select: impl Fn(T) -> Message + 'a,
) -> Element<'a, Message>
where
    T: ToString + PartialEq + Clone + 'a,
{
    let tok = theme::tokens();
    column![
        text(label).size(11).color(tok.text_muted),
        pick_list(options, Some(selected), on_select)
            .width(Fill)
            .padding([3, 6])
            .text_size(11)
            .style(theme::choice)
            .menu_style(theme::menu),
    ]
    .spacing(2)
    .into()
}

fn override_row_header(
    label: &'static str,
    val: String,
    modified: bool,
    object: usize,
    volume: usize,
    key: &'static str,
) -> Element<'static, Message> {
    let tok = theme::tokens();
    let mut r = row![
        text(if modified { "● " } else { "" })
            .size(11)
            .color(tok.warn),
        text(label)
            .size(11)
            .color(if modified { tok.text } else { tok.text_muted }),
        Space::new().width(Fill),
        text(val).size(11).color(tok.text),
    ]
    .spacing(3)
    .align_y(Alignment::Center);
    if modified {
        r = r.push(
            button(text("↺").size(10))
                .padding([1, 4])
                .style(|_, st| theme::quiet(st))
                .on_press(Message::PrepareExt(PrepareExtMsg::ResetVolumeOverride {
                    object,
                    volume,
                    key: key.into(),
                })),
        );
    }
    r.into()
}

#[allow(clippy::too_many_arguments)]
fn override_stepper(
    label: &'static str,
    modified: bool,
    value: u32,
    min: u32,
    max: u32,
    object: usize,
    volume: usize,
    key: &'static str,
) -> Element<'static, Message> {
    let tok = theme::tokens();
    let dec = value.saturating_sub(1).max(min);
    let inc = value.saturating_add(1).min(max);
    let mut r = row![
        text(if modified { "● " } else { "" })
            .size(11)
            .color(tok.warn),
        text(label)
            .size(11)
            .color(if modified { tok.text } else { tok.text_muted }),
        Space::new().width(Fill),
        button(text("-").size(10))
            .padding([1, 6])
            .style(|_, st| theme::quiet(st))
            .on_press(Message::PrepareExt(PrepareExtMsg::SetVolumeOverride {
                object,
                volume,
                key: key.into(),
                value: dec.to_string(),
            })),
        text(format!("{value}")).size(11).color(tok.text),
        button(text("+").size(10))
            .padding([1, 6])
            .style(|_, st| theme::quiet(st))
            .on_press(Message::PrepareExt(PrepareExtMsg::SetVolumeOverride {
                object,
                volume,
                key: key.into(),
                value: inc.to_string(),
            })),
    ]
    .spacing(4)
    .align_y(Alignment::Center);
    if modified {
        r = r.push(
            button(text("↺").size(10))
                .padding([1, 4])
                .style(|_, st| theme::quiet(st))
                .on_press(Message::PrepareExt(PrepareExtMsg::ResetVolumeOverride {
                    object,
                    volume,
                    key: key.into(),
                })),
        );
    }
    r.into()
}

fn override_bool_row(
    label: &'static str,
    value: bool,
    modified: bool,
    object: usize,
    volume: usize,
    key: &'static str,
) -> Element<'static, Message> {
    let tok = theme::tokens();
    let mut r = row![
        text(if modified { "● " } else { "" })
            .size(11)
            .color(tok.warn),
        checkbox(value)
            .label(label)
            .on_toggle(
                move |v| Message::PrepareExt(PrepareExtMsg::SetVolumeOverride {
                    object,
                    volume,
                    key: key.into(),
                    value: if v { "1".into() } else { "0".into() },
                })
            )
            .style(theme::tick),
        Space::new().width(Fill),
    ]
    .spacing(3)
    .align_y(Alignment::Center);
    if modified {
        r = r.push(
            button(text("↺").size(10))
                .padding([1, 4])
                .style(|_, st| theme::quiet(st))
                .on_press(Message::PrepareExt(PrepareExtMsg::ResetVolumeOverride {
                    object,
                    volume,
                    key: key.into(),
                })),
        );
    }
    r.into()
}

fn surface_pattern_choices() -> Vec<Choice<SurfacePattern>> {
    vec![
        Choice(
            SurfacePattern::Rectilinear,
            surface_pattern_label(SurfacePattern::Rectilinear),
        ),
        Choice(
            SurfacePattern::Monotonic,
            surface_pattern_label(SurfacePattern::Monotonic),
        ),
        Choice(
            SurfacePattern::MonotonicLine,
            surface_pattern_label(SurfacePattern::MonotonicLine),
        ),
        Choice(
            SurfacePattern::Concentric,
            surface_pattern_label(SurfacePattern::Concentric),
        ),
    ]
}

fn fmt_auto_accel(val: f64, fallback: f64) -> String {
    if val <= 1.0 {
        format!("auto ({fallback:.0})")
    } else {
        format!("{val:.0} mm/s²")
    }
}

fn parse_hex_rgb_f32(raw: &str) -> [f32; 3] {
    let hex = raw.trim().trim_start_matches('#');
    let r = u8::from_str_radix(hex.get(0..2).unwrap_or("00"), 16).unwrap_or(0) as f32 / 255.0;
    let g = u8::from_str_radix(hex.get(2..4).unwrap_or("AE"), 16).unwrap_or(174) as f32 / 255.0;
    let b = u8::from_str_radix(hex.get(4..6).unwrap_or("42"), 16).unwrap_or(66) as f32 / 255.0;
    [r, g, b]
}

#[cfg(test)]
mod tests {
    use super::*;
    use elysian_model::primitive_mesh;

    #[test]
    fn search_settings_covers_all_five_process_tabs() {
        for tab in [
            ProcessTab::Quality,
            ProcessTab::Strength,
            ProcessTab::Speed,
            ProcessTab::Support,
            ProcessTab::Others,
        ] {
            assert!(
                SETTING_CATALOG.iter().any(|m| m.tab == tab),
                "tab {tab:?} must expose settings in SETTING_CATALOG"
            );
        }
        assert!(ALL_INFILL_PATTERNS.len() >= 17);
    }

    #[test]
    fn search_settings_filters_by_label_key_and_group() {
        let arachne = search_settings("arachne");
        assert!(arachne.iter().any(|m| m.id == SettingId::WallGenerator));

        let brim = search_settings("brim_width");
        assert!(brim.iter().any(|m| m.id == SettingId::BrimWidth));

        let iron = search_settings("ironing");
        assert!(iron.len() >= 3);
        assert!(iron.iter().all(|m| m.tab == ProcessTab::Quality));

        let multi = search_settings("prime tower");
        assert!(multi.len() >= 2);
        assert!(multi.iter().all(|m| m.tab == ProcessTab::Others));

        assert!(search_settings("").is_empty());
        assert!(search_settings("nonexistent_xyz_setting").is_empty());
    }

    #[test]
    fn global_settings_apply_across_all_five_tabs() {
        let mut s = SliceSettings::default();
        apply_float_setting(&mut s, FloatSetting::LayerHeight, 0.16);
        apply_float_setting(&mut s, FloatSetting::OuterWallLineWidth, 0.45);
        apply_float_setting(&mut s, FloatSetting::IroningFlowPct, 15.0);
        apply_float_setting(&mut s, FloatSetting::InfillWallOverlapPct, 25.0);
        apply_float_setting(&mut s, FloatSetting::OuterWallSpeed, 200.0);
        apply_float_setting(&mut s, FloatSetting::DefaultAcceleration, 8000.0);
        apply_float_setting(&mut s, FloatSetting::SupportThresholdAngle, 42.0);
        apply_float_setting(&mut s, FloatSetting::BrimWidth, 5.0);
        apply_float_setting(&mut s, FloatSetting::PrimeTowerWidth, 35.0);
        apply_uint_setting(&mut s, UintSetting::TopShellLayers, 5);
        apply_uint_setting(&mut s, UintSetting::RaftLayers, 2);
        apply_uint_setting(&mut s, UintSetting::SkirtLoops, 3);
        apply_bool_setting(&mut s, BoolSetting::EnableArcFitting, true);
        apply_bool_setting(&mut s, BoolSetting::DetectThinWalls, true);
        apply_bool_setting(&mut s, BoolSetting::FlushIntoInfill, true);
        SupportStyleChoice::TreeManual.apply(&mut s);

        assert!((s.layer_height_mm - 0.16).abs() < 1e-9);
        assert!((s.outer_wall_line_width_mm - 0.45).abs() < 1e-9);
        assert!((s.ironing_flow - 0.15).abs() < 1e-9);
        assert!((s.infill_wall_overlap - 0.25).abs() < 1e-9);
        assert!((s.print_speed_mm_s - 200.0).abs() < 1e-9);
        assert!((s.default_acceleration_mm_s2 - 8000.0).abs() < 1e-9);
        assert!((s.support_threshold_angle_deg - 42.0).abs() < 1e-9);
        assert!((s.brim_width_mm - 5.0).abs() < 1e-9);
        assert!((s.prime_tower_width_mm - 35.0).abs() < 1e-9);
        assert_eq!(s.top_shell_layers, 5);
        assert_eq!(s.raft_layers, 2);
        assert_eq!(s.skirt_loops, 3);
        assert!(s.enable_arc_fitting);
        assert!(s.detect_thin_wall);
        assert!(s.flush_into_infill);
        assert_eq!(s.support_type, SupportType::Tree);
        assert!(s.support_critical_regions_only);
    }

    #[test]
    fn volume_override_read_write_and_reset() {
        let mut model = Model::from_mesh("part", primitive_mesh(PrimitiveKind::Cube, 20.0));
        let global = SliceSettings::default();
        assert_eq!(count_volume_overrides(&model.objects[0].volumes[0]), 0);

        assert!(set_volume_override(&mut model, 0, 0, "wall_loops", "5"));
        assert!(set_volume_override(
            &mut model,
            0,
            0,
            "sparse_infill_density",
            "60%"
        ));
        assert!(set_volume_override(
            &mut model,
            0,
            0,
            "sparse_infill_pattern",
            "honeycomb"
        ));
        assert_eq!(count_volume_overrides(&model.objects[0].volumes[0]), 3);

        let eff = model.objects[0].volumes[0].object_settings(&global);
        assert_eq!(eff.wall_loops, 5);
        assert!((eff.infill_density - 0.60).abs() < 1e-9);
        assert_eq!(eff.infill_pattern, InfillPattern::Honeycomb);

        assert!(reset_volume_override(&mut model, 0, 0, "wall_loops"));
        assert_eq!(count_volume_overrides(&model.objects[0].volumes[0]), 2);
        assert_eq!(
            model.objects[0].volumes[0]
                .object_settings(&global)
                .wall_loops,
            global.wall_loops
        );

        let cleared = reset_all_volume_overrides(&mut model, 0, 0);
        assert_eq!(cleared, 2);
        assert_eq!(count_volume_overrides(&model.objects[0].volumes[0]), 0);
    }

    #[test]
    fn smart_fill_selects_coplanar_cube_face() {
        let cube = primitive_mesh(PrimitiveKind::Cube, 20.0);
        let filled = smart_fill_triangles(&cube, 0, 15.0);
        assert_eq!(filled.len(), 2, "one cube face has 2 coplanar triangles");
    }

    #[test]
    fn adaptive_profile_bridges_to_slicer() {
        let sphere = primitive_mesh(PrimitiveKind::Sphere, 20.0);
        let settings = SliceSettings::default();
        let profile = compute_adaptive_profile(&sphere, &settings, 0.25, 1.5);
        assert!(!profile.is_empty());
        let slicer_p = to_slicer_profile(&profile);
        assert_eq!(slicer_p.knots.len(), profile.knots.len());
    }

    #[test]
    fn app_prepare_ext_crud_cut_overrides_and_undo_redo() {
        let mut app = crate::App::new_for_gui_test();
        let initial_objs = app.model.as_ref().map(|m| m.objects.len()).unwrap_or(0);
        assert_eq!(initial_objs, 1);

        let _ = app.update(Message::PrepareExt(PrepareExtMsg::AddPrimitive(
            PrimitiveKind::Cylinder,
        )));
        assert_eq!(app.model.as_ref().unwrap().objects.len(), 2);
        assert!(app.prepare_ext.history.can_undo());

        let _ = app.update(Message::PrepareExt(PrepareExtMsg::SetVolumeOverride {
            object: 1,
            volume: 0,
            key: "wall_loops".into(),
            value: "4".into(),
        }));
        assert_eq!(
            app.model.as_ref().unwrap().objects[1].volumes[0]
                .config
                .get("wall_loops")
                .map(String::as_str),
            Some("4")
        );

        let _ = app.update(Message::PrepareExt(PrepareExtMsg::SetCutZ(10.0)));
        let _ = app.update(Message::PrepareExt(PrepareExtMsg::PerformCut));
        assert_eq!(app.model.as_ref().unwrap().objects.len(), 3);

        // Undo Cut -> back to 2 objects with override intact
        let _ = app.update(Message::PrepareExt(PrepareExtMsg::Undo));
        assert_eq!(app.model.as_ref().unwrap().objects.len(), 2);
        assert!(app.prepare_ext.history.can_redo());

        // Redo Cut -> back to 3 objects
        let _ = app.update(Message::PrepareExt(PrepareExtMsg::Redo));
        assert_eq!(app.model.as_ref().unwrap().objects.len(), 3);
    }

    #[test]
    fn bambu_paint_color_round_trip_matches_studio_encoding() {
        assert_eq!(encode_bambu_paint_color(0), "");
        assert_eq!(encode_bambu_paint_color(1), "4");
        assert_eq!(encode_bambu_paint_color(2), "8");
        assert_eq!(encode_bambu_paint_color(3), "0C");
        assert_eq!(encode_bambu_paint_color(4), "1C");
        assert_eq!(encode_bambu_paint_color(5), "2C");
        for slot in 1..=16 {
            let encoded = encode_bambu_paint_color(slot);
            assert_eq!(decode_bambu_paint_color(&encoded), Some(slot));
        }
        // Legacy decimal fallback still decodes cleanly
        assert_eq!(decode_bambu_paint_color("1"), Some(1));
        assert_eq!(decode_bambu_paint_color("2"), Some(2));
        assert_eq!(decode_bambu_paint_color(""), None);
        assert_eq!(decode_bambu_paint_color("0"), None);
    }

    #[test]
    fn bed_type_and_typed_setting_draft_update_settings() {
        let mut app = crate::App::new_for_gui_test();
        let _ = app.update(Message::PrepareExt(PrepareExtMsg::SetBedType(
            "Textured PEI Plate".into(),
        )));
        assert_eq!(app.settings.curr_bed_type, "Textured PEI Plate");

        let _ = app.update(Message::PrepareExt(PrepareExtMsg::SetSettingDraft(
            SettingId::LineWidth,
            "0.42".into(),
        )));
        let _ = app.update(Message::PrepareExt(PrepareExtMsg::CommitSettingDraft(
            SettingId::LineWidth,
        )));
        assert!((app.settings.line_width_mm - 0.42).abs() < 1e-6);

        let _ = app.update(Message::PrepareExt(PrepareExtMsg::SetSettingDraft(
            SettingId::SparseInfillDensity,
            "15%".into(),
        )));
        let _ = app.update(Message::PrepareExt(PrepareExtMsg::CommitSettingDraft(
            SettingId::SparseInfillDensity,
        )));
        assert!((app.settings.infill_density - 0.15).abs() < 1e-6);
    }
}
