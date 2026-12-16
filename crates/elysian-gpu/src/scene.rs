//! iced `shader::Program`: Z-up bed, mesh, and orbit camera on Vulkan.

pub use crate::camera::{CameraView, OrbitCamera};

use elysian_config::{BedRect, BedShape};
use elysian_geom::{Aabb3, Bvh, TriangleMesh};
use elysian_preview::{
    ColorLegend, ColorScheme, PreviewVisibility, SliceRange, SliceSummary, ToolpathBuffer,
};
use glam::{Mat4, Vec3};
use iced::mouse;
use iced::wgpu;
use iced::widget::shader::{self, Viewport};
use iced::{Event, Rectangle};
use rayon::prelude::*;
use std::hash::{Hash, Hasher};
use std::ops::Range;
use std::sync::{Arc, Mutex};

use crate::toolpath_mesh::{ToolpathDrawRanges, ToolpathGpuMesh};

pub const BED_MM: f32 = 256.0;
const PLASTIC: [f32; 3] = [0.93, 0.42, 0.18];
const PAINT_ENFORCER: [f32; 3] = [0.22, 0.86, 0.38];
const PAINT_BLOCKER: [f32; 3] = [0.92, 0.22, 0.28];
const BED: [f32; 3] = [0.16, 0.17, 0.20];
const GRID: [f32; 3] = [0.28, 0.32, 0.38];
const EXCLUDE: [f32; 3] = [0.765, 0.769, 0.769];
/// Studio `hotbed.fs`: `mix(color, WHITE, 0.3333)` on the exclusive nozzle band.
const LEFT_ONLY: [f32; 3] = studio_exclusive_tint(BED);
const RIGHT_ONLY: [f32; 3] = studio_exclusive_tint(BED);
/// Studio `left_extruder_only_area.svg` fill `#C0C0C0`.
const NOZZLE_CAPTION: [f32; 3] = [0.753, 0.753, 0.753];
/// Below the cube resting on z=0, above the PEI fill, so lines cannot pierce the solid.
const GRID_Z: f32 = -0.02;
const AXIS_X: [f32; 3] = [0.92, 0.25, 0.22];
const AXIS_Y: [f32; 3] = [0.28, 0.82, 0.32];
const AXIS_Z: [f32; 3] = [0.28, 0.48, 0.95];
const AXIS_ACTIVE: [f32; 3] = [1.0, 0.92, 0.22];
const CUT_PLANE_COLOR: [f32; 3] = [0.16, 0.86, 0.72];
const MEASURE_COLOR: [f32; 3] = [0.22, 0.92, 0.98];
const SELECT_OUTLINE: [f32; 3] = [0.32, 0.96, 0.62];
const MODIFIER_TINT: [f32; 3] = [0.20, 0.78, 0.88];
const NEGATIVE_TINT: [f32; 3] = [0.92, 0.24, 0.30];
const SUPPORT_ENFORCER_TINT: [f32; 3] = [0.22, 0.86, 0.38];
const SUPPORT_BLOCKER_TINT: [f32; 3] = [0.94, 0.32, 0.22];
const NOZZLE_BRASS: [f32; 3] = [0.88, 0.70, 0.28];
const TOOLHEAD_BODY: [f32; 3] = [0.24, 0.27, 0.32];

const SAMPLE_COUNT: u32 = 4;
/// `Vertex` is three `vec3`s (36 bytes). One wgpu buffer cannot exceed
/// `max_buffer_size` (256 MiB on many adapters); huge meshes are split into
/// several buffers / draw calls instead of dropping triangles.
const VERTEX_STRIDE: u64 = 36;
const DEFAULT_MAX_BUFFER_BYTES: u64 = 256 * 1024 * 1024;
pub(crate) const CHUNK_VERTS: usize = ((DEFAULT_MAX_BUFFER_BYTES / VERTEX_STRIDE / 3) * 3) as usize;
const RT_TRI_LIMIT: usize = 200_000;
/// Cache-miss retessellate cap so a huge unshaded mesh cannot stall the UI thread.
const UI_RETESS_TRIS: usize = 16_384;

/// Blit the ray-traced image only for chrome-only views. Meshlets always
/// Fast-raster so they write depth (bed grid cannot show through the cube)
/// and a late `rt.is_ready()` cannot replace the model with an empty bed.
fn viewport_blits_rt(
    realistic: bool,
    rt_ready: bool,
    rt_instance_count: usize,
    meshlet_verts: u32,
) -> bool {
    meshlet_verts == 0 && realistic && rt_ready && rt_instance_count > 1
}

fn gizmo_primitive_state() -> wgpu::PrimitiveState {
    wgpu::PrimitiveState {
        topology: wgpu::PrimitiveTopology::TriangleList,
        cull_mode: Some(wgpu::Face::Back),
        front_face: wgpu::FrontFace::Ccw,
        ..Default::default()
    }
}

const fn studio_exclusive_tint(bed: [f32; 3]) -> [f32; 3] {
    const K: f32 = 1.0 / 3.0;
    [
        bed[0] * (1.0 - K) + K,
        bed[1] * (1.0 - K) + K,
        bed[2] * (1.0 - K) + K,
    ]
}

fn msaa_state() -> wgpu::MultisampleState {
    wgpu::MultisampleState {
        count: SAMPLE_COUNT,
        mask: !0,
        alpha_to_coverage_enabled: false,
    }
}

/// Prepare-tab pointer mode. Right-drag orbits; middle-drag pans.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PlaterTool {
    #[default]
    Orbit,
    Move,
    Rotate,
    Scale,
    LayOnFace,
}

impl PlaterTool {
    fn is_transform_drag(self) -> bool {
        matches!(self, Self::Move | Self::Rotate | Self::Scale)
    }

    pub fn needs_gizmo(self) -> bool {
        matches!(
            self,
            Self::Move | Self::Rotate | Self::Scale | Self::LayOnFace
        )
    }
}

/// Selection AABB used as the XYZ origin. Shaft length is screen-constant.
#[derive(Debug, Clone, Copy)]
pub struct AxisGizmo {
    pub origin: Vec3,
    pub half: Vec3,
    pub axis_len: f32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GizmoAxis {
    X,
    Y,
    Z,
}

impl AxisGizmo {
    pub fn pick_axis(self, origin: Vec3, dir: Vec3) -> Option<GizmoAxis> {
        self.pick_axis_for_tool(PlaterTool::Move, origin, dir)
    }

    /// Pick the gizmo axis matching `tool` (shafts/handles for Move/Scale,
    /// orthogonal circular rings for Rotate).
    pub fn pick_axis_for_tool(
        self,
        tool: PlaterTool,
        origin: Vec3,
        dir: Vec3,
    ) -> Option<GizmoAxis> {
        let dir = dir.normalize_or_zero();
        if dir.length_squared() < 1e-12 {
            return None;
        }
        if tool == PlaterTool::Rotate {
            let radius = self.axis_len * 0.88;
            let band = (radius * 0.16).clamp(2.5, 10.0);
            let mut best = f32::MAX;
            let mut hit = None;
            for (axis, normal) in [
                (GizmoAxis::X, Vec3::X),
                (GizmoAxis::Y, Vec3::Y),
                (GizmoAxis::Z, Vec3::Z),
            ] {
                let denom = dir.dot(normal);
                if denom.abs() < 1e-4 {
                    continue;
                }
                let t = (self.origin - origin).dot(normal) / denom;
                if t <= 0.0 || t >= best {
                    continue;
                }
                let p = origin + dir * t;
                let d = (p - self.origin).length();
                if (d - radius).abs() <= band {
                    best = t;
                    hit = Some(axis);
                }
            }
            if hit.is_some() {
                return hit;
            }
        }
        let inv = Vec3::new(
            if dir.x.abs() > 1e-8 {
                1.0 / dir.x
            } else {
                f32::INFINITY
            },
            if dir.y.abs() > 1e-8 {
                1.0 / dir.y
            } else {
                f32::INFINITY
            },
            if dir.z.abs() > 1e-8 {
                1.0 / dir.z
            } else {
                f32::INFINITY
            },
        );
        let mut best = f32::MAX;
        let mut hit = None;
        for (axis, unit) in [
            (GizmoAxis::X, Vec3::X),
            (GizmoAxis::Y, Vec3::Y),
            (GizmoAxis::Z, Vec3::Z),
        ] {
            let len = self.axis_len;
            let radius = (len * 0.08).clamp(2.0, 10.0);
            let tip = self.origin + unit * len;
            let aabb = Aabb3 {
                min: self.origin.min(tip) - Vec3::splat(radius),
                max: self.origin.max(tip) + Vec3::splat(radius),
            };
            if aabb.intersects_ray(origin, inv) {
                let t = (self.origin - origin).dot(dir);
                if t > 0.0 && t < best {
                    best = t;
                    hit = Some(axis);
                }
            }
        }
        hit
    }
}

/// Project a screen-space pointer drag (`prev_ndc -> cur_ndc`) onto the active
/// world axis (`X`/`Y`/`Z`, or uniform diagonal when `None`) to produce a smooth
/// multiplicative scale factor.
pub fn scale_drag_factor(
    camera: &OrbitCamera,
    origin: Vec3,
    axis: Option<GizmoAxis>,
    prev_ndc: (f32, f32),
    cur_ndc: (f32, f32),
    aspect: f32,
) -> f32 {
    let delta = glam::Vec2::new(cur_ndc.0 - prev_ndc.0, cur_ndc.1 - prev_ndc.1);
    let Some(axis) = axis else {
        let scalar = (delta.x + delta.y * 0.6) * 0.9;
        return (1.0 + scalar).clamp(0.5, 1.5);
    };
    let unit = match axis {
        GizmoAxis::X => Vec3::X,
        GizmoAxis::Y => Vec3::Y,
        GizmoAxis::Z => Vec3::Z,
    };
    let vp = camera.perspective(aspect.max(0.1)) * camera.view_matrix();
    let p0 = vp.project_point3(origin);
    let p1 = vp.project_point3(origin + unit * 10.0);
    let screen_axis = glam::Vec2::new(p1.x - p0.x, p1.y - p0.y);
    let len = screen_axis.length();
    let projected = if len > 1e-4 {
        delta.dot(screen_axis / len)
    } else if axis == GizmoAxis::Z {
        delta.y
    } else {
        delta.x
    };
    (1.0 + projected * 1.1).clamp(0.5, 1.5)
}

/// Semantic volume role for distinct viewport shading (filament solid vs
/// translucent modifier / negative / support volume).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum SolidKind {
    #[default]
    ModelPart,
    Modifier,
    Negative,
    SupportEnforcer,
    SupportBlocker,
}

impl SolidKind {
    pub fn is_translucent(self) -> bool {
        !matches!(self, Self::ModelPart)
    }
}

/// Visual presentation descriptor for a [`SceneSolid`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SolidStyle {
    pub color: [f32; 3],
    pub selected: bool,
    pub kind: SolidKind,
}

impl Default for SolidStyle {
    fn default() -> Self {
        Self {
            color: PLASTIC,
            selected: false,
            kind: SolidKind::ModelPart,
        }
    }
}

/// 3D Measurement pins + connecting segment overlay.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MeasureOverlay {
    pub point_a: Vec3,
    pub point_b: Option<Vec3>,
}

/// 3D Spherical paint brush cursor rendered at the hovered surface hit point.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BrushCursor {
    pub center: Vec3,
    pub normal: Vec3,
    pub radius_mm: f32,
    pub color: [f32; 3],
}

/// Continuous paint stroke phase emitted on left-drag when `paint_stroke_mode` is active.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaintStrokePhase {
    Start,
    Move,
    End,
}

type GpuVertexChunks = Arc<[(Arc<[Vertex]>, Aabb3)]>;

/// One printable volume in world space, clustered for Fast raster.
#[derive(Debug, Clone)]
pub struct SceneSolid {
    pub mesh: TriangleMesh,
    pub meshlets: Vec<crate::meshlet::Meshlet>,
    pub color: [f32; 3],
    pub selected: bool,
    pub kind: SolidKind,
    /// Live GPU model matrix (updated during drag without rebuilding vertices).
    pub transform: Mat4,
    gpu_chunks: Option<GpuVertexChunks>,
}

impl SceneSolid {
    pub fn from_mesh(mesh: TriangleMesh) -> Self {
        Self {
            mesh,
            meshlets: Vec::new(),
            color: PLASTIC,
            selected: false,
            kind: SolidKind::ModelPart,
            transform: Mat4::IDENTITY,
            gpu_chunks: None,
        }
    }

    pub fn with_color(mut self, color: [f32; 3]) -> Self {
        self.color = color;
        self
    }

    pub fn with_kind(mut self, kind: SolidKind) -> Self {
        self.kind = kind;
        self
    }

    pub fn with_selected(mut self, selected: bool) -> Self {
        self.selected = selected;
        self
    }

    pub fn with_transform(mut self, transform: Mat4) -> Self {
        self.transform = transform;
        self
    }

    pub fn clusterize(&mut self) {
        self.meshlets = crate::meshlet::clusterize(&self.mesh);
    }

    fn effective_color(&self) -> [f32; 3] {
        match self.kind {
            SolidKind::ModelPart => self.color,
            SolidKind::Modifier => MODIFIER_TINT,
            SolidKind::Negative => NEGATIVE_TINT,
            SolidKind::SupportEnforcer => SUPPORT_ENFORCER_TINT,
            SolidKind::SupportBlocker => SUPPORT_BLOCKER_TINT,
        }
    }
}

/// GPU-ready solids built off the UI thread (meshlets + lit vertices + pick BVH).
#[derive(Debug, Clone)]
pub struct ShadedSolids {
    solids: Vec<SceneSolid>,
    mesh: TriangleMesh,
    pick_bvh: Option<Bvh>,
    packed: CachedGpuMesh,
    /// Object-space AABBs (meshlet unions) for UI gizmos — no vertex walks.
    pub local_aabbs: Vec<Aabb3>,
}

impl ShadedSolids {
    pub fn triangle_count(&self) -> usize {
        self.mesh.indices.len()
    }
}

#[derive(Debug)]
pub struct ViewportScene {
    pub adapter_label: String,
    pub camera: OrbitCamera,
    pub mesh: TriangleMesh,
    pub toolpaths: ToolpathBuffer,
    pub preview_min_layer: u32,
    pub preview_layer: u32,
    pub preview_vertices: u32,
    pub preview_max_move_in_layer: Option<u32>,
    pub preview_color_scheme: ColorScheme,
    pub preview_visibility: PreviewVisibility,
    pub hide_infill: bool,
    pub hide_support: bool,
    /// Toggle between 3D volumetric extruded tubes (`true`) and thin crisp lines (`false`).
    pub volumetric_tubes: bool,
    /// Render the 3D nozzle/toolhead indicator at the active playback move endpoint.
    pub show_toolhead: bool,
    /// Show the build-plate 10 mm grid lines.
    pub show_grid: bool,
    pub bed_mm: f32,
    pub bed: BedShape,
    /// Keep the solid mesh visible (paint overlay / no toolpaths).
    pub keep_solid: bool,
    pub paint_overlay: Vec<(usize, [f32; 3])>,
    pub tool: PlaterTool,
    pub gizmo: Option<AxisGizmo>,
    /// Active or hovered gizmo axis highlighted in bright yellow-gold.
    pub active_gizmo_axis: Option<GizmoAxis>,
    /// Translucent horizontal cutting plane Z height (mm) when Cut tool is active.
    pub cut_plane_z: Option<f32>,
    /// 3D Measurement pin markers + connecting segment when Measure tool is active.
    pub measure_overlay: Option<MeasureOverlay>,
    /// 3D Spherical paint brush cursor at the hovered surface hit point.
    pub paint_brush_cursor: Option<BrushCursor>,
    /// When true, left-drag emits continuous `ViewportEvent::PaintStroke` instead of orbiting.
    pub paint_stroke_mode: bool,
    /// When true, left-click emits `ViewportEvent::Click` for Measure picking instead of object selection.
    pub measure_mode: bool,
    /// Per-volume world meshes (not flattened).
    pub solids: Vec<SceneSolid>,
    /// Hardware `ray_query` shading when the iced device has RT.
    pub realistic: bool,
    pub viewport_height: f32,
    pick_bvh: Option<Bvh>,
    gpu: Mutex<Option<CachedGpuMesh>>,
    toolpath_gpu: Mutex<Option<CachedToolpathGpu>>,
}

#[derive(Clone, Debug)]
struct CachedToolpathGpu {
    geom_key: u64,
    color_key: u64,
    mesh: Arc<ToolpathGpuMesh>,
}

#[derive(Clone, Copy, Debug)]
struct MeshletDraw {
    start: u32,
    count: u32,
    aabb: Aabb3,
    solid_index: usize,
    translucent: bool,
}

#[derive(Clone, Debug)]
struct CachedGpuMesh {
    key: u64,
    solid: Arc<[Arc<[Vertex]>]>,
    lines: Arc<[Vertex]>,
    #[allow(dead_code)]
    gizmos: Arc<[Vertex]>,
    labels: Arc<[crate::label::LabelVertex]>,
    meshlets: Arc<[MeshletDraw]>,
    bed_verts: u32,
    overlay_start: u32,
    overlay_count: u32,
    rt_positions: Arc<[[f32; 4]]>,
    rt_indices: Arc<[u32]>,
    rt_instances: Arc<[crate::rt::RtInstance]>,
}

impl Default for ViewportScene {
    fn default() -> Self {
        Self::with_cube(String::new())
    }
}

impl ViewportScene {
    pub fn with_cube(adapter_label: String) -> Self {
        Self::with_cube_on_bed(adapter_label, BED_MM)
    }

    pub fn with_cube_on_bed(adapter_label: String, bed_mm: f32) -> Self {
        let bed = BedShape::square(bed_mm.clamp(80.0, 512.0));
        let bed_mm = bed.orbit_mm();
        let mut scene = Self {
            adapter_label,
            camera: OrbitCamera::looking_at_center(
                Vec3::new(bed.center().0, bed.center().1, 0.0),
                bed_mm,
            ),
            mesh: TriangleMesh::cube(20.0),
            toolpaths: ToolpathBuffer::default(),
            preview_min_layer: 0,
            preview_layer: 0,
            preview_vertices: 0,
            preview_max_move_in_layer: None,
            preview_color_scheme: ColorScheme::LineType,
            preview_visibility: PreviewVisibility::default(),
            hide_infill: false,
            hide_support: false,
            volumetric_tubes: true,
            show_toolhead: true,
            show_grid: true,
            bed_mm,
            bed,
            keep_solid: false,
            paint_overlay: Vec::new(),
            tool: PlaterTool::Orbit,
            gizmo: None,
            active_gizmo_axis: None,
            cut_plane_z: None,
            measure_overlay: None,
            paint_brush_cursor: None,
            paint_stroke_mode: false,
            measure_mode: false,
            solids: {
                let mut solid = SceneSolid::from_mesh(TriangleMesh::cube(20.0));
                solid.clusterize();
                vec![solid]
            },
            realistic: true,
            viewport_height: 800.0,
            pick_bvh: None,
            gpu: Mutex::new(None),
            toolpath_gpu: Mutex::new(None),
        };
        scene.pack_gpu();
        scene
    }

    fn packing_scene(bed: BedShape) -> Self {
        let bed_mm = bed.orbit_mm();
        Self {
            adapter_label: String::new(),
            camera: OrbitCamera::looking_at_center(
                Vec3::new(bed.center().0, bed.center().1, 0.0),
                bed_mm,
            ),
            mesh: TriangleMesh::default(),
            toolpaths: ToolpathBuffer::default(),
            preview_min_layer: 0,
            preview_layer: 0,
            preview_vertices: 0,
            preview_max_move_in_layer: None,
            preview_color_scheme: ColorScheme::LineType,
            preview_visibility: PreviewVisibility::default(),
            hide_infill: false,
            hide_support: false,
            volumetric_tubes: true,
            show_toolhead: true,
            show_grid: true,
            bed_mm,
            bed,
            keep_solid: true,
            paint_overlay: Vec::new(),
            tool: PlaterTool::Orbit,
            gizmo: None,
            active_gizmo_axis: None,
            cut_plane_z: None,
            measure_overlay: None,
            paint_brush_cursor: None,
            paint_stroke_mode: false,
            measure_mode: false,
            solids: Vec::new(),
            realistic: false,
            viewport_height: 800.0,
            pick_bvh: None,
            gpu: Mutex::new(None),
            toolpath_gpu: Mutex::new(None),
        }
    }

    pub fn set_bed_mm(&mut self, bed_mm: f32) {
        self.set_bed_shape(BedShape::square(bed_mm));
    }

    pub fn set_bed_shape(&mut self, bed: BedShape) {
        self.bed = bed;
        self.bed_mm = self.bed.orbit_mm();
        let (cx, cy) = self.bed.center();
        self.camera = OrbitCamera::looking_at_center(Vec3::new(cx, cy, 0.0), self.bed_mm);
        self.invalidate_gpu();
    }

    /// Replace the solid mesh in world space. Does not recenter or move the camera.
    pub fn set_mesh(&mut self, mesh: TriangleMesh) {
        self.solids = vec![SceneSolid::from_mesh(mesh.clone())];
        self.mesh = mesh;
        self.toolpaths = ToolpathBuffer::default();
        self.preview_min_layer = 0;
        self.preview_layer = 0;
        self.preview_vertices = 0;
        self.preview_max_move_in_layer = None;
        self.paint_overlay.clear();
        self.pick_bvh = None;
        self.invalidate_gpu();
        self.invalidate_toolpath_gpu();
    }

    /// Replace plate volumes without merging them into one GPU mesh.
    pub fn set_solids(&mut self, meshes: Vec<TriangleMesh>) {
        self.solids = meshes.into_iter().map(SceneSolid::from_mesh).collect();
        self.mesh = TriangleMesh::default();
        for solid in &self.solids {
            self.mesh.append(&solid.mesh);
        }
        self.toolpaths = ToolpathBuffer::default();
        self.preview_min_layer = 0;
        self.preview_layer = 0;
        self.preview_vertices = 0;
        self.preview_max_move_in_layer = None;
        self.paint_overlay.clear();
        self.pick_bvh = None;
        self.invalidate_gpu();
        self.invalidate_toolpath_gpu();
    }

    /// Orbit so the loaded solids fill the view (Prepare after open).
    pub fn frame_contents(&mut self) {
        let aabb = self
            .solids
            .iter()
            .filter_map(|s| s.mesh.aabb())
            .chain(self.mesh.aabb())
            .reduce(|a, b| a.union(b));
        let Some(aabb) = aabb else {
            return;
        };
        if !aabb.min.is_finite() || !aabb.max.is_finite() {
            return;
        }
        let span = aabb.size().max_element().max(self.bed_mm * 0.35);
        let target = (aabb.min + aabb.max) * 0.5;
        self.camera = OrbitCamera::looking_at_center(target, span);
    }

    pub fn apply_meshlets(&mut self, meshlets: Vec<Vec<crate::meshlet::Meshlet>>) {
        for (solid, lets) in self.solids.iter_mut().zip(meshlets) {
            solid.meshlets = lets;
        }
        self.invalidate_gpu();
    }

    /// Update a solid's live GPU model matrix without rebuilding any vertex buffers.
    /// Call on every pointer drag frame for instant 60+ FPS Move/Rotate/Scale feedback.
    pub fn set_solid_transform(&mut self, solid_index: usize, transform: Mat4) {
        if let Some(solid) = self.solids.get_mut(solid_index) {
            solid.transform = transform;
        }
    }

    /// Reset all live drag model matrices back to identity (typically after baking
    /// the final instance transform into the display pack on `DragEnd`).
    pub fn clear_solid_transforms(&mut self) {
        for solid in &mut self.solids {
            solid.transform = Mat4::IDENTITY;
        }
    }

    /// Update a single solid's filament color, selection highlight, and volume kind.
    pub fn set_solid_style(&mut self, solid_index: usize, style: SolidStyle) {
        let Some(solid) = self.solids.get_mut(solid_index) else {
            return;
        };
        let recolor = solid.color != style.color || solid.kind != style.kind;
        solid.color = style.color;
        solid.selected = style.selected;
        solid.kind = style.kind;
        if recolor {
            solid.gpu_chunks = None;
            self.invalidate_gpu();
        }
    }

    /// Batch-update filament colors, selection highlight, and volume kinds for all solids.
    pub fn set_solid_styles(&mut self, styles: &[SolidStyle]) {
        let mut need_repack = false;
        for (solid, &style) in self.solids.iter_mut().zip(styles.iter()) {
            if solid.color != style.color || solid.kind != style.kind {
                solid.color = style.color;
                solid.kind = style.kind;
                solid.gpu_chunks = None;
                need_repack = true;
            }
            solid.selected = style.selected;
        }
        if need_repack {
            self.invalidate_gpu();
        }
    }

    /// Highlight one solid as selected (instant GPU highlight + wireframe outline).
    pub fn set_selected_solid(&mut self, selected: Option<usize>) {
        for (i, solid) in self.solids.iter_mut().enumerate() {
            solid.selected = selected == Some(i);
        }
    }

    /// Ray-pick the closest solid hit by `(origin, dir)`, honoring each solid's
    /// live GPU `transform`.
    pub fn pick_solid(&self, origin: Vec3, dir: Vec3) -> Option<usize> {
        let dir = dir.normalize_or_zero();
        if dir.length_squared() < 1e-12 {
            return None;
        }
        let mut best_t = f32::MAX;
        let mut best_idx = None;
        for (idx, solid) in self.solids.iter().enumerate() {
            if solid.mesh.indices.is_empty() {
                continue;
            }
            let (local_o, local_d) = if solid.transform.abs_diff_eq(Mat4::IDENTITY, 1e-6) {
                (origin, dir)
            } else {
                let inv = solid.transform.inverse();
                let o = inv.transform_point3(origin);
                let d = inv.transform_vector3(dir).normalize_or_zero();
                if d.length_squared() < 1e-12 {
                    continue;
                }
                (o, d)
            };
            let inv_d = Vec3::new(
                if local_d.x.abs() > 1e-8 {
                    1.0 / local_d.x
                } else {
                    f32::INFINITY
                },
                if local_d.y.abs() > 1e-8 {
                    1.0 / local_d.y
                } else {
                    f32::INFINITY
                },
                if local_d.z.abs() > 1e-8 {
                    1.0 / local_d.z
                } else {
                    f32::INFINITY
                },
            );
            if let Some(aabb) = solid_aabb(solid).or_else(|| solid.mesh.aabb()) {
                if !aabb.intersects_ray(local_o, inv_d) {
                    continue;
                }
            }
            if let Some(tri_idx) = solid.mesh.pick_triangle_linear(local_o, local_d) {
                let [a, b, c] = solid.mesh.triangle(solid.mesh.indices[tri_idx]);
                if let Some(local_t) = ray_triangle_t(local_o, local_d, a, b, c) {
                    let world_hit = solid
                        .transform
                        .transform_point3(local_o + local_d * local_t);
                    let world_t = (world_hit - origin).dot(dir);
                    if world_t > 0.0 && world_t < best_t {
                        best_t = world_t;
                        best_idx = Some(idx);
                    }
                }
            }
        }
        best_idx
    }

    /// Cluster, shade, pack GPU buffers, and build a pick tree. Worker thread only.
    pub fn shade_meshes(
        meshes: Vec<TriangleMesh>,
        bed: BedShape,
        keep_solid: bool,
        mut progress: impl FnMut(&str, f32),
    ) -> ShadedSolids {
        let nsol = meshes.len().max(1);
        let mut solids: Vec<SceneSolid> = Vec::with_capacity(meshes.len());
        for (i, mesh) in meshes.into_iter().enumerate() {
            progress(
                "Clustering meshlets…",
                0.60 + 0.10 * (i as f32 / nsol as f32),
            );
            let mut solid = SceneSolid::from_mesh(mesh);
            solid.clusterize();
            solids.push(solid);
        }
        for (i, solid) in solids.iter_mut().enumerate() {
            shade_solid_chunks(solid, |done, total| {
                let local = if total == 0 {
                    1.0
                } else {
                    done as f32 / total as f32
                };
                let base = 0.72 + 0.20 * (i as f32 / nsol as f32);
                let span = 0.20 / nsol as f32;
                progress("Preparing display mesh…", base + span * local);
            });
        }
        let local_aabbs: Vec<Aabb3> = solids.iter().filter_map(solid_aabb).collect();
        let mut mesh = TriangleMesh::default();
        for solid in &solids {
            mesh.append(&solid.mesh);
        }
        progress("Building pick tree…", 0.95);
        let pick_bvh = if mesh.indices.len() > 8 {
            Some(Bvh::build(&mesh))
        } else {
            None
        };
        progress("Packing display buffers…", 0.97);
        let mut tmp = ViewportScene::packing_scene(bed);
        tmp.keep_solid = keep_solid;
        tmp.solids = solids;
        tmp.mesh = mesh;
        tmp.pick_bvh = pick_bvh;
        let packed = tmp.tessellate(tmp.geom_key());
        progress("Ready", 1.0);
        ShadedSolids {
            solids: tmp.solids,
            mesh: tmp.mesh,
            pick_bvh: tmp.pick_bvh,
            packed,
            local_aabbs,
        }
    }

    pub fn apply_shaded(&mut self, shaded: ShadedSolids) {
        self.solids = shaded.solids;
        self.mesh = shaded.mesh;
        self.pick_bvh = shaded.pick_bvh;
        self.toolpaths = ToolpathBuffer::default();
        self.preview_min_layer = 0;
        self.preview_layer = 0;
        self.preview_vertices = 0;
        self.preview_max_move_in_layer = None;
        self.paint_overlay.clear();
        self.install_gpu(shaded.packed);
        self.invalidate_toolpath_gpu();
    }

    /// Precompute GPU vertices. Must not run on the iced UI thread.
    pub fn pack_gpu(&mut self) {
        let packed = self.tessellate(self.geom_key());
        self.install_gpu(packed);
    }

    fn install_gpu(&self, packed: CachedGpuMesh) {
        *self.gpu.lock().unwrap_or_else(|err| err.into_inner()) = Some(packed);
    }

    fn invalidate_gpu(&self) {
        *self.gpu.lock().unwrap_or_else(|err| err.into_inner()) = None;
    }

    fn invalidate_toolpath_gpu(&self) {
        *self
            .toolpath_gpu
            .lock()
            .unwrap_or_else(|err| err.into_inner()) = None;
    }

    pub fn pick_triangle(&mut self, origin: Vec3, dir: Vec3) -> Option<usize> {
        if self.mesh.indices.len() <= 8 {
            return self.mesh.pick_triangle_linear(origin, dir);
        }
        self.pick_bvh
            .as_ref()?
            .pick_triangle(&self.mesh, origin, dir)
    }

    pub fn triangles_near(&mut self, point: Vec3, radius: f32) -> Vec<usize> {
        if self.mesh.indices.len() <= 8 {
            return self.mesh.triangles_near_linear(point, radius);
        }
        self.pick_bvh
            .as_ref()
            .map(|bvh| bvh.triangles_near(&self.mesh, point, radius))
            .unwrap_or_default()
    }

    pub fn preview_z(&self) -> f32 {
        self.toolpaths
            .layer_zs
            .get(self.preview_layer as usize)
            .copied()
            .or_else(|| self.toolpaths.layer_zs.last().copied())
            .unwrap_or(f32::MAX)
    }

    pub fn set_toolpaths(&mut self, toolpaths: ToolpathBuffer) {
        self.preview_min_layer = 0;
        self.preview_layer = toolpaths.layer_zs.len().saturating_sub(1) as u32;
        self.preview_vertices = toolpaths.vertices.len() as u32;
        self.preview_max_move_in_layer = None;
        self.toolpaths = toolpaths;
        self.invalidate_gpu();
        self.invalidate_toolpath_gpu();
    }

    pub fn effective_visibility(&self) -> PreviewVisibility {
        self.preview_visibility
            .with_legacy_flags(self.hide_infill, self.hide_support)
    }

    pub fn effective_slice_range(&self) -> SliceRange {
        SliceRange {
            min_layer: self.preview_min_layer as usize,
            max_layer: self.preview_layer as usize,
            max_move_in_layer: self.preview_max_move_in_layer.map(|m| m as usize),
        }
    }

    /// Active contiguous move index range honoring `[preview_min_layer..=preview_layer]`,
    /// `preview_max_move_in_layer`, and the legacy `preview_vertices` slider.
    pub fn effective_move_range(&self) -> Range<usize> {
        let mut span = self.toolpaths.moves_in_range(self.effective_slice_range());
        if self.preview_max_move_in_layer.is_none() && self.preview_vertices > 0 {
            let legacy_end = (self.preview_vertices as usize).div_ceil(2);
            span.end = span.end.min(legacy_end).max(span.start);
        }
        span
    }

    pub fn set_preview_color_scheme(&mut self, scheme: ColorScheme) {
        self.preview_color_scheme = scheme;
    }

    pub fn set_preview_visibility(&mut self, visibility: PreviewVisibility) {
        self.preview_visibility = visibility;
    }

    pub fn set_preview_layer_range(&mut self, min_layer: u32, max_layer: u32) {
        let last = self.toolpaths.layer_zs.len().saturating_sub(1) as u32;
        let max_l = max_layer.min(last);
        let min_l = min_layer.min(max_l);
        self.preview_min_layer = min_l;
        self.preview_layer = max_l;
        self.preview_max_move_in_layer = None;
        self.preview_vertices = self.toolpaths.vertices_for_layer(max_l as usize) as u32;
    }

    pub fn set_preview_move_in_layer(&mut self, max_move: Option<u32>) {
        self.preview_max_move_in_layer = max_move;
    }

    pub fn preview_legend(&self) -> ColorLegend {
        self.toolpaths.legend(self.preview_color_scheme)
    }

    pub fn preview_summary(&self) -> &SliceSummary {
        self.toolpaths.summary()
    }

    /// Camera and preview layer/move sliders are excluded: orbit/pan and slider drags
    /// must not rebuild or re-upload solid/bed vertex buffers.
    fn geom_key(&self) -> u64 {
        // `DefaultHasher` is randomly keyed on every `new()`, so the GPU cache
        // would miss (and re-tessellate / `write_buffer`) on every iced redraw.
        let mut hasher = FnvHasher::default();
        self.mesh.vertices.len().hash(&mut hasher);
        self.mesh.indices.len().hash(&mut hasher);
        hash_vec3_samples(&mut hasher, &self.mesh.vertices);
        self.should_show_solids().hash(&mut hasher);
        self.show_grid.hash(&mut hasher);
        self.solids.len().hash(&mut hasher);
        for solid in &self.solids {
            solid.mesh.vertices.len().hash(&mut hasher);
            solid.mesh.indices.len().hash(&mut hasher);
            hash_vec3_samples(&mut hasher, &solid.mesh.vertices);
            solid.meshlets.len().hash(&mut hasher);
            let col = solid.effective_color();
            col[0].to_bits().hash(&mut hasher);
            col[1].to_bits().hash(&mut hasher);
            col[2].to_bits().hash(&mut hasher);
            solid.kind.hash(&mut hasher);
            solid
                .gpu_chunks
                .as_ref()
                .map(|c| c.len())
                .unwrap_or(0)
                .hash(&mut hasher);
        }
        self.paint_overlay.len().hash(&mut hasher);
        if let Some((idx, color)) = self.paint_overlay.first() {
            idx.hash(&mut hasher);
            color[0].to_bits().hash(&mut hasher);
        }
        if let Some((idx, color)) = self.paint_overlay.last() {
            idx.hash(&mut hasher);
            color[0].to_bits().hash(&mut hasher);
        }
        let (x0, y0, x1, y1) = self.bed.printable_aabb();
        x0.to_bits().hash(&mut hasher);
        y0.to_bits().hash(&mut hasher);
        x1.to_bits().hash(&mut hasher);
        y1.to_bits().hash(&mut hasher);
        hasher.finish()
    }

    /// Cache key for volumetric toolpath geometry (positions + normals).
    /// Excludes color scheme and layer/move sliders so neither triggers tube rebuilds.
    fn toolpath_geom_key(&self) -> u64 {
        let mut hasher = FnvHasher::default();
        self.toolpaths.moves.len().hash(&mut hasher);
        self.toolpaths.vertices.len().hash(&mut hasher);
        self.toolpaths.layer_zs.len().hash(&mut hasher);
        self.effective_visibility().bits().hash(&mut hasher);
        self.volumetric_tubes.hash(&mut hasher);
        if !self.toolpaths.moves.is_empty() {
            let step = (self.toolpaths.moves.len() / 16).max(1);
            for mv in self.toolpaths.moves.iter().step_by(step) {
                hash_vec3(&mut hasher, mv.start);
                hash_vec3(&mut hasher, mv.end);
                (mv.role as u8).hash(&mut hasher);
                mv.line_width_mm.to_bits().hash(&mut hasher);
                mv.layer_height_mm.to_bits().hash(&mut hasher);
            }
            if let Some(last) = self.toolpaths.moves.last() {
                hash_vec3(&mut hasher, last.start);
                hash_vec3(&mut hasher, last.end);
            }
        }
        hasher.finish()
    }

    /// Cache key for toolpath colors (adds active `ColorScheme` and palettes).
    /// Still excludes layer/move sliders so slider drags perform ZERO GPU uploads!
    fn toolpath_color_key(&self, geom_key: u64) -> u64 {
        let mut hasher = FnvHasher::default();
        geom_key.hash(&mut hasher);
        self.preview_color_scheme.hash(&mut hasher);
        for c in &self.toolpaths.filament_colors {
            c[0].to_bits().hash(&mut hasher);
            c[1].to_bits().hash(&mut hasher);
            c[2].to_bits().hash(&mut hasher);
        }
        for c in &self.toolpaths.tool_colors {
            c[0].to_bits().hash(&mut hasher);
            c[1].to_bits().hash(&mut hasher);
            c[2].to_bits().hash(&mut hasher);
        }
        self.toolpaths
            .summary
            .speed_range
            .0
            .to_bits()
            .hash(&mut hasher);
        self.toolpaths
            .summary
            .speed_range
            .1
            .to_bits()
            .hash(&mut hasher);
        self.toolpaths
            .summary
            .flow_range
            .0
            .to_bits()
            .hash(&mut hasher);
        self.toolpaths
            .summary
            .flow_range
            .1
            .to_bits()
            .hash(&mut hasher);
        self.toolpaths
            .summary
            .layer_time_range
            .0
            .to_bits()
            .hash(&mut hasher);
        self.toolpaths
            .summary
            .layer_time_range
            .1
            .to_bits()
            .hash(&mut hasher);
        self.toolpaths
            .summary
            .fan_range
            .0
            .to_bits()
            .hash(&mut hasher);
        self.toolpaths
            .summary
            .fan_range
            .1
            .to_bits()
            .hash(&mut hasher);
        hasher.finish()
    }

    fn cached_toolpath_gpu(&self) -> CachedToolpathGpu {
        if self.toolpaths.is_empty() {
            return CachedToolpathGpu {
                geom_key: 0,
                color_key: 0,
                mesh: Arc::new(ToolpathGpuMesh::default()),
            };
        }
        let geom_key = self.toolpath_geom_key();
        let color_key = self.toolpath_color_key(geom_key);
        let existing = {
            let cache = self
                .toolpath_gpu
                .lock()
                .unwrap_or_else(|err| err.into_inner());
            if let Some(cached) = cache.as_ref() {
                if cached.geom_key == geom_key && cached.color_key == color_key {
                    return cached.clone();
                }
                if cached.geom_key == geom_key {
                    Some(cached.mesh.clone())
                } else {
                    None
                }
            } else {
                None
            }
        };

        let mesh = if let Some(prev) = existing {
            // ColorScheme / palette changed only: recolor vertices in-place without rebuilding tubes.
            Arc::new(prev.recolored(&self.toolpaths, self.preview_color_scheme))
        } else {
            Arc::new(ToolpathGpuMesh::build_with_mode(
                &self.toolpaths,
                self.effective_visibility(),
                self.preview_color_scheme,
                self.volumetric_tubes,
            ))
        };
        let next = CachedToolpathGpu {
            geom_key,
            color_key,
            mesh,
        };
        *self
            .toolpath_gpu
            .lock()
            .unwrap_or_else(|err| err.into_inner()) = Some(next.clone());
        next
    }

    fn cached_gpu_mesh(&self) -> CachedGpuMesh {
        let key = self.geom_key();
        {
            let cache = self.gpu.lock().unwrap_or_else(|err| err.into_inner());
            if let Some(cached) = cache.as_ref() {
                if cached.key == key && !self.chrome_cache_hides_solids(cached) {
                    return cached.clone();
                }
            }
        }
        let packed = if self.can_pack_on_draw() {
            self.tessellate(key)
        } else {
            self.tessellate_chrome(key)
        };
        self.install_gpu(packed.clone());
        packed
    }

    fn should_show_solids(&self) -> bool {
        (self.toolpaths.is_empty() || self.keep_solid)
            && self.solids.iter().any(|s| !s.mesh.indices.is_empty())
    }

    /// A chrome-only pack from an empty-solid frame must not stick after the cube returns.
    fn chrome_cache_hides_solids(&self, cached: &CachedGpuMesh) -> bool {
        self.should_show_solids()
            && self.can_pack_on_draw()
            && cached.meshlets.iter().all(|m| m.count == 0)
    }

    fn can_pack_on_draw(&self) -> bool {
        if self.solids.iter().any(|s| s.gpu_chunks.is_some()) {
            return true;
        }
        let tris: usize = self.solids.iter().map(|s| s.mesh.indices.len()).sum();
        tris > 0 && tris <= UI_RETESS_TRIS
    }

    /// Bed / grid / labels only. Never shades model triangles or toolpaths.
    fn tessellate_chrome(&self, key: u64) -> CachedGpuMesh {
        let lines = if self.show_grid {
            grid_vertices(&self.bed)
        } else {
            Vec::new()
        };
        let mut solid = VertexPack::new(CHUNK_VERTS);
        solid.extend(&bed_solids(&self.bed));
        let bed_verts = solid.len() as u32;
        let (rt_positions, rt_indices, rt_instances) = rt_bed_only(&self.bed);
        CachedGpuMesh {
            key,
            solid: solid.freeze(),
            lines: Arc::from(lines),
            gizmos: Arc::from(Vec::new()),
            labels: Arc::from(crate::label::plate_labels(&self.bed, NOZZLE_CAPTION)),
            meshlets: Arc::from(Vec::new()),
            bed_verts,
            overlay_start: bed_verts,
            overlay_count: 0,
            rt_positions: Arc::from(rt_positions),
            rt_indices: Arc::from(rt_indices),
            rt_instances: Arc::from(rt_instances),
        }
    }

    fn tessellate(&self, key: u64) -> CachedGpuMesh {
        let lines = if self.show_grid {
            grid_vertices(&self.bed)
        } else {
            Vec::new()
        };
        let mut solid = VertexPack::new(CHUNK_VERTS);
        solid.extend(&bed_solids(&self.bed));
        let bed_verts = solid.len() as u32;
        let mut meshlets = Vec::new();
        let show_solids = self.toolpaths.is_empty() || self.keep_solid;
        if show_solids {
            for (solid_index, s) in self.solids.iter().enumerate() {
                let translucent = s.kind.is_translucent();
                let color = s.effective_color();
                if let Some(chunks) = &s.gpu_chunks {
                    if !chunks.is_empty() {
                        for (verts, aabb) in chunks.iter() {
                            solid.push_arc(
                                verts.clone(),
                                *aabb,
                                solid_index,
                                translucent,
                                &mut meshlets,
                            );
                        }
                        continue;
                    }
                }
                let mut jobs: Vec<(u32, u32, Aabb3)> = Vec::new();
                if s.meshlets.is_empty() {
                    let aabb = s.mesh.aabb().unwrap_or(Aabb3::empty());
                    let n = s.mesh.indices.len() as u32;
                    let mut tri = 0u32;
                    while tri < n {
                        let batch = ((CHUNK_VERTS / 3) as u32).min(n - tri);
                        jobs.push((tri, batch, aabb));
                        tri += batch;
                    }
                } else {
                    for m in &s.meshlets {
                        jobs.push((m.first_tri, m.tri_count, m.aabb));
                    }
                }
                let batches: Vec<(Vec<Vertex>, Aabb3)> = if jobs.len() > 1 {
                    jobs.par_iter()
                        .map(|(first, count, aabb)| {
                            let verts =
                                mesh_vertices_range(&s.mesh, *first, *count, color, usize::MAX);
                            (verts, *aabb)
                        })
                        .collect()
                } else {
                    jobs.iter()
                        .map(|(first, count, aabb)| {
                            let verts =
                                mesh_vertices_range(&s.mesh, *first, *count, color, usize::MAX);
                            (verts, *aabb)
                        })
                        .collect()
                };
                for (verts, aabb) in batches {
                    solid.push_span(verts, aabb, solid_index, translucent, &mut meshlets);
                }
            }
        }
        let overlay_start = solid.len() as u32;
        if show_solids {
            solid.extend(&overlay_vertices(&self.mesh, &self.paint_overlay));
        }
        let overlay_count = solid.len() as u32 - overlay_start;
        let gizmos = self.build_gizmo_vertices();
        let (rt_positions, rt_indices, rt_instances) = self.rt_geometry();
        CachedGpuMesh {
            key,
            solid: solid.freeze(),
            lines: Arc::from(lines),
            gizmos: Arc::from(gizmos),
            labels: Arc::from(crate::label::plate_labels(&self.bed, NOZZLE_CAPTION)),
            meshlets: Arc::from(meshlets),
            bed_verts,
            overlay_start,
            overlay_count,
            rt_positions: Arc::from(rt_positions),
            rt_indices: Arc::from(rt_indices),
            rt_instances: Arc::from(rt_instances),
        }
    }

    /// Build all dynamic 3D gizmo + overlay solid triangles (Move arrows, Rotate
    /// rings, Scale handles, Measure pins/segment, Paint brush sphere, Preview
    /// 3D nozzle/toolhead).
    fn build_gizmo_vertices(&self) -> Vec<Vertex> {
        let mut out = Vec::new();
        if let Some(g) = self.gizmo {
            match self.tool {
                PlaterTool::Rotate => {
                    gizmo_rotate_rings(&mut out, g.origin, g.axis_len, self.active_gizmo_axis);
                }
                PlaterTool::Scale => {
                    gizmo_scale_handles(&mut out, g.origin, g.axis_len, self.active_gizmo_axis);
                }
                PlaterTool::Move | PlaterTool::LayOnFace | PlaterTool::Orbit => {
                    gizmo_arrows_highlighted(
                        &mut out,
                        g.origin,
                        g.axis_len,
                        self.active_gizmo_axis,
                    );
                }
            }
        }
        if let Some(measure) = self.measure_overlay {
            let pin_r = screen_axis_len(self.camera.distance, self.viewport_height) * 0.09;
            push_sphere_marker(
                &mut out,
                measure.point_a,
                pin_r.clamp(0.8, 3.0),
                MEASURE_COLOR,
            );
            if let Some(b) = measure.point_b {
                push_sphere_marker(&mut out, b, pin_r.clamp(0.8, 3.0), MEASURE_COLOR);
                let dir = (b - measure.point_a).normalize_or_zero();
                if dir.length_squared() > 1e-6 {
                    push_cylinder(
                        &mut out,
                        measure.point_a,
                        b,
                        dir,
                        (pin_r * 0.35).clamp(0.3, 1.2),
                        MEASURE_COLOR,
                        8,
                    );
                }
            }
        }
        if let Some(brush) = self.paint_brush_cursor {
            let r = brush.radius_mm.clamp(0.5, 40.0);
            push_brush_ring(&mut out, brush.center, brush.normal, r, brush.color);
        }
        out
    }

    /// Build depth-tested dynamic 3D toolhead/nozzle vertices in Preview mode.
    fn build_toolhead_vertices(&self) -> Vec<Vertex> {
        if self.toolpaths.is_empty() || !self.show_toolhead {
            return Vec::new();
        }
        let range = self.effective_move_range();
        let Some(tip) = self.toolpaths.active_move_endpoint(range) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        push_nozzle_toolhead(&mut out, tip);
        out
    }

    /// Build translucent 3D overlay triangles (horizontal Cut plane at `cut_plane_z`).
    fn build_translucent_overlay_vertices(&self) -> Vec<Vertex> {
        let Some(cut_z) = self.cut_plane_z else {
            return Vec::new();
        };
        let (x0, y0, x1, y1) = self.cut_plane_bounds();
        let mut out = Vec::new();
        let n = [0.0, 0.0, 1.0];
        let pts = [
            [x0, y0, cut_z],
            [x1, y0, cut_z],
            [x1, y1, cut_z],
            [x0, y1, cut_z],
        ];
        for idx in [[0, 1, 2], [0, 2, 3]] {
            for k in idx {
                out.push(Vertex {
                    position: pts[k],
                    normal: n,
                    color: CUT_PLANE_COLOR,
                });
            }
        }
        out
    }

    /// Build dynamic wireframe lines (selected solid bounding box, translucent
    /// modifier/negative outlines, and Cut plane crisp border).
    fn build_overlay_line_vertices(&self) -> Vec<Vertex> {
        let mut out = Vec::new();
        let show_solids = self.toolpaths.is_empty() || self.keep_solid;
        if show_solids {
            for solid in &self.solids {
                if !solid.selected && !solid.kind.is_translucent() {
                    continue;
                }
                let Some(aabb) = solid_aabb(solid).or_else(|| solid.mesh.aabb()) else {
                    continue;
                };
                let color = if solid.selected {
                    SELECT_OUTLINE
                } else {
                    solid.effective_color()
                };
                push_transformed_aabb_wireframe(&mut out, aabb, solid.transform, color);
            }
        }
        if let Some(cut_z) = self.cut_plane_z {
            let (x0, y0, x1, y1) = self.cut_plane_bounds();
            let n = [0.0, 0.0, 1.0];
            let c = [0.35, 1.0, 0.88];
            push_line(&mut out, [x0, y0, cut_z], [x1, y0, cut_z], n, c);
            push_line(&mut out, [x1, y0, cut_z], [x1, y1, cut_z], n, c);
            push_line(&mut out, [x1, y1, cut_z], [x0, y1, cut_z], n, c);
            push_line(&mut out, [x0, y1, cut_z], [x0, y0, cut_z], n, c);
        }
        out
    }

    fn cut_plane_bounds(&self) -> (f32, f32, f32, f32) {
        // Span the selected solid (with generous margin) or fallback to bed bounds.
        if let Some(solid) = self
            .solids
            .iter()
            .find(|s| s.selected)
            .or_else(|| self.solids.first())
        {
            if let Some(local) = solid_aabb(solid).or_else(|| solid.mesh.aabb()) {
                let aabb = transform_aabb(local, solid.transform);
                let margin = (aabb.size().x.max(aabb.size().y) * 0.25).clamp(12.0, 40.0);
                return (
                    aabb.min.x - margin,
                    aabb.min.y - margin,
                    aabb.max.x + margin,
                    aabb.max.y + margin,
                );
            }
        }
        self.bed.printable_aabb()
    }

    fn rt_geometry(&self) -> (Vec<[f32; 4]>, Vec<u32>, Vec<crate::rt::RtInstance>) {
        let mut positions = Vec::new();
        let mut indices = Vec::new();
        let mut instances = Vec::new();
        let (x0, y0, x1, y1) = self.bed.printable_aabb();
        let base = positions.len() as u32;
        positions.extend([
            [x0, y0, 0.0, 1.0],
            [x1, y0, 0.0, 1.0],
            [x1, y1, 0.0, 1.0],
            [x0, y1, 0.0, 1.0],
        ]);
        let first = indices.len() as u32;
        indices.extend([base, base + 1, base + 2, base, base + 2, base + 3]);
        instances.push(crate::rt::RtInstance {
            first_index: first,
            index_count: 6,
        });
        let solid_tris: usize = self.solids.iter().map(|s| s.mesh.indices.len()).sum();
        if (self.toolpaths.is_empty() || self.keep_solid)
            && self.realistic
            && solid_tris <= RT_TRI_LIMIT
        {
            let room = crate::rt::MAX_INSTANCES.saturating_sub(instances.len() as u32) as usize;
            for solid in self.solids.iter().take(room) {
                if solid.mesh.indices.is_empty() {
                    continue;
                }
                let base = positions.len() as u32;
                for v in &solid.mesh.vertices {
                    positions.push([v.x, v.y, v.z, 1.0]);
                }
                let first = indices.len() as u32;
                for tri in &solid.mesh.indices {
                    indices.push(base + tri[0]);
                    indices.push(base + tri[1]);
                    indices.push(base + tri[2]);
                }
                instances.push(crate::rt::RtInstance {
                    first_index: first,
                    index_count: (solid.mesh.indices.len() * 3) as u32,
                });
            }
        }
        (positions, indices, instances)
    }
}

fn rt_bed_only(bed: &BedShape) -> (Vec<[f32; 4]>, Vec<u32>, Vec<crate::rt::RtInstance>) {
    let (x0, y0, x1, y1) = bed.printable_aabb();
    let positions = vec![
        [x0, y0, 0.0, 1.0],
        [x1, y0, 0.0, 1.0],
        [x1, y1, 0.0, 1.0],
        [x0, y1, 0.0, 1.0],
    ];
    let indices = vec![0, 1, 2, 0, 2, 3];
    let instances = vec![crate::rt::RtInstance {
        first_index: 0,
        index_count: 6,
    }];
    (positions, indices, instances)
}

fn solid_aabb(solid: &SceneSolid) -> Option<Aabb3> {
    solid
        .meshlets
        .iter()
        .map(|m| m.aabb)
        .reduce(|a, b| a.union(b))
}

/// Deterministic FNV-1a. `std::collections::hash_map::DefaultHasher` is not.
struct FnvHasher(u64);

impl Default for FnvHasher {
    fn default() -> Self {
        Self(0xcbf2_9ce4_8422_2325)
    }
}

impl Hasher for FnvHasher {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        const PRIME: u64 = 0x0000_0100_0000_01b3;
        for &b in bytes {
            self.0 ^= u64::from(b);
            self.0 = self.0.wrapping_mul(PRIME);
        }
    }
}

fn hash_vec3(hasher: &mut impl Hasher, v: Vec3) {
    v.x.to_bits().hash(hasher);
    v.y.to_bits().hash(hasher);
    v.z.to_bits().hash(hasher);
}

fn hash_vec3_samples(hasher: &mut impl Hasher, verts: &[Vec3]) {
    if verts.is_empty() {
        return;
    }
    let step = (verts.len() / 16).max(1);
    for v in verts.iter().step_by(step) {
        hash_vec3(hasher, *v);
    }
    hash_vec3(hasher, *verts.last().expect("non-empty"));
}

#[derive(Debug, Default)]
pub struct ViewportState {
    dragging: Option<DragKind>,
    last: Option<iced::Point>,
    press: Option<iced::Point>,
    press_button: Option<mouse::Button>,
}

#[derive(Debug, Clone, Copy)]
enum DragKind {
    Orbit,
    Pan,
    Tool,
    Paint,
}

#[derive(Debug, Clone)]
pub enum ViewportEvent {
    Orbit {
        dx: f32,
        dy: f32,
    },
    /// World-XY delta so the z=0 hit under the cursor stays put (Studio pan).
    Pan {
        world_x: f32,
        world_y: f32,
    },
    /// Pixel pan used when the ray misses the bed.
    PanScreen {
        dx: f32,
        dy: f32,
    },
    Zoom(f32),
    Click {
        ndc_x: f32,
        ndc_y: f32,
        aspect: f32,
    },
    /// Left-click object selection in `Select` (`Orbit`) mode (`hit_object` is
    /// the ray-picked solid index, or `None` when clicking empty bed).
    SelectObject {
        hit_object: Option<usize>,
        ndc_x: f32,
        ndc_y: f32,
        aspect: f32,
    },
    /// Short right-click (`<4px` movement) opening an object/bed context menu.
    ContextMenu {
        screen_pos: (f32, f32),
        hit_object: Option<usize>,
    },
    /// Continuous left-drag paint stroke when `paint_stroke_mode` is enabled.
    PaintStroke {
        ndc_x: f32,
        ndc_y: f32,
        aspect: f32,
        phase: PaintStrokePhase,
    },
    DragStart {
        ndc_x: f32,
        ndc_y: f32,
        aspect: f32,
    },
    Drag {
        ndc_x: f32,
        ndc_y: f32,
        aspect: f32,
    },
    DragEnd,
    CursorMoved {
        ndc_x: f32,
        ndc_y: f32,
        aspect: f32,
        viewport_h: f32,
    },
    CursorLeft,
}

fn is_pan_button(button: mouse::Button) -> bool {
    matches!(button, mouse::Button::Middle | mouse::Button::Other(2))
}

fn pane_aspect(bounds: Rectangle) -> f32 {
    (bounds.width / bounds.height.max(1.0)).max(0.1)
}

fn cursor_ndc(bounds: Rectangle, pos: iced::Point) -> (f32, f32, f32) {
    let aspect = pane_aspect(bounds);
    let ndc_x = ((pos.x - bounds.x) / bounds.width.max(1.0)) * 2.0 - 1.0;
    let ndc_y = 1.0 - ((pos.y - bounds.y) / bounds.height.max(1.0)) * 2.0;
    (ndc_x, ndc_y, aspect)
}

impl<Message> shader::Program<Message> for ViewportScene
where
    Message: From<ViewportEvent> + Clone + 'static,
{
    type State = ViewportState;
    type Primitive = ScenePrimitive;

    fn update(
        &self,
        state: &mut Self::State,
        event: &Event,
        bounds: Rectangle,
        cursor: mouse::Cursor,
    ) -> Option<shader::Action<Message>> {
        match event {
            Event::Mouse(mouse::Event::ButtonPressed(button)) => {
                let pos = cursor.position_over(bounds)?;
                let kind = if is_pan_button(*button) {
                    DragKind::Pan
                } else if *button == mouse::Button::Right {
                    DragKind::Orbit
                } else if *button == mouse::Button::Left && self.paint_stroke_mode {
                    DragKind::Paint
                } else if *button == mouse::Button::Left && self.tool.is_transform_drag() {
                    DragKind::Tool
                } else if *button == mouse::Button::Left {
                    DragKind::Orbit
                } else {
                    return None;
                };
                state.dragging = Some(kind);
                state.last = Some(pos);
                state.press = Some(pos);
                state.press_button = Some(*button);
                match kind {
                    DragKind::Tool => {
                        let (ndc_x, ndc_y, aspect) = cursor_ndc(bounds, pos);
                        Some(shader::Action::publish(
                            ViewportEvent::DragStart {
                                ndc_x,
                                ndc_y,
                                aspect,
                            }
                            .into(),
                        ))
                    }
                    DragKind::Paint => {
                        let (ndc_x, ndc_y, aspect) = cursor_ndc(bounds, pos);
                        Some(
                            shader::Action::publish(
                                ViewportEvent::PaintStroke {
                                    ndc_x,
                                    ndc_y,
                                    aspect,
                                    phase: PaintStrokePhase::Start,
                                }
                                .into(),
                            )
                            .and_capture(),
                        )
                    }
                    DragKind::Orbit | DragKind::Pan => Some(shader::Action::request_redraw()),
                }
            }
            Event::Mouse(mouse::Event::ButtonReleased(button)) => {
                let kind = state.dragging.take();
                let press = state.press.take();
                let press_button = state.press_button.take();
                state.last = None;
                let click = if let (Some(press), Some(pos)) = (press, cursor.position()) {
                    let dx = pos.x - press.x;
                    let dy = pos.y - press.y;
                    dx * dx + dy * dy < 16.0
                } else {
                    false
                };
                if matches!(kind, Some(DragKind::Tool)) {
                    return Some(shader::Action::publish(ViewportEvent::DragEnd.into()));
                }
                if matches!(kind, Some(DragKind::Paint)) {
                    let pos = cursor.position_over(bounds).or(cursor.position()).or(press);
                    let (ndc_x, ndc_y, aspect) = pos.map(|p| cursor_ndc(bounds, p)).unwrap_or((
                        0.0,
                        0.0,
                        pane_aspect(bounds),
                    ));
                    return Some(shader::Action::publish(
                        ViewportEvent::PaintStroke {
                            ndc_x,
                            ndc_y,
                            aspect,
                            phase: PaintStrokePhase::End,
                        }
                        .into(),
                    ));
                }
                if click
                    && *button == mouse::Button::Right
                    && press_button == Some(mouse::Button::Right)
                {
                    if let Some(pos) = cursor.position_over(bounds).or(cursor.position()) {
                        let (ndc_x, ndc_y, aspect) = cursor_ndc(bounds, pos);
                        let (origin, dir) = self.camera.ray_from_ndc(ndc_x, ndc_y, aspect);
                        let hit_object = self.pick_solid(origin, dir);
                        return Some(shader::Action::publish(
                            ViewportEvent::ContextMenu {
                                screen_pos: (pos.x, pos.y),
                                hit_object,
                            }
                            .into(),
                        ));
                    }
                }
                if click && *button == mouse::Button::Left {
                    if let Some(pos) = cursor.position_over(bounds).or(cursor.position()) {
                        let (ndc_x, ndc_y, aspect) = cursor_ndc(bounds, pos);
                        if self.tool == PlaterTool::Orbit
                            && !self.paint_stroke_mode
                            && !self.measure_mode
                        {
                            let (origin, dir) = self.camera.ray_from_ndc(ndc_x, ndc_y, aspect);
                            let hit_object = self.pick_solid(origin, dir);
                            return Some(shader::Action::publish(
                                ViewportEvent::SelectObject {
                                    hit_object,
                                    ndc_x,
                                    ndc_y,
                                    aspect,
                                }
                                .into(),
                            ));
                        }
                        return Some(shader::Action::publish(
                            ViewportEvent::Click {
                                ndc_x,
                                ndc_y,
                                aspect,
                            }
                            .into(),
                        ));
                    }
                }
                None
            }
            Event::Mouse(mouse::Event::CursorMoved { .. }) => match state.dragging {
                Some(DragKind::Orbit) => {
                    let pos = cursor.position()?;
                    let last = state.last.replace(pos)?;
                    let dx = pos.x - last.x;
                    let dy = pos.y - last.y;
                    Some(
                        shader::Action::publish(ViewportEvent::Orbit { dx, dy }.into())
                            .and_capture(),
                    )
                }
                Some(DragKind::Pan) => {
                    let pos = cursor.position()?;
                    let last = state.last.replace(pos)?;
                    let (nx, ny, aspect) = cursor_ndc(bounds, pos);
                    let (lx, ly, _) = cursor_ndc(bounds, last);
                    let event = match (
                        self.camera.hit_z0(nx, ny, aspect),
                        self.camera.hit_z0(lx, ly, aspect),
                    ) {
                        (Some(cur), Some(prev)) => ViewportEvent::Pan {
                            world_x: prev.x - cur.x,
                            world_y: prev.y - cur.y,
                        },
                        _ => ViewportEvent::PanScreen {
                            dx: pos.x - last.x,
                            dy: pos.y - last.y,
                        },
                    };
                    Some(shader::Action::publish(event.into()).and_capture())
                }
                Some(DragKind::Tool) => {
                    let pos = cursor.position()?;
                    state.last = Some(pos);
                    let (ndc_x, ndc_y, aspect) = cursor_ndc(bounds, pos);
                    Some(
                        shader::Action::publish(
                            ViewportEvent::Drag {
                                ndc_x,
                                ndc_y,
                                aspect,
                            }
                            .into(),
                        )
                        .and_capture(),
                    )
                }
                Some(DragKind::Paint) => {
                    let pos = cursor.position()?;
                    state.last = Some(pos);
                    let (ndc_x, ndc_y, aspect) = cursor_ndc(bounds, pos);
                    Some(
                        shader::Action::publish(
                            ViewportEvent::PaintStroke {
                                ndc_x,
                                ndc_y,
                                aspect,
                                phase: PaintStrokePhase::Move,
                            }
                            .into(),
                        )
                        .and_capture(),
                    )
                }
                None => {
                    if let Some(pos) = cursor.position_over(bounds) {
                        let (ndc_x, ndc_y, aspect) = cursor_ndc(bounds, pos);
                        Some(shader::Action::publish(
                            ViewportEvent::CursorMoved {
                                ndc_x,
                                ndc_y,
                                aspect,
                                viewport_h: bounds.height,
                            }
                            .into(),
                        ))
                    } else {
                        Some(shader::Action::publish(ViewportEvent::CursorLeft.into()))
                    }
                }
            },
            Event::Mouse(mouse::Event::WheelScrolled { delta }) => {
                cursor.position_over(bounds)?;
                let y = match delta {
                    mouse::ScrollDelta::Lines { y, .. } => *y,
                    mouse::ScrollDelta::Pixels { y, .. } => y / 40.0,
                };
                Some(shader::Action::publish(ViewportEvent::Zoom(y).into()))
            }
            _ => None,
        }
    }

    fn mouse_interaction(
        &self,
        state: &Self::State,
        _bounds: Rectangle,
        _cursor: mouse::Cursor,
    ) -> mouse::Interaction {
        if matches!(state.dragging, Some(DragKind::Paint)) || self.paint_stroke_mode {
            mouse::Interaction::Crosshair
        } else if state.dragging.is_some() {
            mouse::Interaction::Grabbing
        } else if self.tool.is_transform_drag()
            || self.tool == PlaterTool::LayOnFace
            || self.measure_mode
        {
            mouse::Interaction::Pointer
        } else {
            mouse::Interaction::Grab
        }
    }

    fn draw(
        &self,
        _state: &Self::State,
        _cursor: mouse::Cursor,
        _bounds: Rectangle,
    ) -> Self::Primitive {
        let mesh = self.cached_gpu_mesh();
        let tp = self.cached_toolpath_gpu();
        let tp_ranges = if self.toolpaths.is_empty() {
            ToolpathDrawRanges::default()
        } else {
            tp.mesh.draw_ranges_for_moves(self.effective_move_range())
        };
        let gizmos = self.build_gizmo_vertices();
        let toolhead = self.build_toolhead_vertices();
        let translucent_overlays = self.build_translucent_overlay_vertices();
        let overlay_lines = self.build_overlay_line_vertices();
        let solid_transforms: Arc<[Mat4]> = self.solids.iter().map(|s| s.transform).collect();
        let solid_highlights: Arc<[f32]> = self
            .solids
            .iter()
            .map(|s| if s.selected { 0.09 } else { 0.0 })
            .collect();
        let solid_alphas: Arc<[f32]> = self
            .solids
            .iter()
            .map(|s| if s.kind.is_translucent() { 0.40 } else { 1.0 })
            .collect();
        ScenePrimitive {
            camera: self.camera,
            geom_key: mesh.key,
            solid: mesh.solid,
            lines: mesh.lines,
            toolpath_upload_key: tp.color_key,
            toolpath_tubes: tp.mesh.tube_chunks.clone(),
            toolpath_lines: tp.mesh.line_verts.clone(),
            toolpath_ranges: tp_ranges,
            gizmos: Arc::from(gizmos),
            toolhead: Arc::from(toolhead),
            translucent_overlays: Arc::from(translucent_overlays),
            overlay_lines: Arc::from(overlay_lines),
            solid_transforms,
            solid_highlights,
            solid_alphas,
            labels: mesh.labels,
            meshlets: mesh.meshlets,
            bed_verts: mesh.bed_verts,
            overlay_start: mesh.overlay_start,
            overlay_count: mesh.overlay_count,
            rt_positions: mesh.rt_positions,
            rt_indices: mesh.rt_indices,
            rt_instances: mesh.rt_instances,
            realistic: self.realistic,
        }
    }
}

#[derive(Debug)]
pub struct ScenePrimitive {
    camera: OrbitCamera,
    geom_key: u64,
    solid: Arc<[Arc<[Vertex]>]>,
    lines: Arc<[Vertex]>,
    toolpath_upload_key: u64,
    toolpath_tubes: Arc<[Arc<[Vertex]>]>,
    toolpath_lines: Arc<[Vertex]>,
    toolpath_ranges: ToolpathDrawRanges,
    gizmos: Arc<[Vertex]>,
    toolhead: Arc<[Vertex]>,
    translucent_overlays: Arc<[Vertex]>,
    overlay_lines: Arc<[Vertex]>,
    solid_transforms: Arc<[Mat4]>,
    solid_highlights: Arc<[f32]>,
    solid_alphas: Arc<[f32]>,
    labels: Arc<[crate::label::LabelVertex]>,
    meshlets: Arc<[MeshletDraw]>,
    bed_verts: u32,
    overlay_start: u32,
    overlay_count: u32,
    rt_positions: Arc<[[f32; 4]]>,
    rt_indices: Arc<[u32]>,
    rt_instances: Arc<[crate::rt::RtInstance]>,
    realistic: bool,
}

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct Uniforms {
    mvp: [[f32; 4]; 4],
    model: [[f32; 4]; 4],
    light_dir: [f32; 4],
    tint_alpha: [f32; 4],
}

#[repr(C)]
#[derive(Clone, Copy, Debug, bytemuck::Pod, bytemuck::Zeroable)]
pub(crate) struct Vertex {
    pub(crate) position: [f32; 3],
    pub(crate) normal: [f32; 3],
    pub(crate) color: [f32; 3],
}

const _: () = assert!(std::mem::size_of::<Vertex>() == VERTEX_STRIDE as usize);

struct GpuVertBuf {
    buffer: wgpu::Buffer,
    capacity: u64,
    count: u32,
}

/// CPU-side packing so each chunk fits in one `max_buffer_size` allocation.
pub(crate) struct VertexPack {
    chunks: Vec<Vec<Vertex>>,
    chunk_limit: usize,
}

impl VertexPack {
    pub(crate) fn new(chunk_limit: usize) -> Self {
        Self {
            chunks: Vec::new(),
            chunk_limit: (chunk_limit / 3 * 3).max(3),
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.chunks.iter().map(Vec::len).sum()
    }

    pub(crate) fn extend(&mut self, verts: &[Vertex]) {
        let mut offset = 0;
        while offset < verts.len() {
            if self
                .chunks
                .last()
                .is_none_or(|c| self.chunk_limit.saturating_sub(c.len()) < 3)
            {
                self.chunks.push(Vec::with_capacity(
                    (verts.len() - offset).min(self.chunk_limit),
                ));
            }
            let room = (self.chunk_limit - self.chunks.last().map_or(0, Vec::len)) / 3 * 3;
            let take = (verts.len() - offset).min(room) / 3 * 3;
            if take == 0 {
                break;
            }
            self.chunks
                .last_mut()
                .expect("chunk just created")
                .extend_from_slice(&verts[offset..offset + take]);
            offset += take;
        }
    }

    fn push_span(
        &mut self,
        verts: Vec<Vertex>,
        aabb: Aabb3,
        solid_index: usize,
        translucent: bool,
        meshlets: &mut Vec<MeshletDraw>,
    ) {
        if verts.is_empty() {
            return;
        }
        let start = self.len() as u32;
        self.extend(&verts);
        let count = self.len() as u32 - start;
        if count == 0 {
            return;
        }
        meshlets.push(MeshletDraw {
            start,
            count,
            aabb,
            solid_index,
            translucent,
        });
    }

    fn push_arc(
        &mut self,
        verts: Arc<[Vertex]>,
        aabb: Aabb3,
        solid_index: usize,
        translucent: bool,
        meshlets: &mut Vec<MeshletDraw>,
    ) {
        if verts.is_empty() {
            return;
        }
        let start = self.len() as u32;
        self.extend(&verts);
        let count = self.len() as u32 - start;
        if count == 0 {
            return;
        }
        meshlets.push(MeshletDraw {
            start,
            count,
            aabb,
            solid_index,
            translucent,
        });
    }

    pub(crate) fn freeze(self) -> Arc<[Arc<[Vertex]>]> {
        self.chunks
            .into_iter()
            .filter(|c| !c.is_empty())
            .map(Arc::<[Vertex]>::from)
            .collect()
    }
}

pub struct ScenePipeline {
    pipeline: wgpu::RenderPipeline,
    alpha_pipeline: wgpu::RenderPipeline,
    line_pipeline: wgpu::RenderPipeline,
    gizmo_pipeline: wgpu::RenderPipeline,
    label_pipeline: wgpu::RenderPipeline,
    bind_group_layout: wgpu::BindGroupLayout,
    bind_group: wgpu::BindGroup,
    label_bind_group: wgpu::BindGroup,
    uniform_buf: wgpu::Buffer,
    uniform_stride: u32,
    uniform_slots: usize,
    label_uniform_buf: wgpu::Buffer,
    solid_bufs: Vec<GpuVertBuf>,
    line_bufs: Vec<GpuVertBuf>,
    toolpath_tube_bufs: Vec<GpuVertBuf>,
    toolpath_line_bufs: Vec<GpuVertBuf>,
    gizmo_buf: wgpu::Buffer,
    gizmo_capacity: u64,
    toolhead_buf: wgpu::Buffer,
    toolhead_capacity: u64,
    translucent_buf: wgpu::Buffer,
    translucent_capacity: u64,
    overlay_line_buf: wgpu::Buffer,
    overlay_line_capacity: u64,
    label_buf: wgpu::Buffer,
    label_capacity: u64,
    gizmo_count: u32,
    toolhead_count: u32,
    translucent_count: u32,
    overlay_line_count: u32,
    label_count: u32,
    color_format: wgpu::TextureFormat,
    msaa_view: Option<wgpu::TextureView>,
    depth_view: Option<wgpu::TextureView>,
    depth_size: (u32, u32),
    _msaa: Option<wgpu::Texture>,
    _depth: Option<wgpu::Texture>,
    _atlas: wgpu::Texture,
    uploaded_key: u64,
    uploaded_toolpath_key: u64,
    rt: Mutex<Option<crate::rt::RtGpu>>,
}

impl shader::Pipeline for ScenePipeline {
    fn new(device: &wgpu::Device, queue: &wgpu::Queue, format: wgpu::TextureFormat) -> Self {
        Self::create(device, queue, format)
    }
}

impl ScenePipeline {
    fn create(device: &wgpu::Device, queue: &wgpu::Queue, format: wgpu::TextureFormat) -> Self {
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("elysian-gpu-solid"),
            source: wgpu::ShaderSource::Wgsl(include_str!("solid.wgsl").into()),
        });

        let align = device.limits().min_uniform_buffer_offset_alignment.max(256);
        let uniform_size = std::mem::size_of::<Uniforms>() as u32;
        let uniform_stride = uniform_size.div_ceil(align) * align;
        let uniform_slots = 64usize;

        let uniform_buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("elysian-gpu-uniforms"),
            size: u64::from(uniform_stride) * uniform_slots as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        let label_uniform_buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("elysian-gpu-label-uniforms"),
            size: u64::from(uniform_size),
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("elysian-gpu-bgl"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::VERTEX,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: true,
                    min_binding_size: std::num::NonZeroU64::new(u64::from(uniform_size)),
                },
                count: None,
            }],
        });

        let bind_group = create_dynamic_uniform_bind_group(device, &layout, &uniform_buf);

        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("elysian-gpu-pl"),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });

        let vertex_layout = wgpu::VertexBufferLayout {
            array_stride: std::mem::size_of::<Vertex>() as wgpu::BufferAddress,
            step_mode: wgpu::VertexStepMode::Vertex,
            attributes: &[
                wgpu::VertexAttribute {
                    offset: 0,
                    shader_location: 0,
                    format: wgpu::VertexFormat::Float32x3,
                },
                wgpu::VertexAttribute {
                    offset: 12,
                    shader_location: 1,
                    format: wgpu::VertexFormat::Float32x3,
                },
                wgpu::VertexAttribute {
                    offset: 24,
                    shader_location: 2,
                    format: wgpu::VertexFormat::Float32x3,
                },
            ],
        };

        let vertex_buffers = [Some(vertex_layout)];

        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("elysian-gpu-solid-pipeline"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_main"),
                compilation_options: Default::default(),
                buffers: &vertex_buffers,
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_main"),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    blend: Some(wgpu::BlendState::REPLACE),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleList,
                cull_mode: Some(wgpu::Face::Back),
                ..Default::default()
            },
            depth_stencil: Some(wgpu::DepthStencilState {
                format: wgpu::TextureFormat::Depth32Float,
                depth_write_enabled: Some(true),
                depth_compare: Some(wgpu::CompareFunction::Less),
                stencil: wgpu::StencilState::default(),
                bias: wgpu::DepthBiasState::default(),
            }),
            multisample: msaa_state(),
            multiview_mask: None,
            cache: None,
        });

        let alpha_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("elysian-gpu-alpha-pipeline"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_main"),
                compilation_options: Default::default(),
                buffers: &vertex_buffers,
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_main"),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    blend: Some(wgpu::BlendState::ALPHA_BLENDING),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleList,
                cull_mode: None,
                ..Default::default()
            },
            depth_stencil: Some(wgpu::DepthStencilState {
                format: wgpu::TextureFormat::Depth32Float,
                depth_write_enabled: Some(false),
                depth_compare: Some(wgpu::CompareFunction::Less),
                stencil: wgpu::StencilState::default(),
                bias: wgpu::DepthBiasState::default(),
            }),
            multisample: msaa_state(),
            multiview_mask: None,
            cache: None,
        });

        let gizmo_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("elysian-gpu-gizmo-pipeline"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_main"),
                compilation_options: Default::default(),
                buffers: &vertex_buffers,
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_main"),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    blend: Some(wgpu::BlendState::REPLACE),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            primitive: gizmo_primitive_state(),
            depth_stencil: Some(wgpu::DepthStencilState {
                format: wgpu::TextureFormat::Depth32Float,
                depth_write_enabled: Some(false),
                depth_compare: Some(wgpu::CompareFunction::Always),
                stencil: wgpu::StencilState::default(),
                bias: wgpu::DepthBiasState::default(),
            }),
            multisample: msaa_state(),
            multiview_mask: None,
            cache: None,
        });

        let line_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("elysian-gpu-line-pipeline"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_main"),
                compilation_options: Default::default(),
                buffers: &vertex_buffers,
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_main"),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    blend: Some(wgpu::BlendState::REPLACE),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::LineList,
                cull_mode: None,
                ..Default::default()
            },
            depth_stencil: Some(wgpu::DepthStencilState {
                format: wgpu::TextureFormat::Depth32Float,
                depth_write_enabled: Some(true),
                depth_compare: Some(wgpu::CompareFunction::Less),
                stencil: wgpu::StencilState::default(),
                bias: wgpu::DepthBiasState::default(),
            }),
            multisample: msaa_state(),
            multiview_mask: None,
            cache: None,
        });

        let solid_bufs = vec![GpuVertBuf {
            buffer: empty_vertex_buffer(device, 4096, "elysian-gpu-solid-verts"),
            capacity: 4096,
            count: 0,
        }];
        let line_bufs = vec![GpuVertBuf {
            buffer: empty_vertex_buffer(device, 4096, "elysian-gpu-line-verts"),
            capacity: 4096,
            count: 0,
        }];
        let toolpath_tube_bufs = vec![GpuVertBuf {
            buffer: empty_vertex_buffer(device, 4096, "elysian-gpu-toolpath-tubes"),
            capacity: 4096,
            count: 0,
        }];
        let toolpath_line_bufs = vec![GpuVertBuf {
            buffer: empty_vertex_buffer(device, 1024, "elysian-gpu-toolpath-lines"),
            capacity: 1024,
            count: 0,
        }];
        let gizmo_buf = empty_vertex_buffer(device, 1024, "elysian-gpu-gizmo-verts");
        let toolhead_buf = empty_vertex_buffer(device, 512, "elysian-gpu-toolhead-verts");
        let translucent_buf = empty_vertex_buffer(device, 64, "elysian-gpu-translucent-verts");
        let overlay_line_buf = empty_vertex_buffer(device, 256, "elysian-gpu-overlay-lines");
        let (label_pipeline, label_bind_group, label_buf, atlas_texture) =
            label_gpu(device, queue, format, &label_uniform_buf);

        Self {
            pipeline,
            alpha_pipeline,
            line_pipeline,
            gizmo_pipeline,
            label_pipeline,
            bind_group_layout: layout,
            bind_group,
            label_bind_group,
            uniform_buf,
            uniform_stride,
            uniform_slots,
            label_uniform_buf,
            solid_bufs,
            line_bufs,
            toolpath_tube_bufs,
            toolpath_line_bufs,
            gizmo_buf,
            gizmo_capacity: 1024,
            toolhead_buf,
            toolhead_capacity: 512,
            translucent_buf,
            translucent_capacity: 64,
            overlay_line_buf,
            overlay_line_capacity: 256,
            label_buf,
            label_capacity: 256,
            gizmo_count: 0,
            toolhead_count: 0,
            translucent_count: 0,
            overlay_line_count: 0,
            label_count: 0,
            color_format: format,
            msaa_view: None,
            depth_view: None,
            depth_size: (0, 0),
            _msaa: None,
            _depth: None,
            _atlas: atlas_texture,
            uploaded_key: u64::MAX,
            uploaded_toolpath_key: u64::MAX,
            rt: Mutex::new(crate::rt::RtGpu::try_new(device, format, SAMPLE_COUNT)),
        }
    }

    fn ensure_uniform_slots(&mut self, device: &wgpu::Device, needed: usize) {
        if needed <= self.uniform_slots {
            return;
        }
        let next = needed.next_power_of_two().max(64);
        self.uniform_buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("elysian-gpu-uniforms"),
            size: u64::from(self.uniform_stride) * next as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        self.bind_group =
            create_dynamic_uniform_bind_group(device, &self.bind_group_layout, &self.uniform_buf);
        self.uniform_slots = next;
    }

    fn ensure_targets(&mut self, device: &wgpu::Device, width: u32, height: u32) {
        let width = width.max(1);
        let height = height.max(1);
        if self.depth_size == (width, height)
            && self.depth_view.is_some()
            && self.msaa_view.is_some()
        {
            return;
        }
        let size = wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        };
        let msaa = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("elysian-gpu-msaa"),
            size,
            mip_level_count: 1,
            sample_count: SAMPLE_COUNT,
            dimension: wgpu::TextureDimension::D2,
            format: self.color_format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            view_formats: &[],
        });
        let depth = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("elysian-gpu-depth"),
            size,
            mip_level_count: 1,
            sample_count: SAMPLE_COUNT,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Depth32Float,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            view_formats: &[],
        });
        self.msaa_view = Some(msaa.create_view(&wgpu::TextureViewDescriptor::default()));
        self.depth_view = Some(depth.create_view(&wgpu::TextureViewDescriptor::default()));
        self._msaa = Some(msaa);
        self._depth = Some(depth);
        self.depth_size = (width, height);
    }
}

impl shader::Primitive for ScenePrimitive {
    type Pipeline = ScenePipeline;

    fn prepare(
        &self,
        pipeline: &mut ScenePipeline,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        bounds: &Rectangle,
        viewport: &Viewport,
    ) {
        let size = viewport.physical_size();
        pipeline.ensure_targets(device, size.width, size.height);

        // Match the pane we `set_viewport` to in `render`, not the full window.
        let aspect = pane_aspect(*bounds);
        let proj = self.camera.perspective(aspect);
        let view = self.camera.view_matrix();
        let vp = proj * view;
        let light = (self.camera.eye() - self.camera.target).normalize();

        let needed_slots = 2 + self.solid_transforms.len();
        pipeline.ensure_uniform_slots(device, needed_slots);
        let stride = u64::from(pipeline.uniform_stride);

        let identity_uniform = Uniforms {
            mvp: vp.to_cols_array_2d(),
            model: Mat4::IDENTITY.to_cols_array_2d(),
            light_dir: [light.x, light.y, light.z, 0.0],
            tint_alpha: [0.0, 0.0, 0.0, 1.0],
        };
        queue.write_buffer(
            &pipeline.uniform_buf,
            0,
            bytemuck::bytes_of(&identity_uniform),
        );
        queue.write_buffer(
            &pipeline.label_uniform_buf,
            0,
            bytemuck::bytes_of(&identity_uniform),
        );

        // Slot 1: identity translucent overlay (Cut plane).
        let cut_uniform = Uniforms {
            mvp: vp.to_cols_array_2d(),
            model: Mat4::IDENTITY.to_cols_array_2d(),
            light_dir: [light.x, light.y, light.z, 0.0],
            tint_alpha: [0.0, 0.0, 0.0, 0.35],
        };
        queue.write_buffer(
            &pipeline.uniform_buf,
            stride,
            bytemuck::bytes_of(&cut_uniform),
        );

        // Slots 2..: per-solid live GPU model matrix + selection highlight + translucency.
        for (i, &model) in self.solid_transforms.iter().enumerate() {
            let hi = self.solid_highlights.get(i).copied().unwrap_or(0.0);
            let alpha = self.solid_alphas.get(i).copied().unwrap_or(1.0);
            let u = Uniforms {
                mvp: (vp * model).to_cols_array_2d(),
                model: model.to_cols_array_2d(),
                light_dir: [light.x, light.y, light.z, 0.0],
                tint_alpha: [hi, hi, hi, alpha],
            };
            queue.write_buffer(
                &pipeline.uniform_buf,
                (2 + i) as u64 * stride,
                bytemuck::bytes_of(&u),
            );
        }

        if pipeline.uploaded_key != self.geom_key {
            upload_vert_chunks(
                device,
                queue,
                &mut pipeline.solid_bufs,
                self.solid.iter().map(|c| c.as_ref()),
                3,
                "elysian-gpu-solid-verts",
            );
            upload_vert_chunks(
                device,
                queue,
                &mut pipeline.line_bufs,
                std::iter::once(self.lines.as_ref()),
                2,
                "elysian-gpu-line-verts",
            );
            pipeline.label_count = upload_labels(
                device,
                queue,
                &mut pipeline.label_buf,
                &mut pipeline.label_capacity,
                &self.labels,
            );
            pipeline.uploaded_key = self.geom_key;
        }
        if pipeline.uploaded_toolpath_key != self.toolpath_upload_key {
            upload_vert_chunks(
                device,
                queue,
                &mut pipeline.toolpath_tube_bufs,
                self.toolpath_tubes.iter().map(|c| c.as_ref()),
                3,
                "elysian-gpu-toolpath-tubes",
            );
            upload_vert_chunks(
                device,
                queue,
                &mut pipeline.toolpath_line_bufs,
                std::iter::once(self.toolpath_lines.as_ref()),
                2,
                "elysian-gpu-toolpath-lines",
            );
            pipeline.uploaded_toolpath_key = self.toolpath_upload_key;
        }
        pipeline.gizmo_count = upload_vertices(
            device,
            queue,
            &mut pipeline.gizmo_buf,
            &mut pipeline.gizmo_capacity,
            &self.gizmos,
            "elysian-gpu-gizmo-verts",
        );
        pipeline.toolhead_count = upload_vertices(
            device,
            queue,
            &mut pipeline.toolhead_buf,
            &mut pipeline.toolhead_capacity,
            &self.toolhead,
            "elysian-gpu-toolhead-verts",
        );
        pipeline.translucent_count = upload_vertices(
            device,
            queue,
            &mut pipeline.translucent_buf,
            &mut pipeline.translucent_capacity,
            &self.translucent_overlays,
            "elysian-gpu-translucent-verts",
        );
        pipeline.overlay_line_count = upload_vertices(
            device,
            queue,
            &mut pipeline.overlay_line_buf,
            &mut pipeline.overlay_line_capacity,
            &self.overlay_lines,
            "elysian-gpu-overlay-lines",
        );

        if self.realistic {
            let mut rt = pipeline.rt.lock().unwrap_or_else(|err| err.into_inner());
            if let Some(rt) = rt.as_mut() {
                let scale = viewport.scale_factor();
                let rw = (bounds.width * scale).round().max(1.0) as u32;
                let rh = (bounds.height * scale).round().max(1.0) as u32;
                rt.resize(device, rw, rh);
                rt.write_camera(queue, view, proj, light, self.camera.eye());
                rt.upload_geom(
                    device,
                    queue,
                    self.geom_key,
                    &self.rt_positions,
                    &self.rt_indices,
                    &self.rt_instances,
                );
                rt.ensure_bind_group(device);
            }
        }
    }

    fn draw(&self, _pipeline: &ScenePipeline, _render_pass: &mut wgpu::RenderPass<'_>) -> bool {
        false
    }

    fn render(
        &self,
        pipeline: &ScenePipeline,
        encoder: &mut wgpu::CommandEncoder,
        target: &wgpu::TextureView,
        clip_bounds: &Rectangle<u32>,
    ) {
        let Some(msaa_view) = pipeline.msaa_view.as_ref() else {
            return;
        };
        let Some(depth_view) = pipeline.depth_view.as_ref() else {
            return;
        };

        let pane_w = clip_bounds.width.max(1);
        let pane_h = clip_bounds.height.max(1);
        let mut rt = pipeline.rt.lock().unwrap_or_else(|err| err.into_inner());
        let meshlet_verts: u32 = self.meshlets.iter().map(|m| m.count).sum();
        let raster_verts = meshlet_verts
            .saturating_add(self.toolpath_ranges.tube_count)
            .saturating_add(self.toolpath_ranges.line_count);
        if self.realistic && raster_verts == 0 {
            if let Some(gpu) = rt.as_mut() {
                gpu.build_and_trace(encoder, &self.rt_instances);
            }
        }
        let do_rt = viewport_blits_rt(
            self.realistic,
            rt.as_ref().is_some_and(|gpu| gpu.is_ready()),
            self.rt_instances.len(),
            raster_verts,
        );

        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("elysian-gpu-viewport"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: msaa_view,
                resolve_target: Some(target),
                depth_slice: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color {
                        r: 0.07,
                        g: 0.075,
                        b: 0.09,
                        a: 1.0,
                    }),
                    store: wgpu::StoreOp::Discard,
                },
            })],
            depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                view: depth_view,
                depth_ops: Some(wgpu::Operations {
                    load: wgpu::LoadOp::Clear(1.0),
                    store: wgpu::StoreOp::Discard,
                }),
                stencil_ops: None,
            }),
            timestamp_writes: None,
            occlusion_query_set: None,
            multiview_mask: None,
        });

        let vp_w = pane_w as f32;
        let vp_h = pane_h as f32;
        pass.set_viewport(
            clip_bounds.x as f32,
            clip_bounds.y as f32,
            vp_w,
            vp_h,
            0.0,
            1.0,
        );
        pass.set_scissor_rect(clip_bounds.x, clip_bounds.y, pane_w, pane_h);

        let stride = pipeline.uniform_stride;
        if do_rt {
            if let Some(gpu) = rt.as_ref() {
                gpu.blit(&mut pass);
            }
        } else if pipeline.solid_bufs.iter().any(|b| b.count > 0) {
            pass.set_pipeline(&pipeline.pipeline);
            pass.set_bind_group(0, &pipeline.bind_group, &[0]);
            draw_vert_span(&mut pass, &pipeline.solid_bufs, 0, self.bed_verts);
        }
        // Grid under the model so PEI lines cannot punch through the cube.
        if pipeline.line_bufs.iter().any(|b| b.count > 0) {
            pass.set_pipeline(&pipeline.line_pipeline);
            pass.set_bind_group(0, &pipeline.bind_group, &[0]);
            for buf in &pipeline.line_bufs {
                if buf.count == 0 {
                    continue;
                }
                pass.set_vertex_buffer(0, buf.buffer.slice(..));
                pass.draw(0..buf.count, 0..1);
            }
        }
        if !do_rt && pipeline.solid_bufs.iter().any(|b| b.count > 0) {
            let aspect = (vp_w / vp_h.max(1.0)).max(0.1);
            let proj = self.camera.perspective(aspect);
            let planes = crate::meshlet::frustum_planes(proj * self.camera.view_matrix());

            // 1) Opaque model solids (with per-solid live GPU model matrix & selection highlight).
            pass.set_pipeline(&pipeline.pipeline);
            let mut bound_slot: Option<usize> = None;
            let mut has_translucent = false;
            for meshlet in self.meshlets.iter() {
                if meshlet.count == 0 {
                    continue;
                }
                if meshlet.translucent {
                    has_translucent = true;
                    continue;
                }
                let xf = self
                    .solid_transforms
                    .get(meshlet.solid_index)
                    .copied()
                    .unwrap_or(Mat4::IDENTITY);
                let world_aabb = transform_aabb(meshlet.aabb, xf);
                if !crate::meshlet::aabb_in_frustum(world_aabb, &planes) {
                    continue;
                }
                let slot = if meshlet.solid_index < self.solid_transforms.len() {
                    2 + meshlet.solid_index
                } else {
                    0
                };
                if bound_slot != Some(slot) {
                    pass.set_bind_group(0, &pipeline.bind_group, &[slot as u32 * stride]);
                    bound_slot = Some(slot);
                }
                draw_vert_span(
                    &mut pass,
                    &pipeline.solid_bufs,
                    meshlet.start,
                    meshlet.count,
                );
            }
            if self.overlay_count > 0 {
                pass.set_bind_group(0, &pipeline.bind_group, &[0]);
                draw_vert_span(
                    &mut pass,
                    &pipeline.solid_bufs,
                    self.overlay_start,
                    self.overlay_count,
                );
            }

            // 2) Translucent modifier / negative / support-modifier volumes.
            if has_translucent {
                pass.set_pipeline(&pipeline.alpha_pipeline);
                let mut bound_alpha: Option<usize> = None;
                for meshlet in self.meshlets.iter() {
                    if meshlet.count == 0 || !meshlet.translucent {
                        continue;
                    }
                    let xf = self
                        .solid_transforms
                        .get(meshlet.solid_index)
                        .copied()
                        .unwrap_or(Mat4::IDENTITY);
                    let world_aabb = transform_aabb(meshlet.aabb, xf);
                    if !crate::meshlet::aabb_in_frustum(world_aabb, &planes) {
                        continue;
                    }
                    let slot = if meshlet.solid_index < self.solid_transforms.len() {
                        2 + meshlet.solid_index
                    } else {
                        0
                    };
                    if bound_alpha != Some(slot) {
                        pass.set_bind_group(0, &pipeline.bind_group, &[slot as u32 * stride]);
                        bound_alpha = Some(slot);
                    }
                    draw_vert_span(
                        &mut pass,
                        &pipeline.solid_bufs,
                        meshlet.start,
                        meshlet.count,
                    );
                }
            }
        } else if do_rt && self.overlay_count > 0 {
            pass.set_pipeline(&pipeline.pipeline);
            pass.set_bind_group(0, &pipeline.bind_group, &[0]);
            draw_vert_span(
                &mut pass,
                &pipeline.solid_bufs,
                self.overlay_start,
                self.overlay_count,
            );
        }
        // 3D volumetric extruded toolpath tubes & markers (O(1) range-sliced per layer/move).
        if self.toolpath_ranges.tube_count > 0
            && pipeline.toolpath_tube_bufs.iter().any(|b| b.count > 0)
        {
            pass.set_pipeline(&pipeline.pipeline);
            pass.set_bind_group(0, &pipeline.bind_group, &[0]);
            draw_vert_span(
                &mut pass,
                &pipeline.toolpath_tube_bufs,
                self.toolpath_ranges.tube_start,
                self.toolpath_ranges.tube_count,
            );
        }
        // Crisp thin travel & thin-mode extrusion lines (O(1) range-sliced per layer/move).
        if self.toolpath_ranges.line_count > 0
            && pipeline.toolpath_line_bufs.iter().any(|b| b.count > 0)
        {
            pass.set_pipeline(&pipeline.line_pipeline);
            pass.set_bind_group(0, &pipeline.bind_group, &[0]);
            draw_vert_span(
                &mut pass,
                &pipeline.toolpath_line_bufs,
                self.toolpath_ranges.line_start,
                self.toolpath_ranges.line_count,
            );
        }
        // Preview Playback 3D Nozzle / Toolhead indicator at active move endpoint.
        if pipeline.toolhead_count > 0 {
            pass.set_pipeline(&pipeline.pipeline);
            pass.set_bind_group(0, &pipeline.bind_group, &[0]);
            pass.set_vertex_buffer(0, pipeline.toolhead_buf.slice(..));
            pass.draw(0..pipeline.toolhead_count, 0..1);
        }
        // Dynamic wireframe overlays (selection bounding box, modifier outlines, Cut border).
        if pipeline.overlay_line_count > 0 {
            pass.set_pipeline(&pipeline.line_pipeline);
            pass.set_bind_group(0, &pipeline.bind_group, &[0]);
            pass.set_vertex_buffer(0, pipeline.overlay_line_buf.slice(..));
            pass.draw(0..pipeline.overlay_line_count, 0..1);
        }
        // Translucent 3D Cut plane.
        if pipeline.translucent_count > 0 {
            pass.set_pipeline(&pipeline.alpha_pipeline);
            pass.set_bind_group(0, &pipeline.bind_group, &[stride]);
            pass.set_vertex_buffer(0, pipeline.translucent_buf.slice(..));
            pass.draw(0..pipeline.translucent_count, 0..1);
        }
        if pipeline.gizmo_count > 0 {
            pass.set_pipeline(&pipeline.gizmo_pipeline);
            pass.set_bind_group(0, &pipeline.bind_group, &[0]);
            pass.set_vertex_buffer(0, pipeline.gizmo_buf.slice(..));
            pass.draw(0..pipeline.gizmo_count, 0..1);
        }
        if pipeline.label_count > 0 {
            pass.set_pipeline(&pipeline.label_pipeline);
            pass.set_bind_group(0, &pipeline.label_bind_group, &[]);
            pass.set_vertex_buffer(0, pipeline.label_buf.slice(..));
            pass.draw(0..pipeline.label_count, 0..1);
        }
    }
}

fn create_dynamic_uniform_bind_group(
    device: &wgpu::Device,
    layout: &wgpu::BindGroupLayout,
    buffer: &wgpu::Buffer,
) -> wgpu::BindGroup {
    device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("elysian-gpu-bg"),
        layout,
        entries: &[wgpu::BindGroupEntry {
            binding: 0,
            resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                buffer,
                offset: 0,
                size: std::num::NonZeroU64::new(std::mem::size_of::<Uniforms>() as u64),
            }),
        }],
    })
}

fn aligned_chunk_verts(max_buffer_size: u64, stride: u64, align: u64) -> usize {
    let max_count = max_buffer_size / stride.max(1);
    let n = (max_count / align.max(1)) * align.max(1);
    n.max(align.max(1)) as usize
}

/// Map a concatenated vertex span onto per-buffer ranges (may cross chunks).
fn for_chunk_span(
    start: u32,
    count: u32,
    chunk_counts: &[u32],
    mut emit: impl FnMut(usize, u32, u32),
) {
    if count == 0 {
        return;
    }
    let end = start.saturating_add(count);
    let mut acc = 0u32;
    for (i, &n) in chunk_counts.iter().enumerate() {
        if n == 0 {
            continue;
        }
        let chunk_end = acc.saturating_add(n);
        if end <= acc {
            break;
        }
        if start < chunk_end {
            let local_start = start.saturating_sub(acc).min(n);
            let local_end = end.saturating_sub(acc).min(n);
            if local_end > local_start {
                emit(i, local_start, local_end - local_start);
            }
        }
        acc = chunk_end;
    }
}

fn draw_vert_span(pass: &mut wgpu::RenderPass<'_>, bufs: &[GpuVertBuf], start: u32, count: u32) {
    let counts: Vec<u32> = bufs.iter().map(|b| b.count).collect();
    for_chunk_span(start, count, &counts, |i, local_start, n| {
        if let Some(buf) = bufs.get(i) {
            pass.set_vertex_buffer(0, buf.buffer.slice(..));
            pass.draw(local_start..local_start + n, 0..1);
        }
    });
}

fn upload_vert_chunks<'a>(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    bufs: &mut Vec<GpuVertBuf>,
    chunks: impl IntoIterator<Item = &'a [Vertex]>,
    align: usize,
    label: &str,
) {
    let max = aligned_chunk_verts(device.limits().max_buffer_size, VERTEX_STRIDE, align as u64)
        .max(align);
    let pieces: Vec<&[Vertex]> = chunks
        .into_iter()
        .flat_map(|c| c.chunks(max))
        .filter(|p| !p.is_empty())
        .collect();
    if pieces.is_empty() {
        for buf in bufs.iter_mut() {
            buf.count = 0;
        }
        return;
    }
    if bufs.len() > pieces.len() {
        bufs.truncate(pieces.len());
    }
    while bufs.len() < pieces.len() {
        bufs.push(GpuVertBuf {
            buffer: empty_vertex_buffer(device, 64, label),
            capacity: 64,
            count: 0,
        });
    }
    for (gpu, piece) in bufs.iter_mut().zip(pieces) {
        gpu.count = upload_vertices(
            device,
            queue,
            &mut gpu.buffer,
            &mut gpu.capacity,
            piece,
            label,
        );
    }
}

#[cfg(test)]
fn vertex_draw_range(start: u32, count: u32, limit: u32) -> Option<std::ops::Range<u32>> {
    if count == 0 || start >= limit {
        return None;
    }
    let end = start.saturating_add(count).min(limit);
    (end > start).then_some(start..end)
}

/// Grow to a power of two, but never past `max_buffer_size / stride`.
fn grow_element_count(needed: u64, stride: u64, max_buffer_size: u64) -> u64 {
    let max_count = (max_buffer_size / stride.max(1)).max(1);
    let upload = needed.min(max_count);
    if upload == 0 {
        return 64.min(max_count).max(1);
    }
    upload
        .next_power_of_two()
        .max(64)
        .min(max_count)
        .max(upload)
}

fn empty_vertex_buffer(device: &wgpu::Device, count: u64, label: &str) -> wgpu::Buffer {
    let max_count = (device.limits().max_buffer_size / VERTEX_STRIDE).max(1);
    let count = count.min(max_count).max(1);
    device.create_buffer(&wgpu::BufferDescriptor {
        label: Some(label),
        size: count * VERTEX_STRIDE,
        usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    })
}

fn empty_label_buffer(device: &wgpu::Device, count: u64) -> wgpu::Buffer {
    let stride = std::mem::size_of::<crate::label::LabelVertex>() as u64;
    let max_count = (device.limits().max_buffer_size / stride).max(1);
    let count = count.min(max_count).max(1);
    device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("elysian-gpu-label-verts"),
        size: count * stride,
        usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    })
}

fn upload_vertices(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    buffer: &mut wgpu::Buffer,
    capacity: &mut u64,
    verts: &[Vertex],
    label: &str,
) -> u32 {
    let needed = verts.len() as u64;
    if needed == 0 {
        return 0;
    }
    let max_size = device.limits().max_buffer_size;
    let max_count = (max_size / VERTEX_STRIDE).max(1);
    let upload = needed.min(max_count);
    if upload > *capacity {
        *capacity = grow_element_count(upload, VERTEX_STRIDE, max_size);
        *buffer = empty_vertex_buffer(device, *capacity, label);
    }
    if upload < needed {
        tracing::warn!(
            label,
            needed,
            upload,
            "mesh exceeds a single GPU buffer; this piece should have been split"
        );
    }
    queue.write_buffer(buffer, 0, bytemuck::cast_slice(&verts[..upload as usize]));
    upload as u32
}

fn upload_labels(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    buffer: &mut wgpu::Buffer,
    capacity: &mut u64,
    verts: &[crate::label::LabelVertex],
) -> u32 {
    let needed = verts.len() as u64;
    if needed == 0 {
        return 0;
    }
    let stride = std::mem::size_of::<crate::label::LabelVertex>() as u64;
    let max_size = device.limits().max_buffer_size;
    let max_count = (max_size / stride).max(1);
    let upload = needed.min(max_count);
    if upload > *capacity {
        *capacity = grow_element_count(upload, stride, max_size);
        *buffer = empty_label_buffer(device, *capacity);
    }
    queue.write_buffer(buffer, 0, bytemuck::cast_slice(&verts[..upload as usize]));
    upload as u32
}

fn label_gpu(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    format: wgpu::TextureFormat,
    uniform_buf: &wgpu::Buffer,
) -> (
    wgpu::RenderPipeline,
    wgpu::BindGroup,
    wgpu::Buffer,
    wgpu::Texture,
) {
    let atlas = crate::label::atlas();
    let texture = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("elysian-gpu-label-atlas"),
        size: wgpu::Extent3d {
            width: atlas.width,
            height: atlas.height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::R8Unorm,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    });
    queue.write_texture(
        wgpu::TexelCopyTextureInfo {
            texture: &texture,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        &atlas.pixels,
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(atlas.stride),
            rows_per_image: Some(atlas.height),
        },
        wgpu::Extent3d {
            width: atlas.width,
            height: atlas.height,
            depth_or_array_layers: 1,
        },
    );
    let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
    let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
        label: Some("elysian-gpu-label-sampler"),
        address_mode_u: wgpu::AddressMode::ClampToEdge,
        address_mode_v: wgpu::AddressMode::ClampToEdge,
        mag_filter: wgpu::FilterMode::Linear,
        min_filter: wgpu::FilterMode::Linear,
        ..Default::default()
    });
    let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("elysian-gpu-label"),
        source: wgpu::ShaderSource::Wgsl(include_str!("label.wgsl").into()),
    });
    let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("elysian-gpu-label-bgl"),
        entries: &[
            wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::VERTEX,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            },
            wgpu::BindGroupLayoutEntry {
                binding: 1,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Texture {
                    sample_type: wgpu::TextureSampleType::Float { filterable: true },
                    view_dimension: wgpu::TextureViewDimension::D2,
                    multisampled: false,
                },
                count: None,
            },
            wgpu::BindGroupLayoutEntry {
                binding: 2,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                count: None,
            },
        ],
    });
    let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("elysian-gpu-label-bg"),
        layout: &layout,
        entries: &[
            wgpu::BindGroupEntry {
                binding: 0,
                resource: uniform_buf.as_entire_binding(),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: wgpu::BindingResource::TextureView(&view),
            },
            wgpu::BindGroupEntry {
                binding: 2,
                resource: wgpu::BindingResource::Sampler(&sampler),
            },
        ],
    });
    let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some("elysian-gpu-label-pl"),
        bind_group_layouts: &[Some(&layout)],
        immediate_size: 0,
    });
    let vertex_layout = wgpu::VertexBufferLayout {
        array_stride: std::mem::size_of::<crate::label::LabelVertex>() as wgpu::BufferAddress,
        step_mode: wgpu::VertexStepMode::Vertex,
        attributes: &[
            wgpu::VertexAttribute {
                offset: 0,
                shader_location: 0,
                format: wgpu::VertexFormat::Float32x3,
            },
            wgpu::VertexAttribute {
                offset: 12,
                shader_location: 1,
                format: wgpu::VertexFormat::Float32x2,
            },
            wgpu::VertexAttribute {
                offset: 20,
                shader_location: 2,
                format: wgpu::VertexFormat::Float32x3,
            },
        ],
    };
    let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("elysian-gpu-label-pipeline"),
        layout: Some(&pipeline_layout),
        vertex: wgpu::VertexState {
            module: &shader,
            entry_point: Some("vs_main"),
            compilation_options: Default::default(),
            buffers: &[Some(vertex_layout)],
        },
        fragment: Some(wgpu::FragmentState {
            module: &shader,
            entry_point: Some("fs_main"),
            compilation_options: Default::default(),
            targets: &[Some(wgpu::ColorTargetState {
                format,
                blend: Some(wgpu::BlendState::ALPHA_BLENDING),
                write_mask: wgpu::ColorWrites::ALL,
            })],
        }),
        primitive: wgpu::PrimitiveState {
            topology: wgpu::PrimitiveTopology::TriangleList,
            cull_mode: None,
            ..Default::default()
        },
        depth_stencil: Some(wgpu::DepthStencilState {
            format: wgpu::TextureFormat::Depth32Float,
            depth_write_enabled: Some(false),
            depth_compare: Some(wgpu::CompareFunction::Less),
            stencil: wgpu::StencilState::default(),
            bias: wgpu::DepthBiasState::default(),
        }),
        multisample: msaa_state(),
        multiview_mask: None,
        cache: None,
    });
    (
        pipeline,
        bind_group,
        empty_label_buffer(device, 256),
        texture,
    )
}

fn shade_solid_chunks(solid: &mut SceneSolid, mut progress: impl FnMut(usize, usize)) {
    if solid.meshlets.is_empty() {
        solid.clusterize();
    }
    let total = solid.meshlets.len();
    if total == 0 {
        solid.gpu_chunks = Some(Arc::from([]));
        progress(0, 0);
        return;
    }
    const BATCH: usize = 256;
    let color = solid.effective_color();
    let mut out = Vec::with_capacity(total);
    for chunk in solid.meshlets.chunks(BATCH) {
        let part: Vec<(Arc<[Vertex]>, Aabb3)> = chunk
            .par_iter()
            .map(|m| {
                let verts =
                    mesh_vertices_range(&solid.mesh, m.first_tri, m.tri_count, color, usize::MAX);
                (Arc::<[Vertex]>::from(verts), m.aabb)
            })
            .collect();
        out.extend(part);
        progress(out.len(), total);
    }
    solid.gpu_chunks = Some(Arc::from(out));
}

fn overlay_vertices(mesh: &TriangleMesh, paints: &[(usize, [f32; 3])]) -> Vec<Vertex> {
    let center = mesh_center(mesh);
    let mut out = Vec::new();
    for &(i, color) in paints {
        let Some(idx) = mesh.indices.get(i).copied() else {
            continue;
        };
        let [a, b, c] = mesh.triangle(idx);
        let (pts, n) = outward_triangle(a, b, c, center);
        let lift = n * 0.08;
        let n3 = [n.x, n.y, n.z];
        for p in pts {
            let p = p + lift;
            out.push(Vertex {
                position: [p.x, p.y, p.z],
                normal: n3,
                color,
            });
        }
    }
    out
}

pub fn paint_overlay_color(enforcer: bool) -> [f32; 3] {
    if enforcer {
        PAINT_ENFORCER
    } else {
        PAINT_BLOCKER
    }
}

fn mesh_center(mesh: &TriangleMesh) -> Vec3 {
    mesh.aabb()
        .map(|a| (a.min + a.max) * 0.5)
        .unwrap_or(Vec3::ZERO)
}

/// CCW from the outside of the AABB so GPU back-face culling keeps the shell.
pub fn outward_triangle(a: Vec3, b: Vec3, c: Vec3, center: Vec3) -> ([Vec3; 3], Vec3) {
    let n = (b - a).cross(c - a);
    let centroid = (a + b + c) / 3.0;
    if n.dot(centroid - center) < 0.0 {
        ([a, c, b], (-n).normalize_or_zero())
    } else {
        ([a, b, c], n.normalize_or_zero())
    }
}

#[cfg(test)]
fn mesh_vertices(mesh: &TriangleMesh, color: [f32; 3], max_verts: usize) -> Vec<Vertex> {
    mesh_vertices_range(mesh, 0, mesh.indices.len() as u32, color, max_verts)
}

fn mesh_vertices_range(
    mesh: &TriangleMesh,
    first_tri: u32,
    tri_count: u32,
    color: [f32; 3],
    max_verts: usize,
) -> Vec<Vertex> {
    let center = mesh_center(mesh);
    let start = first_tri as usize;
    let max_tris = max_verts / 3;
    let end = (start + tri_count as usize)
        .min(mesh.indices.len())
        .min(start.saturating_add(max_tris));
    let mut out = Vec::with_capacity(end.saturating_sub(start) * 3);
    for idx in &mesh.indices[start..end] {
        let [a, b, c] = mesh.triangle(*idx);
        let (pts, n) = outward_triangle(a, b, c, center);
        let n = [n.x, n.y, n.z];
        for p in pts {
            out.push(Vertex {
                position: [p.x, p.y, p.z],
                normal: n,
                color,
            });
        }
    }
    out
}

fn bed_solids(bed: &BedShape) -> Vec<Vertex> {
    let mut out = fill_poly(&bed.printable, -0.15, BED);
    let (left, right) = bed.visible_only_rects();
    if let Some(rect) = left {
        out.extend(fill_rect(rect, -0.08, LEFT_ONLY));
    }
    if let Some(rect) = right {
        out.extend(fill_rect(rect, -0.08, RIGHT_ONLY));
    }
    if bed.exclude.len() >= 3 {
        out.extend(fill_poly(&bed.exclude, -0.05, EXCLUDE));
    }
    out
}

fn fill_rect(rect: BedRect, z: f32, color: [f32; 3]) -> Vec<Vertex> {
    fill_poly(
        &[
            (rect.x, rect.y),
            (rect.max_x(), rect.y),
            (rect.max_x(), rect.max_y()),
            (rect.x, rect.max_y()),
        ],
        z,
        color,
    )
}

fn fill_poly(pts: &[(f32, f32)], z: f32, color: [f32; 3]) -> Vec<Vertex> {
    if pts.len() < 3 {
        return Vec::new();
    }
    let n = [0.0, 0.0, 1.0];
    let mut out = Vec::with_capacity((pts.len() - 2) * 3);
    for i in 1..pts.len().saturating_sub(1) {
        for &(x, y) in &[pts[0], pts[i], pts[i + 1]] {
            out.push(Vertex {
                position: [x, y, z],
                normal: n,
                color,
            });
        }
    }
    out
}

fn grid_vertices(bed: &BedShape) -> Vec<Vertex> {
    let (x0, y0, x1, y1) = bed.printable_aabb();
    let step = 10.0_f32;
    let z = GRID_Z;
    let n = [0.0, 0.0, 1.0];
    let mut out = Vec::new();
    let mut x = (x0 / step).floor() * step;
    while x <= x1 + 0.01 {
        if x >= x0 - 0.01 {
            push_line(&mut out, [x, y0, z], [x, y1, z], n, GRID);
        }
        x += step;
    }
    let mut y = (y0 / step).floor() * step;
    while y <= y1 + 0.01 {
        if y >= y0 - 0.01 {
            push_line(&mut out, [x0, y, z], [x1, y, z], n, GRID);
        }
        y += step;
    }
    out
}

#[cfg(test)]
fn gizmo_arrows(origin: Vec3, len: f32) -> Vec<Vertex> {
    let mut out = Vec::new();
    gizmo_arrows_highlighted(&mut out, origin, len, None);
    out
}

fn gizmo_arrows_highlighted(
    out: &mut Vec<Vertex>,
    origin: Vec3,
    len: f32,
    active: Option<GizmoAxis>,
) {
    for (axis, dir, base_color) in [
        (GizmoAxis::X, Vec3::X, AXIS_X),
        (GizmoAxis::Y, Vec3::Y, AXIS_Y),
        (GizmoAxis::Z, Vec3::Z, AXIS_Z),
    ] {
        let is_active = active == Some(axis);
        let color = if is_active { AXIS_ACTIVE } else { base_color };
        let scale = if is_active { 1.12 } else { 1.0 };
        axis_arrow(out, origin, dir, len * scale, color);
    }
}

/// Rotate gizmo: 3 orthogonal 3D circular torus rings + active-axis highlight.
fn gizmo_rotate_rings(out: &mut Vec<Vertex>, origin: Vec3, len: f32, active: Option<GizmoAxis>) {
    let radius = (len * 0.88).clamp(8.0, 44.0);
    let base_tube = (len * 0.038).clamp(0.65, 3.2);
    for (axis, normal, base_color) in [
        (GizmoAxis::X, Vec3::X, AXIS_X),
        (GizmoAxis::Y, Vec3::Y, AXIS_Y),
        (GizmoAxis::Z, Vec3::Z, AXIS_Z),
    ] {
        let is_active = active == Some(axis);
        let color = if is_active { AXIS_ACTIVE } else { base_color };
        let tube = if is_active {
            base_tube * 1.45
        } else {
            base_tube
        };
        push_torus_ring(out, origin, normal, radius, tube, color, 28, 8);
    }
}

/// Scale gizmo: 3 colored axis shafts ending in 3D cube handles + center uniform cube.
fn gizmo_scale_handles(out: &mut Vec<Vertex>, origin: Vec3, len: f32, active: Option<GizmoAxis>) {
    let cube_half = (len * 0.11).clamp(1.8, 7.5);
    push_cube_handle(
        out,
        origin,
        cube_half * 0.85,
        if active.is_none() {
            [0.92, 0.94, 0.98]
        } else {
            [0.62, 0.66, 0.72]
        },
    );
    for (axis, dir, base_color) in [
        (GizmoAxis::X, Vec3::X, AXIS_X),
        (GizmoAxis::Y, Vec3::Y, AXIS_Y),
        (GizmoAxis::Z, Vec3::Z, AXIS_Z),
    ] {
        let is_active = active == Some(axis);
        let color = if is_active { AXIS_ACTIVE } else { base_color };
        let scale = if is_active { 1.1 } else { 1.0 };
        let shaft_len = (len * scale - cube_half).max(len * 0.55);
        let shaft_r = (len * 0.032).clamp(0.55, 3.5) * if is_active { 1.35 } else { 1.0 };
        let end = origin + dir * shaft_len;
        push_cylinder(out, origin, end, dir, shaft_r, color, 10);
        push_cube_handle(
            out,
            origin + dir * (len * scale),
            cube_half * if is_active { 1.25 } else { 1.0 },
            color,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn push_torus_ring(
    out: &mut Vec<Vertex>,
    center: Vec3,
    normal: Vec3,
    major_r: f32,
    minor_r: f32,
    color: [f32; 3],
    ring_segs: usize,
    tube_segs: usize,
) {
    let (u, v) = axis_basis(normal.normalize_or_zero());
    let ring_segs = ring_segs.max(12);
    let tube_segs = tube_segs.max(6);
    for i in 0..ring_segs {
        let a0 = i as f32 / ring_segs as f32 * std::f32::consts::TAU;
        let a1 = (i + 1) as f32 / ring_segs as f32 * std::f32::consts::TAU;
        let r0 = u * a0.cos() + v * a0.sin();
        let r1 = u * a1.cos() + v * a1.sin();
        let c0 = center + r0 * major_r;
        let c1 = center + r1 * major_r;
        for j in 0..tube_segs {
            let b0 = j as f32 / tube_segs as f32 * std::f32::consts::TAU;
            let b1 = (j + 1) as f32 / tube_segs as f32 * std::f32::consts::TAU;
            let n00 = r0 * b0.cos() + normal * b0.sin();
            let n01 = r0 * b1.cos() + normal * b1.sin();
            let n10 = r1 * b0.cos() + normal * b0.sin();
            let n11 = r1 * b1.cos() + normal * b1.sin();
            let p00 = c0 + n00 * minor_r;
            let p01 = c0 + n01 * minor_r;
            let p10 = c1 + n10 * minor_r;
            let p11 = c1 + n11 * minor_r;
            let out_n = n00 + n01 + n10 + n11;
            push_lit_tri(out, p00, p10, p11, color, out_n);
            push_lit_tri(out, p00, p11, p01, color, out_n);
        }
    }
}

fn push_cube_handle(out: &mut Vec<Vertex>, center: Vec3, half: f32, color: [f32; 3]) {
    let min = center - Vec3::splat(half);
    let max = center + Vec3::splat(half);
    let corners = [
        Vec3::new(min.x, min.y, min.z),
        Vec3::new(max.x, min.y, min.z),
        Vec3::new(max.x, max.y, min.z),
        Vec3::new(min.x, max.y, min.z),
        Vec3::new(min.x, min.y, max.z),
        Vec3::new(max.x, min.y, max.z),
        Vec3::new(max.x, max.y, max.z),
        Vec3::new(min.x, max.y, max.z),
    ];
    let faces: [([usize; 4], Vec3); 6] = [
        ([0, 3, 2, 1], Vec3::NEG_Z),
        ([4, 5, 6, 7], Vec3::Z),
        ([0, 1, 5, 4], Vec3::NEG_Y),
        ([2, 3, 7, 6], Vec3::Y),
        ([0, 4, 7, 3], Vec3::NEG_X),
        ([1, 2, 6, 5], Vec3::X),
    ];
    for (idx, normal) in faces {
        push_lit_tri(
            out,
            corners[idx[0]],
            corners[idx[1]],
            corners[idx[2]],
            color,
            normal,
        );
        push_lit_tri(
            out,
            corners[idx[0]],
            corners[idx[2]],
            corners[idx[3]],
            color,
            normal,
        );
    }
}

fn push_sphere_marker(out: &mut Vec<Vertex>, center: Vec3, radius: f32, color: [f32; 3]) {
    // Low-poly 3D octahedron/bipyramid sphere pin marker.
    let top = center + Vec3::Z * radius;
    let bot = center - Vec3::Z * radius;
    let segs = 10;
    for i in 0..segs {
        let a0 = i as f32 / segs as f32 * std::f32::consts::TAU;
        let a1 = (i + 1) as f32 / segs as f32 * std::f32::consts::TAU;
        let p0 = center + Vec3::new(a0.cos() * radius, a0.sin() * radius, 0.0);
        let p1 = center + Vec3::new(a1.cos() * radius, a1.sin() * radius, 0.0);
        let mid = (p0 + p1) * 0.5 - center;
        push_lit_tri(out, p0, p1, top, color, mid + Vec3::Z * radius);
        push_lit_tri(out, p1, p0, bot, color, mid - Vec3::Z * radius);
    }
}

fn push_brush_ring(
    out: &mut Vec<Vertex>,
    center: Vec3,
    normal: Vec3,
    radius: f32,
    color: [f32; 3],
) {
    let n = if normal.length_squared() > 1e-6 {
        normal.normalize()
    } else {
        Vec3::Z
    };
    let lifted = center + n * 0.25;
    let tube = (radius * 0.10).clamp(0.25, 1.4);
    push_torus_ring(out, lifted, n, radius, tube, color, 24, 6);
    push_sphere_marker(out, lifted, (tube * 1.1).clamp(0.35, 1.6), color);
}

/// Crisp 3D Bambu-style brass nozzle cone + heater block / toolhead shroud with
/// nozzle tip positioned at exact world `(tip.x, tip.y, tip.z)`.
fn push_nozzle_toolhead(out: &mut Vec<Vertex>, tip: Vec3) {
    let cone_h = 4.5_f32;
    let cone_base = tip + Vec3::Z * cone_h;
    // Inverted brass nozzle cone: base at Z + cone_h, sharp tip down at `tip`.
    push_cone(out, cone_base, tip, Vec3::NEG_Z, 2.2, NOZZLE_BRASS, 14);
    // Hex brass nut collar above the cone.
    let collar_top = cone_base + Vec3::Z * 2.4;
    push_cylinder(out, cone_base, collar_top, Vec3::Z, 3.0, NOZZLE_BRASS, 6);
    // Compact dark metallic toolhead block above the collar.
    let head_center = collar_top + Vec3::Z * 5.0;
    push_cube_handle(out, head_center, 5.0, TOOLHEAD_BODY);
}

fn transform_aabb(aabb: Aabb3, m: Mat4) -> Aabb3 {
    if m.abs_diff_eq(Mat4::IDENTITY, 1e-6) {
        return aabb;
    }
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
    Aabb3::from_points(pts).unwrap_or(aabb)
}

fn push_transformed_aabb_wireframe(out: &mut Vec<Vertex>, aabb: Aabb3, m: Mat4, color: [f32; 3]) {
    let [x0, y0, z0] = [aabb.min.x, aabb.min.y, aabb.min.z];
    let [x1, y1, z1] = [aabb.max.x, aabb.max.y, aabb.max.z];
    let c = [
        m.transform_point3(Vec3::new(x0, y0, z0)),
        m.transform_point3(Vec3::new(x1, y0, z0)),
        m.transform_point3(Vec3::new(x1, y1, z0)),
        m.transform_point3(Vec3::new(x0, y1, z0)),
        m.transform_point3(Vec3::new(x0, y0, z1)),
        m.transform_point3(Vec3::new(x1, y0, z1)),
        m.transform_point3(Vec3::new(x1, y1, z1)),
        m.transform_point3(Vec3::new(x0, y1, z1)),
    ];
    let edges = [
        (0, 1),
        (1, 2),
        (2, 3),
        (3, 0),
        (4, 5),
        (5, 6),
        (6, 7),
        (7, 4),
        (0, 4),
        (1, 5),
        (2, 6),
        (3, 7),
    ];
    let n = [0.0, 0.0, 1.0];
    for (a, b) in edges {
        push_line(
            out,
            [c[a].x, c[a].y, c[a].z],
            [c[b].x, c[b].y, c[b].z],
            n,
            color,
        );
    }
}

/// Möller–Trumbore ray/triangle distance `t` (> 0).
fn ray_triangle_t(origin: Vec3, dir: Vec3, a: Vec3, b: Vec3, c: Vec3) -> Option<f32> {
    let e1 = b - a;
    let e2 = c - a;
    let h = dir.cross(e2);
    let det = e1.dot(h);
    if det.abs() < 1e-7 {
        return None;
    }
    let inv = 1.0 / det;
    let s = origin - a;
    let u = inv * s.dot(h);
    if !(0.0..=1.0).contains(&u) {
        return None;
    }
    let q = s.cross(e1);
    let v = inv * dir.dot(q);
    if v < 0.0 || u + v > 1.0 {
        return None;
    }
    let t = inv * e2.dot(q);
    (t > 1e-5).then_some(t)
}

/// World length for ~18 px grabbers. Clamped so a large AABB cannot dwarf the mesh.
pub fn screen_axis_len(distance: f32, viewport_height_px: f32) -> f32 {
    const GRABBER_PX: f32 = 18.0;
    const FOV: f32 = std::f32::consts::FRAC_PI_4;
    let world_h = 2.0 * distance.max(1.0) * (FOV * 0.5).tan();
    let px = viewport_height_px.max(1.0);
    (GRABBER_PX * world_h / px).clamp(12.0, 48.0)
}

fn axis_arrow(out: &mut Vec<Vertex>, origin: Vec3, dir: Vec3, len: f32, color: [f32; 3]) {
    let dir = dir.normalize_or_zero();
    if dir.length_squared() < 1e-8 || len < 1.0 {
        return;
    }
    let head_h = (len * 0.22).clamp(5.0, 28.0);
    let shaft_len = (len - head_h).max(len * 0.6);
    let shaft_r = (len * 0.032).clamp(0.55, 4.0);
    let head_r = shaft_r * 2.7;
    let shaft_end = origin + dir * shaft_len;
    let tip = origin + dir * (shaft_len + head_h);
    push_cylinder(out, origin, shaft_end, dir, shaft_r, color, 12);
    push_cone(out, shaft_end, tip, dir, head_r, color, 12);
}

fn axis_basis(dir: Vec3) -> (Vec3, Vec3) {
    let helper = if dir.z.abs() < 0.9 { Vec3::Z } else { Vec3::X };
    let right = dir.cross(helper).normalize_or_zero();
    let up = right.cross(dir).normalize_or_zero();
    (right, up)
}

fn push_cylinder(
    out: &mut Vec<Vertex>,
    a: Vec3,
    b: Vec3,
    dir: Vec3,
    radius: f32,
    color: [f32; 3],
    segs: usize,
) {
    let (right, up) = axis_basis(dir);
    let segs = segs.max(6);
    for i in 0..segs {
        let t0 = i as f32 / segs as f32 * std::f32::consts::TAU;
        let t1 = (i + 1) as f32 / segs as f32 * std::f32::consts::TAU;
        let r0 = right * t0.cos() + up * t0.sin();
        let r1 = right * t1.cos() + up * t1.sin();
        let a0 = a + r0 * radius;
        let a1 = a + r1 * radius;
        let b0 = b + r0 * radius;
        let b1 = b + r1 * radius;
        push_lit_tri(out, a0, a1, b1, color, r0 + r1);
        push_lit_tri(out, a0, b1, b0, color, r0 + r1);
    }
}

fn push_cone(
    out: &mut Vec<Vertex>,
    base: Vec3,
    tip: Vec3,
    dir: Vec3,
    radius: f32,
    color: [f32; 3],
    segs: usize,
) {
    let (right, up) = axis_basis(dir);
    let segs = segs.max(6);
    for i in 0..segs {
        let t0 = i as f32 / segs as f32 * std::f32::consts::TAU;
        let t1 = (i + 1) as f32 / segs as f32 * std::f32::consts::TAU;
        let r0 = right * t0.cos() + up * t0.sin();
        let r1 = right * t1.cos() + up * t1.sin();
        let a0 = base + r0 * radius;
        let a1 = base + r1 * radius;
        push_lit_tri(out, a0, a1, tip, color, r0 + r1 + dir);
        push_lit_tri(out, a0, a1, base, color, -dir);
    }
}

fn push_lit_tri(out: &mut Vec<Vertex>, a: Vec3, b: Vec3, c: Vec3, color: [f32; 3], outward: Vec3) {
    let mut pts = [a, b, c];
    let mut n = (b - a).cross(c - a);
    if n.dot(outward) < 0.0 {
        pts.swap(1, 2);
        n = -n;
    }
    let n = n.normalize_or_zero();
    let n3 = [n.x, n.y, n.z];
    for p in pts {
        out.push(Vertex {
            position: [p.x, p.y, p.z],
            normal: n3,
            color,
        });
    }
}

fn push_line(out: &mut Vec<Vertex>, a: [f32; 3], b: [f32; 3], normal: [f32; 3], color: [f32; 3]) {
    out.push(Vertex {
        position: a,
        normal,
        color,
    });
    out.push(Vertex {
        position: b,
        normal,
        color,
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use elysian_geom::TriangleMesh;

    #[test]
    fn grow_element_count_stays_under_256mib_max_buffer() {
        let max = 268_435_456;
        let stride = VERTEX_STRIDE;
        let max_verts = max / stride;
        // This is the panic: 8M+ verts rounded to 2^24 * 36 = 576 MiB.
        let grown = grow_element_count(16_777_216, stride, max);
        assert!(
            grown <= max_verts,
            "grown {grown} verts exceeds {max_verts}"
        );
        assert!(grown * stride <= max);
        assert_eq!(grow_element_count(100, stride, max), 128);
        assert_eq!(grow_element_count(4096, stride, max), 4096);
        assert!(CHUNK_VERTS as u64 * stride <= max);
        assert_eq!(CHUNK_VERTS % 3, 0);
    }

    #[test]
    fn vertex_pack_preserves_every_vertex_across_chunks() {
        let verts: Vec<Vertex> = (0..100)
            .map(|i| Vertex {
                position: [i as f32, 0.0, 0.0],
                normal: [0.0, 0.0, 1.0],
                color: PLASTIC,
            })
            .collect();
        let mut pack = VertexPack::new(30);
        pack.extend(&verts);
        assert_eq!(
            pack.len(),
            99,
            "keep complete triangles only (100 % 3 = 1 dropped)"
        );
        assert!(pack
            .chunks
            .iter()
            .all(|c| c.len() <= 30 && c.len() % 3 == 0));
        let mut packed = Vec::new();
        for c in &pack.chunks {
            packed.extend_from_slice(c);
        }
        assert_eq!(
            packed.iter().map(|v| v.position).collect::<Vec<_>>(),
            verts[..99].iter().map(|v| v.position).collect::<Vec<_>>()
        );
    }

    #[test]
    fn chunk_span_covers_ranges_that_cross_buffers() {
        let mut got = Vec::new();
        for_chunk_span(8, 10, &[10, 10, 5], |i, start, n| {
            got.push((i, start, n));
        });
        assert_eq!(got, vec![(0, 8, 2), (1, 0, 8)]);
        got.clear();
        for_chunk_span(0, 25, &[10, 10, 5], |i, start, n| {
            got.push((i, start, n));
        });
        assert_eq!(got, vec![(0, 0, 10), (1, 0, 10), (2, 0, 5)]);
        got.clear();
        for_chunk_span(20, 0, &[10, 10], |i, start, n| got.push((i, start, n)));
        assert!(got.is_empty());
    }

    #[test]
    fn tessellate_covers_all_solid_triangles() {
        let meshes: Vec<_> = (0..8).map(|_| TriangleMesh::cube(10.0)).collect();
        let expected: u32 = meshes.iter().map(|m| m.indices.len() as u32 * 3).sum();
        let mut scene = ViewportScene::with_cube("chunks".into());
        scene.set_solids(meshes);
        scene.pack_gpu();
        let mesh = scene.cached_gpu_mesh();
        let covered: u32 = mesh.meshlets.iter().map(|m| m.count).sum();
        assert_eq!(covered, expected);
        let solid_verts: usize = mesh.solid.iter().map(|c| c.len()).sum();
        assert!(solid_verts >= expected as usize + mesh.bed_verts as usize);
    }

    #[test]
    fn vertex_draw_range_clamps_to_uploaded_count() {
        assert_eq!(vertex_draw_range(0, 10, 10), Some(0..10));
        assert_eq!(vertex_draw_range(8, 8, 10), Some(8..10));
        assert_eq!(vertex_draw_range(10, 4, 10), None);
        assert_eq!(vertex_draw_range(0, 0, 10), None);
    }

    #[test]
    fn mesh_vertices_range_respects_max_verts() {
        let mesh = TriangleMesh::cube(20.0);
        let verts = mesh_vertices_range(&mesh, 0, mesh.indices.len() as u32, PLASTIC, 9);
        assert_eq!(verts.len(), 9);
        assert_eq!(verts.len() % 3, 0);
        let full = mesh_vertices(&mesh, PLASTIC, usize::MAX);
        assert_eq!(full.len(), mesh.indices.len() * 3);
    }

    #[test]
    fn cube_display_normals_point_outward() {
        let mesh = TriangleMesh::cube(20.0);
        let center = Vec3::splat(10.0);
        let mut saw_top = false;
        for idx in &mesh.indices {
            let [a, b, c] = mesh.triangle(*idx);
            let (_, n) = outward_triangle(a, b, c, center);
            let centroid = (a + b + c) / 3.0;
            assert!(
                n.dot(centroid - center) > 0.0,
                "display normal must point away from the cube center"
            );
            if centroid.z > 19.0 {
                assert!(n.z > 0.8, "top face normal {n:?}");
                saw_top = true;
            }
        }
        assert!(saw_top);
    }

    #[test]
    fn h2c_bed_emits_left_only_fill() {
        let bed = BedShape {
            printable: vec![(0.0, 0.0), (330.0, 0.0), (330.0, 320.0), (0.0, 320.0)],
            exclude: Vec::new(),
            extruder_areas: vec![
                vec![(0.0, 0.0), (325.0, 0.0), (325.0, 320.0), (0.0, 320.0)],
                vec![(25.0, 0.0), (330.0, 0.0), (330.0, 320.0), (25.0, 320.0)],
            ],
        };
        let solids = bed_solids(&bed);
        assert!(solids.len() >= 12, "printable + left-only quads");
        assert!(
            solids.iter().any(|v| v.color == LEFT_ONLY),
            "left-only strip should be filled"
        );
        assert!(
            (LEFT_ONLY[0] - studio_exclusive_tint(BED)[0]).abs() < 1e-5,
            "exclusive strip must match Studio mix(bed, white, 1/3)"
        );
        const {
            assert!(
                LEFT_ONLY[0] > BED[0] && LEFT_ONLY[1] > BED[1],
                "Studio exclusive strip is lighter PEI, not a dark/blue overlay"
            );
        }
        assert!(!crate::label::plate_labels(&bed, NOZZLE_CAPTION).is_empty());
        let grid = grid_vertices(&bed);
        let left = bed.visible_only_rects().0.expect("left-only");
        assert!(
            grid.iter()
                .any(|v| v.position[0] >= left.x && v.position[0] <= left.max_x()),
            "Studio keeps the PEI grid in the exclusive strip"
        );
    }

    #[test]
    fn chrome_pack_does_not_stick_after_cube_returns() {
        let mut scene = ViewportScene::with_cube("sticky".into());
        scene.set_solids(Vec::new());
        let chrome = scene.cached_gpu_mesh();
        assert!(
            chrome.meshlets.iter().all(|m| m.count == 0),
            "empty solids pack bed chrome only"
        );
        scene.set_mesh(TriangleMesh::cube(20.0));
        let packed = scene.cached_gpu_mesh();
        let covered: u32 = packed.meshlets.iter().map(|m| m.count).sum();
        assert!(
            covered >= 12 * 3,
            "cube must not stay hidden behind a chrome-only GPU pack, got {covered}"
        );
    }

    #[test]
    fn plate_grid_sits_under_the_default_cube() {
        let grid_z = grid_vertices(&BedShape::square(BED_MM))
            .first()
            .map(|v| v.position[2])
            .unwrap();
        assert!(
            grid_z < 0.0,
            "grid z={grid_z} must sit under the cube on z=0 so PEI lines cannot show through"
        );
    }

    #[test]
    fn gizmo_arrows_are_solid_not_lines() {
        let verts = gizmo_arrows(Vec3::ZERO, 24.0);
        assert!(
            verts.len() > 36,
            "shaft + cone should be tessellated, got {}",
            verts.len()
        );
        assert_eq!(verts.len() % 3, 0);
    }

    #[test]
    fn gizmo_arrows_are_screen_sized() {
        let near = gizmo_arrows(Vec3::ZERO, screen_axis_len(200.0, 800.0));
        let far = gizmo_arrows(Vec3::ZERO, screen_axis_len(800.0, 800.0));
        let tip = |verts: &[Vertex]| verts.iter().map(|v| v.position[0]).fold(f32::MIN, f32::max);
        assert!(
            tip(&far) > tip(&near),
            "zoomed-out camera should lengthen world shafts, near {} far {}",
            tip(&near),
            tip(&far)
        );
        let huge = screen_axis_len(2500.0, 800.0);
        assert!(huge <= 48.0 + 1e-3, "shafts must not dwarf a large mesh");
        assert!((screen_axis_len(200.0, 800.0) - screen_axis_len(200.0, 800.0)).abs() < 1e-5);
    }

    #[test]
    fn camera_motion_does_not_change_geom_key() {
        let mut scene = ViewportScene::with_cube("test".into());
        assert_eq!(scene.geom_key(), scene.geom_key());
        let before = scene.geom_key();
        scene.camera.orbit(12.0, -4.0);
        scene.camera.pan_xy(5.0, -3.0);
        scene.camera.zoom(-1.0);
        assert_eq!(before, scene.geom_key());
        let first = scene.cached_gpu_mesh();
        scene.camera.orbit(-3.0, 1.0);
        let second = scene.cached_gpu_mesh();
        assert!(
            Arc::ptr_eq(&first.solid, &second.solid) && Arc::ptr_eq(&first.lines, &second.lines),
            "orbit must reuse tessellated GPU meshes"
        );
        scene.set_mesh(TriangleMesh::cube(24.0));
        assert_ne!(before, scene.geom_key());
    }

    #[test]
    fn gizmo_pick_hits_x_shaft() {
        let g = AxisGizmo {
            origin: Vec3::ZERO,
            half: Vec3::splat(10.0),
            axis_len: 24.0,
        };
        let origin = Vec3::new(g.axis_len * 0.5, 40.0, 0.0);
        let dir = Vec3::new(0.0, -1.0, 0.0);
        assert_eq!(g.pick_axis(origin, dir), Some(GizmoAxis::X));
        let miss = Vec3::new(80.0, 40.0, 80.0);
        assert_eq!(g.pick_axis(miss, dir), None);
    }

    #[test]
    fn tessellate_emits_meshlets_for_cube() {
        let scene = ViewportScene::with_cube("test".into());
        let mesh = scene.cached_gpu_mesh();
        assert!(!mesh.meshlets.is_empty());
        let covered: u32 = mesh.meshlets.iter().map(|m| m.count).sum();
        assert!(covered > 0);
        assert!(!mesh.rt_instances.is_empty());
        assert!(mesh.bed_verts > 0);
    }

    #[test]
    fn shade_meshes_precomputes_display_chunks() {
        let shaded = ViewportScene::shade_meshes(
            vec![TriangleMesh::cube(20.0)],
            BedShape::square(BED_MM),
            true,
            |_, _| {},
        );
        let mut scene = ViewportScene::with_cube("shade".into());
        scene.apply_shaded(shaded);
        let mesh = scene.cached_gpu_mesh();
        let covered: u32 = mesh.meshlets.iter().map(|m| m.count).sum();
        assert_eq!(covered, 12 * 3);
    }

    #[test]
    fn draw_without_pack_stays_chrome_only() {
        let mut mesh = TriangleMesh::cube(20.0);
        let base = mesh.indices.clone();
        while mesh.indices.len() <= 48_000 {
            mesh.indices.extend_from_slice(&base);
        }
        let mut scene = ViewportScene::with_cube("skip".into());
        scene.set_solids(vec![mesh]);
        let gpu = scene.cached_gpu_mesh();
        let covered: u32 = gpu.meshlets.iter().map(|m| m.count).sum();
        assert_eq!(covered, 0, "UI draw must not tessellate unprepared solids");
    }

    #[test]
    fn cache_miss_keeps_small_cube() {
        let scene = ViewportScene::with_cube("cache-miss".into());
        scene.invalidate_gpu();
        let mesh = scene.cached_gpu_mesh();
        let covered: u32 = mesh.meshlets.iter().map(|m| m.count).sum();
        assert!(
            covered >= 12 * 3,
            "invalidating the GPU cache must not drop the default cube"
        );
    }

    #[test]
    fn gizmo_pipeline_culls_back_faces() {
        assert_eq!(
            gizmo_primitive_state().cull_mode,
            Some(wgpu::Face::Back),
            "back-face cull hides cone interiors"
        );
        assert_eq!(gizmo_primitive_state().front_face, wgpu::FrontFace::Ccw);
    }

    #[test]
    fn gizmo_triangles_are_ccw_from_outside() {
        let verts = gizmo_arrows(Vec3::ZERO, 24.0);
        assert!(verts.len() >= 9);
        for tri in verts.as_chunks::<3>().0 {
            let a = Vec3::from(tri[0].position);
            let b = Vec3::from(tri[1].position);
            let c = Vec3::from(tri[2].position);
            let geometric = (b - a).cross(c - a);
            let stored = Vec3::from(tri[0].normal);
            assert!(
                geometric.dot(stored) > 0.0,
                "winding must match the outward normal so Back cull keeps the shell"
            );
        }
    }

    #[test]
    fn worker_pack_without_rt_still_rasters_meshlets() {
        let shaded = ViewportScene::shade_meshes(
            vec![TriangleMesh::cube(20.0)],
            BedShape::square(BED_MM),
            true,
            |_, _| {},
        );
        let mut scene = ViewportScene::with_cube("worker-pack".into());
        scene.realistic = true;
        scene.apply_shaded(shaded);
        let mesh = scene.cached_gpu_mesh();
        let covered: u32 = mesh.meshlets.iter().map(|m| m.count).sum();
        assert!(
            covered >= 12 * 3,
            "Fast raster meshlets must survive the pack"
        );
        assert!(
            !viewport_blits_rt(true, true, mesh.rt_instances.len(), covered),
            "off-thread packs omit the model from the TLAS; blit would show an empty bed"
        );
    }

    #[test]
    fn over_rt_limit_omits_tlas_solids() {
        const {
            assert!(RT_TRI_LIMIT < usize::MAX / 2);
        }
        assert!(!viewport_blits_rt(true, true, 1, 0));
        assert!(viewport_blits_rt(true, true, 2, 0));
        assert!(!viewport_blits_rt(true, false, 2, 0));
        assert!(!viewport_blits_rt(false, true, 2, 0));
    }

    #[test]
    fn rt_ready_does_not_hide_raster_meshlets() {
        assert!(
            !viewport_blits_rt(true, true, 2, 36),
            "meshlets must raster (and write depth) even when RT is ready"
        );
        assert!(
            viewport_blits_rt(true, true, 2, 0),
            "chrome-only views may still blit RT"
        );
    }

    #[test]
    fn frame_contents_looks_at_solid_center() {
        let mut mesh = TriangleMesh::cube(20.0);
        mesh.translate(Vec3::new(80.0, 40.0, 0.0));
        let mut scene = ViewportScene::with_cube("frame".into());
        scene.set_mesh(mesh);
        scene.frame_contents();
        assert!(
            (scene.camera.target.x - 90.0).abs() < 1.0,
            "{}",
            scene.camera.target
        );
        assert!((scene.camera.target.y - 50.0).abs() < 1.0);
        assert!(scene.camera.distance > 20.0);
    }

    #[test]
    fn framed_meshlets_stay_in_frustum() {
        let shaded = ViewportScene::shade_meshes(
            vec![TriangleMesh::cube(20.0)],
            BedShape::square(BED_MM),
            true,
            |_, _| {},
        );
        let mut scene = ViewportScene::with_cube("frustum".into());
        scene.apply_shaded(shaded);
        scene.frame_contents();
        let mesh = scene.cached_gpu_mesh();
        let proj = scene.camera.perspective(1.0);
        let planes = crate::meshlet::frustum_planes(proj * scene.camera.view_matrix());
        assert!(!mesh.meshlets.is_empty());
        for m in mesh.meshlets.iter() {
            assert!(
                crate::meshlet::aabb_in_frustum(m.aabb, &planes),
                "packed meshlet AABB {:?} culled after frame",
                m.aabb
            );
        }
    }

    #[test]
    fn sliced_cube_toolpaths_render_volumetric_and_slice_without_rebuild() {
        let mesh = TriangleMesh::cube(10.0);
        let settings = elysian_config::SliceSettings::default();
        let sliced = elysian_slicer::slice_mesh(&mesh, &settings).expect("slice cube");
        let buf = ToolpathBuffer::from_slice(&sliced);
        assert!(buf.layer_count() > 2);

        let mut scene = ViewportScene::with_cube("volumetric".into());
        scene.set_toolpaths(buf);

        let full_cache = scene.cached_toolpath_gpu();
        assert!(full_cache.mesh.tube_vertex_count() > 0);
        assert_eq!(full_cache.mesh.tube_vertex_count() % 3, 0);
        let full_ranges = full_cache
            .mesh
            .draw_ranges_for_moves(scene.effective_move_range());
        assert_eq!(full_ranges.tube_start, 0);
        assert_eq!(full_ranges.tube_count, full_cache.mesh.tube_vertex_count());

        // Dragging layer range and single-layer move cutoff must reuse the exact same Arc mesh!
        scene.set_preview_layer_range(1, 2);
        let after_layer = scene.cached_toolpath_gpu();
        assert!(
            Arc::ptr_eq(&full_cache.mesh, &after_layer.mesh),
            "layer range slider must not rebuild volumetric tube mesh"
        );
        assert_eq!(full_cache.color_key, after_layer.color_key);
        let range_1_2 = after_layer
            .mesh
            .draw_ranges_for_moves(scene.effective_move_range());
        assert!(range_1_2.tube_start > 0);
        assert!(range_1_2.tube_count > 0);
        assert!(range_1_2.tube_count < full_ranges.tube_count);

        scene.set_preview_move_in_layer(Some(2));
        let after_move = scene.cached_toolpath_gpu();
        assert!(
            Arc::ptr_eq(&full_cache.mesh, &after_move.mesh),
            "move-in-layer slider must not rebuild volumetric tube mesh"
        );
        let range_partial = after_move
            .mesh
            .draw_ranges_for_moves(scene.effective_move_range());
        assert!(range_partial.tube_count < range_1_2.tube_count);
    }

    #[test]
    fn switching_color_scheme_recolors_without_rebuilding_geometry() {
        let mesh = TriangleMesh::cube(10.0);
        let settings = elysian_config::SliceSettings::default();
        let sliced = elysian_slicer::slice_mesh(&mesh, &settings).expect("slice cube");
        let buf = ToolpathBuffer::from_slice(&sliced);

        let mut scene = ViewportScene::with_cube("schemes".into());
        scene.set_toolpaths(buf);
        let initial = scene.cached_toolpath_gpu();

        for &scheme in &[
            ColorScheme::Speed,
            ColorScheme::Flow,
            ColorScheme::LayerTime,
            ColorScheme::FanSpeed,
            ColorScheme::Filament,
            ColorScheme::Tool,
            ColorScheme::LineType,
        ] {
            scene.set_preview_color_scheme(scheme);
            let next = scene.cached_toolpath_gpu();
            assert_eq!(next.geom_key, initial.geom_key);
            assert!(
                Arc::ptr_eq(&next.mesh.tube_vert_ends, &initial.mesh.tube_vert_ends),
                "recoloring for {scheme:?} must preserve per-move index table without retessellating"
            );
            assert_eq!(
                next.mesh.tube_vertex_count(),
                initial.mesh.tube_vertex_count()
            );
            assert_eq!(scene.preview_legend().scheme(), scheme);
        }
    }

    #[test]
    fn visibility_toggles_update_toolpath_mesh() {
        let mesh = TriangleMesh::cube(10.0);
        let settings = elysian_config::SliceSettings::default();
        let sliced = elysian_slicer::slice_mesh(&mesh, &settings).expect("slice cube");
        let buf = ToolpathBuffer::from_slice(&sliced);

        let mut scene = ViewportScene::with_cube("vis".into());
        scene.set_toolpaths(buf);
        let all_verts = scene.cached_toolpath_gpu().mesh.tube_vertex_count();

        scene.hide_infill = true;
        let no_infill_verts = scene.cached_toolpath_gpu().mesh.tube_vertex_count();
        assert!(
            no_infill_verts < all_verts,
            "hiding infill must reduce rendered tube count ({no_infill_verts} vs {all_verts})"
        );

        scene.hide_infill = false;
        let mut vis = PreviewVisibility::default();
        vis.set_visible(elysian_preview::ExtrusionRole::OuterWall, false);
        scene.set_preview_visibility(vis);
        let no_outer_verts = scene.cached_toolpath_gpu().mesh.tube_vertex_count();
        assert!(no_outer_verts < all_verts);
    }

    #[test]
    fn live_gpu_drag_transform_updates_without_rebuilding_vertex_cache() {
        let mut scene = ViewportScene::with_cube("live-drag".into());
        let before = scene.cached_gpu_mesh();
        let before_key = scene.geom_key();
        scene.set_solid_transform(0, Mat4::from_translation(Vec3::new(30.0, 15.0, 0.0)));
        assert_eq!(
            scene.geom_key(),
            before_key,
            "live GPU drag transform must not invalidate vertex buffers"
        );
        let after = scene.cached_gpu_mesh();
        assert!(Arc::ptr_eq(&before.solid, &after.solid));
        // Ray picking must honor the live GPU transform!
        assert_eq!(
            scene.pick_solid(Vec3::new(40.0, 25.0, 50.0), Vec3::NEG_Z),
            Some(0)
        );
        assert_eq!(
            scene.pick_solid(Vec3::new(5.0, 5.0, 50.0), Vec3::NEG_Z),
            None
        );
    }

    #[test]
    fn distinct_gizmos_overlays_and_toolhead_generate_geometry() {
        let mut scene = ViewportScene::with_cube("gizmos".into());
        scene.gizmo = Some(AxisGizmo {
            origin: Vec3::new(10.0, 10.0, 10.0),
            half: Vec3::splat(10.0),
            axis_len: 24.0,
        });
        scene.active_gizmo_axis = Some(GizmoAxis::Y);

        scene.tool = PlaterTool::Move;
        let move_verts = scene.build_gizmo_vertices();
        scene.tool = PlaterTool::Rotate;
        let rotate_verts = scene.build_gizmo_vertices();
        scene.tool = PlaterTool::Scale;
        let scale_verts = scene.build_gizmo_vertices();

        assert!(move_verts.len() > 100);
        assert!(rotate_verts.len() > 500);
        assert!(scale_verts.len() > 100);
        assert_ne!(move_verts.len(), rotate_verts.len());
        assert_ne!(move_verts.len(), scale_verts.len());
        assert!(move_verts.iter().any(|v| v.color == AXIS_ACTIVE));

        // Rotate ring picking hits Z ring on XY plane.
        let g = scene.gizmo.unwrap();
        let r = g.axis_len * 0.88;
        assert_eq!(
            g.pick_axis_for_tool(
                PlaterTool::Rotate,
                Vec3::new(10.0 + r, 10.0, 60.0),
                Vec3::NEG_Z
            ),
            Some(GizmoAxis::Z)
        );

        // Cut plane, Measure pins, Paint brush cursor, and show_grid toggle.
        scene.cut_plane_z = Some(10.0);
        assert_eq!(scene.build_translucent_overlay_vertices().len(), 6);
        assert!(!scene.build_overlay_line_vertices().is_empty());

        scene.measure_overlay = Some(MeasureOverlay {
            point_a: Vec3::new(0.0, 0.0, 0.0),
            point_b: Some(Vec3::new(20.0, 0.0, 0.0)),
        });
        scene.paint_brush_cursor = Some(BrushCursor {
            center: Vec3::new(10.0, 10.0, 20.0),
            normal: Vec3::Z,
            radius_mm: 4.0,
            color: [0.1, 0.8, 0.4],
        });
        assert!(scene.build_gizmo_vertices().len() > scale_verts.len());

        scene.show_grid = false;
        assert!(scene.cached_gpu_mesh().lines.is_empty());
        scene.show_grid = true;
        assert!(!scene.cached_gpu_mesh().lines.is_empty());

        // Filament solid coloring + translucent modifier + selection highlight.
        let blue = [0.12, 0.45, 0.92];
        scene.set_solid_style(
            0,
            SolidStyle {
                color: blue,
                selected: true,
                kind: SolidKind::ModelPart,
            },
        );
        let packed = scene.cached_gpu_mesh();
        assert!(packed.solid[0].iter().any(|v| v.color == blue));
        assert!(!scene.build_overlay_line_vertices().is_empty());
    }

    #[test]
    fn preview_volumetric_toggle_toolhead_and_fan_color_key() {
        let mesh = TriangleMesh::cube(10.0);
        let settings = elysian_config::SliceSettings::default();
        let sliced = elysian_slicer::slice_mesh(&mesh, &settings).expect("slice cube");
        let buf = ToolpathBuffer::from_slice(&sliced);

        let mut scene = ViewportScene::with_cube("preview-parity".into());
        scene.set_toolpaths(buf);
        assert!(!scene.build_toolhead_vertices().is_empty());

        let vol_mesh = scene.cached_toolpath_gpu();
        assert!(vol_mesh.mesh.tube_vertex_count() > 0);

        scene.volumetric_tubes = false;
        let line_mesh = scene.cached_toolpath_gpu();
        assert!(line_mesh.mesh.tube_vertex_count() < vol_mesh.mesh.tube_vertex_count());
        assert!(line_mesh.mesh.line_vertex_count() > vol_mesh.mesh.line_vertex_count());

        // FanSpeed color key must change when fan_range changes.
        scene.set_preview_color_scheme(ColorScheme::FanSpeed);
        let gk = scene.toolpath_geom_key();
        let k1 = scene.toolpath_color_key(gk);
        scene.toolpaths.summary.fan_range = (10.0, 90.0);
        let k2 = scene.toolpath_color_key(gk);
        assert_ne!(k1, k2, "fan_range must be included in toolpath_color_key");
    }

    #[test]
    fn scale_drag_factor_projects_y_and_z_axes() {
        let cam = OrbitCamera::looking_at_center(Vec3::ZERO, 200.0);
        let f_z_up = scale_drag_factor(
            &cam,
            Vec3::ZERO,
            Some(GizmoAxis::Z),
            (0.0, 0.0),
            (0.0, 0.2),
            1.5,
        );
        assert!(
            f_z_up > 1.05,
            "dragging up along +Z should scale up, got {f_z_up}"
        );
        let f_z_dn = scale_drag_factor(
            &cam,
            Vec3::ZERO,
            Some(GizmoAxis::Z),
            (0.0, 0.0),
            (0.0, -0.2),
            1.5,
        );
        assert!(
            f_z_dn < 0.95,
            "dragging down along +Z should scale down, got {f_z_dn}"
        );
    }

    #[test]
    fn solid_wgsl_parses_and_validates_with_naga() {
        let src = include_str!("solid.wgsl");
        let module = naga::front::wgsl::parse_str(src).expect("solid.wgsl parse");
        let mut validator = naga::valid::Validator::new(
            naga::valid::ValidationFlags::all(),
            naga::valid::Capabilities::empty(),
        );
        validator.validate(&module).expect("solid.wgsl validate");
    }

    #[test]
    fn viewport_events_distinguish_select_context_menu_and_paint_stroke() {
        use iced::widget::shader::Program;

        let mut scene = ViewportScene::with_cube("events".into());
        scene.frame_contents();
        let bounds = Rectangle::new(iced::Point::ORIGIN, iced::Size::new(800.0, 600.0));
        let center = iced::Point::new(400.0, 300.0);
        let cursor = mouse::Cursor::Available(center);

        // 1. Short left-click in Orbit mode -> SelectObject
        let mut st = ViewportState::default();
        let _ = Program::<ViewportEvent>::update(
            &scene,
            &mut st,
            &Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
            bounds,
            cursor,
        );
        let act = Program::<ViewportEvent>::update(
            &scene,
            &mut st,
            &Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
            bounds,
            cursor,
        );
        assert!(
            act.is_some(),
            "left-click in Orbit mode must emit SelectObject"
        );

        // 2. Short right-click -> ContextMenu (not orbit!)
        let _ = Program::<ViewportEvent>::update(
            &scene,
            &mut st,
            &Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Right)),
            bounds,
            cursor,
        );
        let act = Program::<ViewportEvent>::update(
            &scene,
            &mut st,
            &Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Right)),
            bounds,
            cursor,
        );
        assert!(act.is_some(), "short right-click must emit ContextMenu");

        // 3. Left-drag in paint_stroke_mode -> PaintStroke (Start, Move, End)
        scene.paint_stroke_mode = true;
        let p_act = Program::<ViewportEvent>::update(
            &scene,
            &mut st,
            &Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
            bounds,
            cursor,
        );
        assert!(p_act.is_some(), "paint press emits PaintStroke::Start");
        let m_act = Program::<ViewportEvent>::update(
            &scene,
            &mut st,
            &Event::Mouse(mouse::Event::CursorMoved {
                position: iced::Point::new(415.0, 305.0),
            }),
            bounds,
            mouse::Cursor::Available(iced::Point::new(415.0, 305.0)),
        );
        assert!(m_act.is_some(), "paint drag emits PaintStroke::Move");
        let r_act = Program::<ViewportEvent>::update(
            &scene,
            &mut st,
            &Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
            bounds,
            mouse::Cursor::Available(iced::Point::new(415.0, 305.0)),
        );
        assert!(r_act.is_some(), "paint release emits PaintStroke::End");
    }
}
