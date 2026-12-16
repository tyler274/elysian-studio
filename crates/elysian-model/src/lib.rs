#![forbid(unsafe_code)]

mod calibration;
mod history;
mod layer_height;
mod measure;
mod ops;
mod plater;

use std::collections::BTreeMap;

use elysian_config::SliceSettings;
use elysian_geom::TriangleMesh;
use glam::{EulerRot, Mat3, Mat4, Quat, Vec3};
use serde::{Deserialize, Serialize};

pub use calibration::{
    build_flow_rate_coupons, build_max_volumetric_tower, build_pa_calibration,
    build_retraction_towers, build_temp_tower, CalibrationBuild, CalibrationZBand,
};
pub use history::{ModelSnapshot, UndoStack, DEFAULT_MAX_HISTORY};
pub use layer_height::{LayerHeightKnot, LayerHeightProfile, LAYER_HEIGHT_PROFILE_KEY};
pub use measure::{ray_pick_point, snap_to_nearest_vertex, Measurement};
pub use ops::{
    cut_mesh_at_plane, cut_mesh_at_z, is_mesh_manifold, merge_mesh_vertices, mesh_signed_volume,
    primitive_mesh, split_mesh_connected_components, CutPlane, CutResult, PrimitiveKind,
};
pub use plater::{auto_orient_instance, drop_instance_to_bed, lay_instance_on_normal};

#[derive(Debug, Clone)]
pub struct Model {
    pub objects: Vec<ModelObject>,
    pub plates: Vec<PartPlate>,
    /// Process settings from `Metadata/project_settings.config`, if present.
    pub settings: Option<SliceSettings>,
}

/// Bambu `subtype` on `<part>` / `<volume>` in `model_settings.config`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VolumeType {
    #[default]
    ModelPart,
    Negative,
    Modifier,
    SupportEnforcer,
    SupportBlocker,
}

impl VolumeType {
    pub fn from_subtype(s: &str) -> Self {
        match s {
            "negative_part" | "NegativeVolume" => Self::Negative,
            "modifier_part" | "ParameterModifier" => Self::Modifier,
            "support_enforcer" | "SupportEnforcer" => Self::SupportEnforcer,
            "support_blocker" | "SupportBlocker" => Self::SupportBlocker,
            _ => Self::ModelPart,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::ModelPart => "normal_part",
            Self::Negative => "negative_part",
            Self::Modifier => "modifier_part",
            Self::SupportEnforcer => "support_enforcer",
            Self::SupportBlocker => "support_blocker",
        }
    }

    pub fn is_modifier(self) -> bool {
        matches!(self, Self::Modifier)
    }

    pub fn is_model_part(self) -> bool {
        matches!(self, Self::ModelPart)
    }

    pub fn is_negative(self) -> bool {
        matches!(self, Self::Negative)
    }

    pub fn is_support_enforcer(self) -> bool {
        matches!(self, Self::SupportEnforcer)
    }

    pub fn is_support_blocker(self) -> bool {
        matches!(self, Self::SupportBlocker)
    }

    pub fn is_support_modifier(self) -> bool {
        self.is_support_enforcer() || self.is_support_blocker()
    }
}

/// Per-triangle `paint_supports` (C++ `EnforcerBlockerType` on `supported_facets`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TrianglePaint {
    #[default]
    None,
    Enforcer,
    Blocker,
}

impl TrianglePaint {
    /// Decode Bambu/Prusa `TriangleSelector::serialize` hex (`4` enforcer, `8` blocker).
    pub fn from_hex(s: &str) -> Self {
        if s.is_empty() {
            return Self::None;
        }
        let bits = hex_to_bits(s);
        let mut i = 0;
        decode_paint_node(&bits, &mut i)
    }

    pub fn from_support_hex(s: &str) -> Self {
        Self::from_hex(s)
    }

    pub fn as_hex(self) -> Option<&'static str> {
        match self {
            Self::None => None,
            Self::Enforcer => Some("4"),
            Self::Blocker => Some("8"),
        }
    }

    pub fn as_support_hex(self) -> Option<&'static str> {
        self.as_hex()
    }

    fn or_paint(self, other: Self) -> Self {
        match (self, other) {
            (Self::Enforcer, _) | (_, Self::Enforcer) => Self::Enforcer,
            (Self::Blocker, _) | (_, Self::Blocker) => Self::Blocker,
            _ => Self::None,
        }
    }
}

fn hex_to_bits(s: &str) -> Vec<bool> {
    let mut bits = Vec::with_capacity(s.len() * 4);
    for ch in s.chars().rev() {
        let dec = match ch {
            '0'..='9' => ch as u32 - '0' as u32,
            'A'..='F' => 10 + ch as u32 - 'A' as u32,
            'a'..='f' => 10 + ch as u32 - 'a' as u32,
            _ => continue,
        };
        for i in 0..4 {
            bits.push((dec & (1 << i)) != 0);
        }
    }
    bits
}

fn decode_paint_node(bits: &[bool], i: &mut usize) -> TrianglePaint {
    if *i + 4 > bits.len() {
        return TrianglePaint::None;
    }
    let split = u8::from(bits[*i]) | (u8::from(bits[*i + 1]) << 1);
    *i += 2;
    if split == 0 {
        if *i + 2 > bits.len() {
            return TrianglePaint::None;
        }
        let n = u8::from(bits[*i]) | (u8::from(bits[*i + 1]) << 1);
        *i += 2;
        if n == 3 {
            while *i + 4 <= bits.len() {
                *i += 4;
            }
            return TrianglePaint::None;
        }
        return match n {
            1 => TrianglePaint::Enforcer,
            2 => TrianglePaint::Blocker,
            _ => TrianglePaint::None,
        };
    }
    *i += 2;
    let children = usize::from(split) + 1;
    let mut acc = TrianglePaint::None;
    for _ in 0..children {
        acc = acc.or_paint(decode_paint_node(bits, i));
    }
    acc
}

/// Encode a 1-based Bambu filament slot (`1..=255`) into Bambu Studio's
/// `TriangleSelector::serialize` bit-packed hex string for `paint_color`.
///
/// Matches Bambu Studio's exact wire format:
/// - `0` -> `""` (unpainted)
/// - `1` -> `"4"`
/// - `2` -> `"8"`
/// - `3` -> `"0C"`
/// - `4` -> `"1C"`
/// - `17` -> `"EC"`
/// - `18` -> `"0FC"`
pub fn encode_bambu_paint_color(slot: u8) -> String {
    if slot == 0 {
        return String::new();
    }
    let mut nibbles: Vec<u8> = Vec::new();
    match slot {
        1 => nibbles.push(0x4),
        2 => nibbles.push(0x8),
        n => {
            // Leaf (split=0b00) + extended marker (state=0b11) -> nibble 0xC.
            nibbles.push(0xC);
            let mut rem = (n - 3) as u32;
            while rem >= 15 {
                nibbles.push(0xF);
                rem -= 15;
            }
            nibbles.push(rem as u8);
        }
    }
    // Bambu Studio serializes nibbles in reverse order (MSB nibble first).
    let mut out = String::with_capacity(nibbles.len());
    for &nib in nibbles.iter().rev() {
        let ch = match nib & 0xF {
            d @ 0..=9 => (b'0' + d) as char,
            d => (b'A' + (d - 10)) as char,
        };
        out.push(ch);
    }
    out
}

/// Decode a Bambu Studio `paint_color` bit-packed hex string (`"4"`, `"8"`,
/// `"0C"`, `"1C"`, or subdivided multi-nibble trees) into a 1-based filament
/// slot (`Some(1..)`) or `None` when unpainted / invalid.
pub fn decode_bambu_paint_color(s: &str) -> Option<u8> {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return None;
    }
    if !trimmed.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let bits = hex_to_bits(trimmed);
    if bits.len() < 4 {
        return None;
    }
    let mut i = 0;
    let mut counts: BTreeMap<u8, usize> = BTreeMap::new();
    decode_paint_color_node(&bits, &mut i, &mut counts);
    counts
        .into_iter()
        .max_by(|(slot_a, cnt_a), (slot_b, cnt_b)| {
            cnt_a.cmp(cnt_b).then_with(|| slot_b.cmp(slot_a))
        })
        .map(|(slot, _)| slot)
}

fn decode_paint_color_node(bits: &[bool], i: &mut usize, counts: &mut BTreeMap<u8, usize>) {
    if *i + 4 > bits.len() {
        return;
    }
    let split = u8::from(bits[*i]) | (u8::from(bits[*i + 1]) << 1);
    *i += 2;
    if split == 0 {
        let n = u8::from(bits[*i]) | (u8::from(bits[*i + 1]) << 1);
        *i += 2;
        match n {
            0 => {}
            1 | 2 => {
                *counts.entry(n).or_insert(0) += 1;
            }
            3 => {
                let mut total: u32 = 3;
                while *i + 4 <= bits.len() {
                    let nib = u8::from(bits[*i])
                        | (u8::from(bits[*i + 1]) << 1)
                        | (u8::from(bits[*i + 2]) << 2)
                        | (u8::from(bits[*i + 3]) << 3);
                    *i += 4;
                    total += u32::from(nib);
                    if nib < 15 {
                        break;
                    }
                }
                if let Ok(slot) = u8::try_from(total) {
                    if slot > 0 {
                        *counts.entry(slot).or_insert(0) += 1;
                    }
                }
            }
            _ => {}
        }
        return;
    }
    // Non-leaf subdivided triangle: skip 2-bit special_side, decode `split + 1` children.
    if *i + 2 > bits.len() {
        return;
    }
    *i += 2;
    let children = usize::from(split) + 1;
    for _ in 0..children {
        decode_paint_color_node(bits, i, counts);
    }
}

/// One mesh of a [`ModelObject`] (C++ `ModelVolume`).
#[derive(Debug, Clone)]
pub struct ModelVolume {
    pub name: String,
    pub mesh: TriangleMesh,
    pub volume_type: VolumeType,
    /// 3MF resource id of this part (`<part id>`).
    pub part_id: u32,
    /// Extra 4×4 from `metadata key="matrix"` (identity if none).
    pub matrix: Mat4,
    /// `paint_supports` on each triangle (`indices` order). Empty means none.
    pub triangle_support: Vec<TrianglePaint>,
    /// `paint_seam` (`Enforcer` = forced seam, `Blocker` = avoid).
    pub triangle_seam: Vec<TrianglePaint>,
    /// `paint_fuzzy_skin` (`Enforcer`/`Blocker` both mean painted fuzzy).
    pub triangle_fuzzy_skin: Vec<TrianglePaint>,
    /// Raw `paint_color` hex per triangle (MMU; sliced into extra regions).
    pub triangle_color: Vec<String>,
    /// Extra `<metadata key>` on this part (`volume.config` in C++).
    pub config: BTreeMap<String, String>,
    /// UI hide: skipped at slice time.
    pub hidden: bool,
}

impl ModelVolume {
    pub fn model_part(name: impl Into<String>, mesh: TriangleMesh, part_id: u32) -> Self {
        Self {
            name: name.into(),
            mesh,
            volume_type: VolumeType::ModelPart,
            part_id,
            matrix: Mat4::IDENTITY,
            triangle_support: Vec::new(),
            triangle_seam: Vec::new(),
            triangle_fuzzy_skin: Vec::new(),
            triangle_color: Vec::new(),
            config: BTreeMap::new(),
            hidden: false,
        }
    }

    pub fn has_support_paint(&self) -> bool {
        self.triangle_support
            .iter()
            .any(|p| *p != TrianglePaint::None)
    }

    pub fn has_seam_paint(&self) -> bool {
        self.triangle_seam.iter().any(|p| *p != TrianglePaint::None)
    }

    pub fn has_fuzzy_paint(&self) -> bool {
        self.triangle_fuzzy_skin
            .iter()
            .any(|p| *p != TrianglePaint::None)
    }

    pub fn has_color_paint(&self) -> bool {
        self.triangle_color.iter().any(|s| !s.is_empty())
    }

    pub fn has_region_config(&self) -> bool {
        self.config.keys().any(|k| elysian_config::is_region_key(k))
    }

    /// True if `self.config` contains any object-level override key (such as
    /// `enable_support`, `layer_height`, `flow_ratio`, `brim_type`, etc.).
    pub fn has_object_config(&self) -> bool {
        self.config.keys().any(|k| is_known_object_override_key(k))
    }

    /// Parent region settings with this volume's PrintRegion keys applied.
    pub fn region_settings(&self, parent: &SliceSettings) -> SliceSettings {
        let mut out = parent.clone();
        elysian_config::apply_config_pairs(&mut out, &self.config, true);
        out
    }

    /// Parent settings with this volume's object-level keys applied too.
    pub fn object_settings(&self, parent: &SliceSettings) -> SliceSettings {
        let mut out = parent.clone();
        elysian_config::apply_config_pairs(&mut out, &self.config, false);
        out
    }

    /// CPU Clipper path: negatives, support modifiers, paint, region overrides,
    /// or a model part / modifier with its own extruder, PrintRegion, or
    /// object-level (`enable_support`, `layer_height`, `flow_ratio`, …) keys.
    pub fn needs_volume_slice(&self) -> bool {
        self.volume_type.is_negative()
            || self.volume_type.is_support_modifier()
            || self.has_support_paint()
            || self.has_seam_paint()
            || self.has_fuzzy_paint()
            || self.has_color_paint()
            || (self.volume_type.is_modifier()
                && (self.has_region_config() || self.has_object_config()))
            || (self.volume_type.is_model_part()
                && (self.has_region_config() || self.has_object_config()))
    }
}

fn is_known_object_override_key(key: &str) -> bool {
    // Non-metadata keys that affect slicing at the object level.
    !matches!(
        key,
        "name"
            | "matrix"
            | "volume_type"
            | "part_type"
            | "mesh_shared"
            | "source_file"
            | "source_object_id"
            | "source_volume_id"
            | "source_offset_x"
            | "source_offset_y"
            | "source_offset_z"
            | "source_in_inches"
            | "source_in_meters"
            | "face_count"
            | "calibration_type"
            | "calibration_start"
            | "calibration_end"
            | "calibration_step"
    ) && !key.starts_with("source_")
}

#[derive(Debug, Clone)]
pub struct ModelObject {
    pub name: String,
    /// Concatenated [`VolumeType::ModelPart`] meshes (for AABB / GPU / STL).
    pub mesh: TriangleMesh,
    pub volumes: Vec<ModelVolume>,
    pub instances: Vec<Instance>,
    /// 3MF resource id (1 for STL / single-mesh projects).
    pub object_id: u32,
    /// 0-based instance among build items that share [`Self::object_id`].
    pub instance_id: u32,
}

impl ModelObject {
    pub fn new(name: impl Into<String>, mesh: TriangleMesh) -> Self {
        let name = name.into();
        Self {
            volumes: vec![ModelVolume::model_part(name.clone(), mesh.clone(), 1)],
            name,
            mesh,
            instances: vec![Instance::default()],
            object_id: 1,
            instance_id: 0,
        }
    }

    /// Volumes if present, otherwise a single model-part wrapping [`Self::mesh`].
    pub fn volumes_or_mesh(&self) -> Vec<ModelVolume> {
        if self.volumes.is_empty() {
            vec![ModelVolume::model_part(
                self.name.clone(),
                self.mesh.clone(),
                self.object_id.max(1),
            )]
        } else {
            self.volumes.clone()
        }
    }

    /// Union of model-part meshes only (negatives / modifiers omitted).
    pub fn printable_mesh(&self) -> TriangleMesh {
        let volumes = self.volumes_or_mesh();
        let mut out = TriangleMesh::default();
        for vol in &volumes {
            if vol.hidden {
                continue;
            }
            if vol.volume_type.is_model_part() {
                out.append(&vol.mesh);
            }
        }
        out
    }

    pub fn rebuild_printable_mesh(&mut self) {
        self.mesh = self.printable_mesh();
    }

    /// Translate all volumes (and cached mesh) so the object AABB is centered at the origin.
    pub fn center_around_origin(&mut self) {
        let Some(aabb) = self.mesh.aabb() else {
            return;
        };
        let center = (aabb.min + aabb.max) * 0.5;
        let delta = -center;
        self.mesh.translate(delta);
        for vol in &mut self.volumes {
            vol.mesh.translate(delta);
        }
    }

    /// 2D XY convex hull of the printable mesh transformed by `transform`,
    /// clipping any triangles below `z = 0` at the `z = 0` plane (matching
    /// BambuStudio `ModelObject::convex_hull_2d` for sinking objects).
    pub fn convex_hull_2d(&self, transform: Mat4) -> elysian_geom::Polygon {
        let mesh = self.printable_mesh();
        let mut pts = Vec::new();
        for &idx in &mesh.indices {
            let tri = mesh.triangle(idx).map(|v| transform.transform_point3(v));
            let above = [tri[0].z >= 0.0, tri[1].z >= 0.0, tri[2].z >= 0.0];
            if !above[0] && !above[1] && !above[2] {
                continue;
            }
            for k in 0..3 {
                if above[k] {
                    pts.push(elysian_geom::Point::from_mm(
                        f64::from(tri[k].x),
                        f64::from(tri[k].y),
                    ));
                }
                let next = (k + 1) % 3;
                if above[k] != above[next] {
                    let a = tri[k];
                    let b = tri[next];
                    let dz = f64::from(b.z) - f64::from(a.z);
                    if dz.abs() > 1e-12 {
                        let t = -f64::from(a.z) / dz;
                        let x = f64::from(a.x) + t * (f64::from(b.x) - f64::from(a.x));
                        let y = f64::from(a.y) + t * (f64::from(b.y) - f64::from(a.y));
                        pts.push(elysian_geom::Point::from_mm(x, y));
                    }
                }
            }
        }
        elysian_geom::convex_hull(&pts)
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Instance {
    pub offset: Vec3,
    /// Euler XYZ rotation in degrees, applied about the mesh AABB center.
    pub rotation_deg: Vec3,
    pub scale: Vec3,
}

impl Default for Instance {
    fn default() -> Self {
        Self {
            offset: Vec3::ZERO,
            rotation_deg: Vec3::ZERO,
            scale: Vec3::ONE,
        }
    }
}

impl Instance {
    pub fn is_identity(self) -> bool {
        self.offset.abs().max_element() < 1e-6
            && self.rotation_deg.abs().max_element() < 1e-6
            && (self.scale - Vec3::ONE).abs().max_element() < 1e-6
    }

    pub fn transform_matrix(self, pivot: Vec3) -> Mat4 {
        Mat4::from_translation(self.offset)
            * Mat4::from_translation(pivot)
            * Mat4::from_euler(
                EulerRot::XYZ,
                self.rotation_deg.x.to_radians(),
                self.rotation_deg.y.to_radians(),
                self.rotation_deg.z.to_radians(),
            )
            * Mat4::from_scale(self.scale)
            * Mat4::from_translation(-pivot)
    }

    /// Decompose a 3MF affine matrix `m` into an [`Instance`] pivoted at `pivot`
    /// (`m = T(offset) * T(pivot) * R_xyz * S * T(-pivot)`).
    ///
    /// Returns `None` if `m` contains non-orthogonal shear or degenerate zero
    /// scale so callers can fall back to baking `m` directly into vertices.
    pub fn from_matrix_around_pivot(m: Mat4, pivot: Vec3) -> Option<Self> {
        if m.abs_diff_eq(Mat4::IDENTITY, 1e-6) {
            return Some(Self::default());
        }
        let c0 = m.x_axis.truncate();
        let c1 = m.y_axis.truncate();
        let c2 = m.z_axis.truncate();
        let mut sx = c0.length();
        let sy = c1.length();
        let sz = c2.length();
        if !sx.is_finite()
            || !sy.is_finite()
            || !sz.is_finite()
            || sx < 1e-6
            || sy < 1e-6
            || sz < 1e-6
        {
            return None;
        }
        let lin = Mat3::from_cols(c0, c1, c2);
        if lin.determinant() < 0.0 {
            sx = -sx;
        }
        let r0 = c0 / sx;
        let r1 = c1 / sy;
        let r2 = c2 / sz;
        // Reject shear (axes must be mutually orthogonal).
        if r0.dot(r1).abs() > 1e-3 || r1.dot(r2).abs() > 1e-3 || r2.dot(r0).abs() > 1e-3 {
            return None;
        }
        let rot = Mat3::from_cols(r0, r1, r2);
        let (rx, ry, rz) = Quat::from_mat3(&rot).to_euler(EulerRot::XYZ);
        let offset = m.transform_point3(pivot) - pivot;
        let inst = Self {
            offset,
            rotation_deg: Vec3::new(rx.to_degrees(), ry.to_degrees(), rz.to_degrees()),
            scale: Vec3::new(sx, sy, sz),
        };
        // Sanity check reconstruction matches input matrix.
        let rebuilt = inst.transform_matrix(pivot);
        if !rebuilt.abs_diff_eq(m, 1e-3) {
            return None;
        }
        Some(inst)
    }

    /// Rotate / scale about the mesh AABB center, then translate. Does not
    /// mutate `mesh` (paint triangle indices stay valid).
    pub fn apply_to_mesh(&self, mesh: &TriangleMesh) -> TriangleMesh {
        if self.is_identity() {
            return mesh.clone();
        }
        let mut out = mesh.clone();
        let pivot = out
            .aabb()
            .map(|a| (a.min + a.max) * 0.5)
            .unwrap_or(Vec3::ZERO);
        out.transform(self.transform_matrix(pivot));
        if self.scale.x * self.scale.y * self.scale.z < 0.0 {
            for tri in &mut out.indices {
                tri.swap(1, 2);
            }
        }
        out
    }

    /// Transform an AABB by this instance (8 corners). Safe on the UI thread.
    pub fn transform_aabb(self, aabb: elysian_geom::Aabb3) -> elysian_geom::Aabb3 {
        if self.is_identity() {
            return aabb;
        }
        let pivot = (aabb.min + aabb.max) * 0.5;
        let m = self.transform_matrix(pivot);
        let [x0, y0, z0] = [aabb.min.x, aabb.min.y, aabb.min.z];
        let [x1, y1, z1] = [aabb.max.x, aabb.max.y, aabb.max.z];
        let pts = [
            Vec3::new(x0, y0, z0),
            Vec3::new(x1, y0, z0),
            Vec3::new(x0, y1, z0),
            Vec3::new(x1, y1, z0),
            Vec3::new(x0, y0, z1),
            Vec3::new(x1, y0, z1),
            Vec3::new(x0, y1, z1),
            Vec3::new(x1, y1, z1),
        ]
        .map(|p| m.transform_point3(p));
        elysian_geom::Aabb3::from_points(pts).unwrap_or(aabb)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PartPlate {
    pub name: String,
    pub object_indices: Vec<usize>,
    pub locked: bool,
}

impl Model {
    pub fn from_mesh(name: impl Into<String>, mesh: TriangleMesh) -> Self {
        Self {
            objects: vec![ModelObject::new(name, mesh)],
            plates: vec![PartPlate {
                name: "Plate 1".into(),
                object_indices: vec![0],
                locked: false,
            }],
            settings: None,
        }
    }

    pub fn first_mesh(&self) -> Option<&TriangleMesh> {
        self.objects.first().map(|o| &o.mesh)
    }

    /// Concatenate printable meshes after applying instance transforms.
    pub fn merged_mesh(&self) -> Option<TriangleMesh> {
        self.merge_indices(0..self.objects.len())
    }

    /// Object indices on `plate`. A single plate with no matched instances
    /// still yields every object so an id-mismatch cannot hide the mesh.
    pub fn plate_object_indices(&self, plate: usize) -> Vec<usize> {
        match self.plates.get(plate) {
            Some(p) if !p.object_indices.is_empty() => p.object_indices.clone(),
            Some(_) if self.plates.len() == 1 => (0..self.objects.len()).collect(),
            None => (0..self.objects.len()).collect(),
            Some(_) => Vec::new(),
        }
    }

    /// Objects on `plate` (0-based). Missing plate falls back to [`Self::merged_mesh`].
    pub fn mesh_for_plate(&self, plate: usize) -> Option<TriangleMesh> {
        if self.plates.get(plate).is_none() {
            return self.merged_mesh();
        }
        self.merge_indices(self.plate_object_indices(plate))
    }

    /// World-space volumes on `plate` (instance transforms baked into each mesh).
    pub fn world_volumes_for_plate(&self, plate: usize) -> Vec<ModelVolume> {
        let indices = self.plate_object_indices(plate);
        let mut out = Vec::new();
        for i in indices {
            let Some(object) = self.objects.get(i) else {
                continue;
            };
            let volumes = object.volumes_or_mesh();
            let instances = if object.instances.is_empty() {
                vec![Instance::default()]
            } else {
                object.instances.clone()
            };
            for inst in instances {
                for mut vol in volumes.clone() {
                    if vol.hidden {
                        continue;
                    }
                    vol.mesh = inst.apply_to_mesh(&vol.mesh);
                    out.push(vol);
                }
            }
        }
        out
    }

    fn merge_indices(&self, indices: impl IntoIterator<Item = usize>) -> Option<TriangleMesh> {
        let mut out = TriangleMesh::default();
        for i in indices {
            let Some(object) = self.objects.get(i) else {
                continue;
            };
            let base = object.printable_mesh();
            if object.volumes.iter().all(|v| v.hidden) && !object.volumes.is_empty() {
                continue;
            }
            if object.instances.is_empty() {
                out.append(&base);
                continue;
            }
            for inst in &object.instances {
                out.append(&inst.apply_to_mesh(&base));
            }
        }
        if out.indices.is_empty() {
            None
        } else {
            Some(out)
        }
    }

    pub fn selected_instance(&self, object: usize) -> Option<&Instance> {
        self.objects.get(object)?.instances.first()
    }

    pub fn selected_instance_mut(&mut self, object: usize) -> Option<&mut Instance> {
        self.objects.get_mut(object)?.instances.first_mut()
    }
}

/// C++ PrintObjectConfig overlay: object-level keys specified by model parts
/// replace the project settings unless two parts explicitly disagree on the
/// same key. Region keys stay per-volume.
pub fn agreed_object_settings(volumes: &[ModelVolume], parent: &SliceSettings) -> SliceSettings {
    // None = explicit conflict between two volumes for this key.
    let mut agreed: BTreeMap<String, Option<String>> = BTreeMap::new();
    for vol in volumes.iter().filter(|v| v.volume_type.is_model_part()) {
        for (k, v) in vol
            .config
            .iter()
            .filter(|(k, _)| !elysian_config::is_region_key(k))
        {
            match agreed.get(k) {
                None => {
                    agreed.insert(k.clone(), Some(v.clone()));
                }
                Some(Some(prev)) if prev == v => {}
                Some(_) => {
                    agreed.insert(k.clone(), None);
                }
            }
        }
    }
    let pairs: BTreeMap<String, String> = agreed
        .into_iter()
        .filter_map(|(k, v)| v.map(|val| (k, val)))
        .collect();
    let mut out = parent.clone();
    if !pairs.is_empty() {
        elysian_config::apply_config_pairs(&mut out, &pairs, false);
    }
    out
}

pub fn default_settings() -> SliceSettings {
    SliceSettings::default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paint_supports_hex_unsplit() {
        assert_eq!(TrianglePaint::from_hex(""), TrianglePaint::None);
        assert_eq!(TrianglePaint::from_hex("4"), TrianglePaint::Enforcer);
        assert_eq!(TrianglePaint::from_hex("8"), TrianglePaint::Blocker);
        assert_eq!(TrianglePaint::Enforcer.as_hex(), Some("4"));
        assert_eq!(TrianglePaint::Blocker.as_hex(), Some("8"));
    }

    #[test]
    fn region_config_overlays_infill() {
        let mut vol = ModelVolume::model_part("mod", TriangleMesh::default(), 2);
        vol.volume_type = VolumeType::Modifier;
        vol.config
            .insert("sparse_infill_density".into(), "100%".into());
        vol.config.insert("layer_height".into(), "0.08".into());
        assert!(vol.has_region_config());
        assert!(vol.needs_volume_slice());
        let parent = SliceSettings::default();
        let over = vol.region_settings(&parent);
        assert!((over.infill_density - 1.0).abs() < 1e-9);
        assert!((over.layer_height_mm - parent.layer_height_mm).abs() < 1e-9);
    }

    #[test]
    fn model_part_extruder_needs_volume_slice() {
        let mut vol = ModelVolume::model_part("letter", TriangleMesh::default(), 2);
        vol.config.insert("extruder".into(), "3".into());
        assert!(vol.has_region_config());
        assert!(vol.needs_volume_slice());
        let over = vol.region_settings(&SliceSettings::default());
        assert_eq!(over.wall_filament, 3);
        assert_eq!(over.sparse_infill_filament, 3);
        assert_eq!(over.solid_infill_filament, 3);
    }

    #[test]
    fn agreed_object_settings_honor_shared_enable_support() {
        let mut a = ModelVolume::model_part("a", TriangleMesh::default(), 1);
        a.config.insert("enable_support".into(), "0".into());
        a.config.insert("wall_loops".into(), "2".into());
        let parent = SliceSettings {
            enable_support: true,
            wall_loops: 3,
            ..SliceSettings::default()
        };
        let over = agreed_object_settings(&[a.clone()], &parent);
        assert!(!over.enable_support, "C++ object enable_support 0");
        assert_eq!(over.wall_loops, 3, "region keys stay on the volume");
        let mut b = a.clone();
        b.config.insert("enable_support".into(), "1".into());
        let mixed = agreed_object_settings(&[a, b], &parent);
        assert!(
            mixed.enable_support,
            "disagreeing objects keep the project enable_support"
        );
    }

    #[test]
    fn single_plate_with_empty_indices_still_lists_objects() {
        let mut model = Model::from_mesh("belle", TriangleMesh::cube(20.0));
        model.objects[0].object_id = 3;
        model.plates[0].object_indices.clear();
        assert_eq!(model.plate_object_indices(0), vec![0]);
        assert_eq!(model.world_volumes_for_plate(0).len(), 1);
        assert!(model.mesh_for_plate(0).is_some());
    }

    #[test]
    fn empty_second_plate_stays_empty() {
        let mut model = Model::from_mesh("a", TriangleMesh::cube(20.0));
        model
            .objects
            .push(crate::ModelObject::new("b", TriangleMesh::cube(20.0)));
        model.plates[0].object_indices = vec![0];
        model.plates.push(crate::PartPlate {
            name: "Plate 2".into(),
            object_indices: Vec::new(),
            locked: false,
        });
        assert_eq!(model.plate_object_indices(0), vec![0]);
        assert!(model.plate_object_indices(1).is_empty());
        assert!(model.world_volumes_for_plate(1).is_empty());
    }

    #[test]
    fn primitive_meshes_are_manifold_and_bounded() {
        for kind in PrimitiveKind::ALL {
            let size = kind.default_size_mm();
            let mesh = primitive_mesh(kind, size);
            assert!(!mesh.indices.is_empty(), "{kind:?} has triangles");
            assert!(
                is_mesh_manifold(&mesh),
                "{kind:?} must be closed edge-manifold"
            );
            assert!(
                mesh_signed_volume(&mesh) > 1.0,
                "{kind:?} must have positive outward volume, got {}",
                mesh_signed_volume(&mesh)
            );
            let aabb = mesh.aabb().expect("non-empty aabb");
            assert!(aabb.min.z.abs() < 1e-3, "{kind:?} min z {}", aabb.min.z);
            let expected_h = if kind == PrimitiveKind::Disc {
                (size * 0.15).max(1.0)
            } else {
                size
            };
            assert!(
                (aabb.size().z - expected_h).abs() < 0.05,
                "{kind:?} height {} vs {expected_h}",
                aabb.size().z
            );
            assert!(
                (aabb.size().x - size).abs() < 0.5 && (aabb.size().y - size).abs() < 0.5,
                "{kind:?} xy size {:?}",
                aabb.size()
            );
        }
    }

    #[test]
    fn planar_cut_splits_cube_and_cylinder_into_two_closed_halves() {
        for kind in [PrimitiveKind::Cube, PrimitiveKind::Cylinder] {
            let mesh = primitive_mesh(kind, 20.0);
            let orig_vol = mesh_signed_volume(&mesh);
            let cut = cut_mesh_at_z(&mesh, 8.0);
            assert!(cut.cut_segments >= 4, "{kind:?} cap segments");
            let lo = cut.lower.expect("lower half");
            let hi = cut.upper.expect("upper half");
            assert!(is_mesh_manifold(&lo), "{kind:?} lower must be manifold");
            assert!(is_mesh_manifold(&hi), "{kind:?} upper must be manifold");
            let lo_aabb = lo.aabb().unwrap();
            let hi_aabb = hi.aabb().unwrap();
            assert!((lo_aabb.min.z - 0.0).abs() < 1e-3);
            assert!((lo_aabb.max.z - 8.0).abs() < 1e-3);
            assert!((hi_aabb.min.z - 8.0).abs() < 1e-3);
            assert!((hi_aabb.max.z - 20.0).abs() < 1e-3);
            let sum_vol = mesh_signed_volume(&lo) + mesh_signed_volume(&hi);
            assert!(
                (sum_vol - orig_vol).abs() / orig_vol < 1e-3,
                "{kind:?} volume conservation: {sum_vol} vs {orig_vol}"
            );
        }
    }

    #[test]
    fn planar_cut_handles_legacy_cube_winding() {
        let mesh = TriangleMesh::cube(20.0);
        let cut = cut_mesh_at_z(&mesh, 10.0);
        let lo = cut.lower.expect("lower");
        let hi = cut.upper.expect("upper");
        assert!(is_mesh_manifold(&lo));
        assert!(is_mesh_manifold(&hi));
        assert!((lo.aabb().unwrap().size().z - 10.0).abs() < 1e-3);
        assert!((hi.aabb().unwrap().size().z - 10.0).abs() < 1e-3);
    }

    #[test]
    fn connected_component_split_separates_disjoint_shells() {
        let mut combined = primitive_mesh(PrimitiveKind::Cube, 10.0);
        let mut second = primitive_mesh(PrimitiveKind::Cylinder, 10.0);
        second.translate(Vec3::new(30.0, 0.0, 0.0));
        combined.append(&second);

        let comps = split_mesh_connected_components(&combined);
        assert_eq!(comps.len(), 2);
        assert!(comps.iter().all(is_mesh_manifold));

        let mut model = Model::from_mesh("duo", combined.clone());
        let ids = model.split_to_objects(0, 0);
        assert_eq!(ids.len(), 2);
        assert_eq!(model.objects.len(), 2);
        assert_eq!(model.plates[0].object_indices, vec![0, 1]);

        let mut model2 = Model::from_mesh("duo_parts", combined);
        let parts = model2.split_to_parts(0);
        assert_eq!(parts, 2);
        assert_eq!(model2.objects[0].volumes.len(), 2);
    }

    #[test]
    fn model_crud_clone_delete_modifiers_and_plates() {
        let bed = elysian_config::BedShape::square(256.0);
        let mut model = Model::from_mesh("base", primitive_mesh(PrimitiveKind::Cube, 20.0));
        model.place_on_bed_if_needed(&bed);

        let cyl = model.add_primitive(0, PrimitiveKind::Cylinder, 16.0, &bed);
        assert_eq!(cyl, 1);
        assert_eq!(model.objects.len(), 2);

        let cloned = model.clone_object(0, 0, &bed).expect("clone");
        assert_eq!(cloned, 2);
        assert_eq!(model.objects.len(), 3);
        let a0 = model.objects[0].instances[0]
            .apply_to_mesh(&model.objects[0].mesh)
            .aabb()
            .unwrap();
        let a2 = model.objects[2].instances[0]
            .apply_to_mesh(&model.objects[2].mesh)
            .aabb()
            .unwrap();
        let overlap = a0.min.x < a2.max.x
            && a2.min.x < a0.max.x
            && a0.min.y < a2.max.y
            && a2.min.y < a0.max.y;
        assert!(!overlap, "cloned object should not overlap source");

        let mod_vi = model
            .add_modifier_volume(0, PrimitiveKind::Cube, 10.0)
            .unwrap();
        let neg_vi = model
            .add_negative_volume(0, PrimitiveKind::Sphere, 8.0)
            .unwrap();
        assert_eq!(
            model.objects[0].volumes[mod_vi].volume_type,
            VolumeType::Modifier
        );
        assert_eq!(
            model.objects[0].volumes[neg_vi].volume_type,
            VolumeType::Negative
        );
        assert!(model.delete_volume(0, neg_vi));
        assert!(!model.delete_volume(0, 0), "cannot delete last model part");

        let p2 = model.add_plate(None);
        assert_eq!(p2, 1);
        assert!(model.move_object_to_plate(2, p2));
        assert_eq!(model.plate_object_indices(p2), vec![2]);
        assert!(model.delete_plate(p2));
        assert_eq!(model.plates.len(), 1);
        assert_eq!(
            model.objects.len(),
            2,
            "exclusive object on deleted plate removed"
        );
        assert!(!model.delete_plate(0), "cannot delete last plate");

        assert!(model.delete_object(1));
        assert_eq!(model.objects.len(), 1);
        assert_eq!(model.plate_object_indices(0), vec![0]);
    }

    #[test]
    fn undo_redo_round_trip_restores_objects_and_overrides() {
        let bed = elysian_config::BedShape::square(256.0);
        let mut model = Model::from_mesh("cube", primitive_mesh(PrimitiveKind::Cube, 20.0));
        let mut history = UndoStack::default();

        history.push("Add sphere", &model, 0, 0, 0);
        let sp = model.add_primitive(0, PrimitiveKind::Sphere, 20.0, &bed);
        assert_eq!(model.objects.len(), 2);

        history.push("Override infill", &model, 0, sp, 0);
        model.objects[sp].volumes[0]
            .config
            .insert("sparse_infill_density".into(), "50%".into());

        assert!(history.can_undo());
        assert!(!history.can_redo());

        let snap1 = history.undo(&model, 0, sp, 0).expect("undo override");
        model = snap1.model;
        assert!(!model.objects[1].volumes[0]
            .config
            .contains_key("sparse_infill_density"));
        assert!(history.can_redo());

        let snap2 = history.undo(&model, 0, 1, 0).expect("undo add");
        model = snap2.model;
        assert_eq!(model.objects.len(), 1);

        let redo1 = history.redo(&model, 0, 0, 0).expect("redo add");
        model = redo1.model;
        assert_eq!(model.objects.len(), 2);

        let redo2 = history.redo(&model, 0, 1, 0).expect("redo override");
        model = redo2.model;
        assert_eq!(
            model.objects[1].volumes[0]
                .config
                .get("sparse_infill_density")
                .map(String::as_str),
            Some("50%")
        );
    }

    #[test]
    fn measure_and_layer_height_profile_round_trip() {
        let m = Measurement::between(Vec3::new(0.0, 0.0, 0.0), Vec3::new(3.0, 4.0, 12.0));
        assert!((m.distance_mm - 13.0).abs() < 1e-4);
        assert!((m.horizontal_mm - 5.0).abs() < 1e-4);
        assert_eq!(m.delta, Vec3::new(3.0, 4.0, 12.0));

        let mesh = primitive_mesh(PrimitiveKind::Cube, 20.0);
        let (pt, snapped) = ray_pick_point(&mesh, Vec3::new(-9.9, -9.9, 50.0), Vec3::NEG_Z, 1.0)
            .expect("hit top face");
        assert!(snapped);
        assert!((pt - Vec3::new(-10.0, -10.0, 20.0)).length() < 1e-3);

        let mut obj = ModelObject::new("part", mesh);
        assert!(obj.layer_height_profile().is_none());
        let profile = LayerHeightProfile::from_knots(
            vec![
                LayerHeightKnot {
                    z_mm: 0.0,
                    height_mm: 0.2,
                },
                LayerHeightKnot {
                    z_mm: 10.0,
                    height_mm: 0.1,
                },
                LayerHeightKnot {
                    z_mm: 20.0,
                    height_mm: 0.24,
                },
            ],
            0.35,
            1.5,
        );
        obj.set_layer_height_profile(Some(&profile));
        let loaded = obj.layer_height_profile().expect("stored profile");
        assert_eq!(loaded.knots.len(), 3);
        assert!((loaded.height_at(5.0, 0.07, 0.3, 0.2) - 0.15).abs() < 1e-4);
        obj.set_layer_height_profile(None);
        assert!(obj.layer_height_profile().is_none());
    }

    #[test]
    fn bambu_paint_color_codec_round_trips() {
        assert_eq!(encode_bambu_paint_color(0), "");
        assert_eq!(decode_bambu_paint_color(""), None);
        assert_eq!(encode_bambu_paint_color(1), "4");
        assert_eq!(encode_bambu_paint_color(2), "8");
        assert_eq!(encode_bambu_paint_color(3), "0C");
        assert_eq!(encode_bambu_paint_color(4), "1C");
        assert_eq!(encode_bambu_paint_color(17), "EC");
        assert_eq!(encode_bambu_paint_color(18), "0FC");
        for slot in 1..=32u8 {
            let hex = encode_bambu_paint_color(slot);
            assert_eq!(
                decode_bambu_paint_color(&hex),
                Some(slot),
                "round-trip failed for slot {slot} ({hex})"
            );
        }
    }

    #[test]
    fn object_level_overrides_trigger_volume_slice_and_survive_multi_object_plate() {
        let mut a = ModelVolume::model_part("a", TriangleMesh::cube(20.0), 1);
        a.config.insert("enable_support".into(), "1".into());
        a.config.insert("layer_height".into(), "0.12".into());
        assert!(a.has_object_config());
        assert!(
            a.needs_volume_slice(),
            "enable_support / layer_height must trigger volume slice"
        );

        let b = ModelVolume::model_part("b", TriangleMesh::cube(20.0), 2);
        let parent = SliceSettings {
            enable_support: false,
            layer_height_mm: 0.20,
            ..SliceSettings::default()
        };
        let merged = agreed_object_settings(&[a, b], &parent);
        assert!(
            merged.enable_support,
            "unconfigured sibling object must not drop enable_support override"
        );
        assert!((merged.layer_height_mm - 0.12).abs() < 1e-6);
    }

    #[test]
    fn instance_matrix_round_trip_around_pivot() {
        let pivot = Vec3::new(10.0, 12.0, 8.0);
        let orig = Instance {
            offset: Vec3::new(45.5, -22.25, 3.0),
            rotation_deg: Vec3::new(15.0, -25.0, 42.0),
            scale: Vec3::new(1.25, 0.8, 1.5),
        };
        let m = orig.transform_matrix(pivot);
        let back = Instance::from_matrix_around_pivot(m, pivot).expect("decomposable");
        assert!((back.offset - orig.offset).length() < 1e-3);
        assert!((back.rotation_deg - orig.rotation_deg).length() < 1e-2);
        assert!((back.scale - orig.scale).length() < 1e-3);
        assert!(back.transform_matrix(pivot).abs_diff_eq(m, 1e-3));
    }

    #[test]
    fn calibration_builders_produce_parametric_geometry_and_metadata() {
        let pa = build_pa_calibration(0.0, 0.08, 0.02);
        assert_eq!(pa.z_bands.len(), 5);
        assert!(pa.z_bands[0].gcode.contains("M900 K0.000"));
        assert!(pa.z_bands[4].gcode.contains("M900 K0.080"));
        assert!(pa.layer_change_gcode.contains("M900 K0.040"));
        assert!(pa.model.objects[0].mesh.indices.len() > 100);
        assert!(mesh_signed_volume(&pa.model.objects[0].mesh) > 100.0);

        let flow1 = build_flow_rate_coupons(1, 0.98);
        assert_eq!(flow1.model.objects.len(), 9);
        assert!(flow1.model.objects[0].volumes[0]
            .config
            .contains_key("flow_ratio"));
        assert!(flow1.model.objects[0].volumes[0].needs_volume_slice());

        let flow2 = build_flow_rate_coupons(2, 1.0);
        assert_eq!(flow2.model.objects.len(), 10);

        let vol = build_max_volumetric_tower(5.0, 20.0, 2.5);
        assert_eq!(vol.z_bands.len(), 7);
        assert!(vol.layer_change_gcode.contains("M220"));
        assert!(vol.model.objects[0].mesh.indices.len() > 200);

        let temp = build_temp_tower(230, 190, 10);
        assert_eq!(temp.z_bands.len(), 5);
        assert_eq!(temp.z_bands[0].gcode, "M104 S230");
        assert_eq!(temp.z_bands[4].gcode, "M104 S190");
        assert!(temp.layer_change_gcode.contains("M104 S210"));
        assert!(temp.model.objects[0].mesh.indices.len() > 400);

        let ret = build_retraction_towers(0.2, 1.2, 0.2);
        assert_eq!(ret.z_bands.len(), 6);
        assert!(ret.z_bands[0].gcode.contains("M207 S0.20"));
        assert!(ret.model.objects[0].mesh.indices.len() > 400);
    }
}
