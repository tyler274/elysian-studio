//! 3D volumetric extruded toolpath mesh generation, distinct motion markers,
//! fast in-place recoloring by `ColorScheme`, and O(1) layer/move range slicing.

use std::ops::Range;
use std::sync::Arc;

use elysian_preview::{
    ColorScheme, ExtrusionRole, PreviewVisibility, ToolpathBuffer, ToolpathMove,
};
use glam::Vec3;
use rayon::prelude::*;

use crate::scene::{Vertex, VertexPack, CHUNK_VERTS};

/// Active vertex draw spans for the current layer/move slice range.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ToolpathDrawRanges {
    pub tube_start: u32,
    pub tube_count: u32,
    pub line_start: u32,
    pub line_count: u32,
}

/// Pre-tessellated volumetric toolpath geometry indexed per move for O(1) slider
/// range slicing and zero-retessellation recoloring on `ColorScheme` changes.
#[derive(Clone, Debug)]
pub struct ToolpathGpuMesh {
    /// Chunked 3D volumetric tube + marker triangles (each chunk <= `CHUNK_VERTS`, multiple of 3).
    pub(crate) tube_chunks: Arc<[Arc<[Vertex]>]>,
    pub(crate) tube_total: u32,
    /// Flat crisp lines for `Travel` moves (multiple of 2).
    pub(crate) line_verts: Arc<[Vertex]>,
    /// Cumulative vertex count in `tube_chunks` after each move (`len == buf.moves.len()`).
    pub(crate) tube_vert_ends: Arc<[u32]>,
    /// Cumulative vertex count in `line_verts` after each move (`len == buf.moves.len()`).
    pub(crate) line_vert_ends: Arc<[u32]>,
}

impl Default for ToolpathGpuMesh {
    fn default() -> Self {
        Self {
            tube_chunks: Arc::from([]),
            tube_total: 0,
            line_verts: Arc::from([]),
            tube_vert_ends: Arc::from([]),
            line_vert_ends: Arc::from([]),
        }
    }
}

impl ToolpathGpuMesh {
    /// Build volumetric 3D tubes, distinct markers (`Retract`/`Unretract`/`Wipe`/`Seam`),
    /// and thin travel lines for all moves matching `visibility`, colored by `scheme`.
    pub fn build(buf: &ToolpathBuffer, visibility: PreviewVisibility, scheme: ColorScheme) -> Self {
        Self::build_with_mode(buf, visibility, scheme, true)
    }

    /// Build toolpath GPU geometry in either volumetric 3D extruded tube mode
    /// (`volumetric_tubes == true`) or thin crisp line mode (`volumetric_tubes == false`).
    pub fn build_with_mode(
        buf: &ToolpathBuffer,
        visibility: PreviewVisibility,
        scheme: ColorScheme,
        volumetric_tubes: bool,
    ) -> Self {
        if buf.moves.is_empty() {
            if buf.vertices.is_empty() {
                return Self::default();
            }
            // Fallback for buffers constructed with legacy `vertices` only.
            let mut lines = Vec::with_capacity(buf.vertices.len());
            for v in &buf.vertices {
                if !visibility.is_visible(v.role) {
                    continue;
                }
                lines.push(Vertex {
                    position: [v.position.x, v.position.y, v.position.z + 0.08],
                    normal: [0.0, 0.0, 1.0],
                    color: v.role.line_type_color(),
                });
            }
            if lines.len() % 2 != 0 {
                lines.pop();
            }
            return Self {
                tube_chunks: Arc::from([]),
                tube_total: 0,
                line_verts: Arc::from(lines),
                tube_vert_ends: Arc::from([]),
                line_vert_ends: Arc::from([]),
            };
        }

        // Tessellate each move independently (parallelized across Rayon when large).
        let per_move: Vec<(Vec<Vertex>, Vec<Vertex>)> = if buf.moves.len() >= 1024 {
            buf.moves
                .par_iter()
                .map(|mv| tessellate_move(buf, mv, visibility, scheme, volumetric_tubes))
                .collect()
        } else {
            buf.moves
                .iter()
                .map(|mv| tessellate_move(buf, mv, visibility, scheme, volumetric_tubes))
                .collect()
        };

        let mut tube_pack = VertexPack::new(CHUNK_VERTS);
        let mut line_verts = Vec::new();
        let mut tube_vert_ends = Vec::with_capacity(buf.moves.len());
        let mut line_vert_ends = Vec::with_capacity(buf.moves.len());

        for (tubes, lines) in per_move {
            if !tubes.is_empty() {
                tube_pack.extend(&tubes);
            }
            if !lines.is_empty() {
                line_verts.extend_from_slice(&lines);
            }
            tube_vert_ends.push(tube_pack.len() as u32);
            line_vert_ends.push(line_verts.len() as u32);
        }

        let tube_total = tube_pack.len() as u32;
        Self {
            tube_chunks: tube_pack.freeze(),
            tube_total,
            line_verts: Arc::from(line_verts),
            tube_vert_ends: Arc::from(tube_vert_ends),
            line_vert_ends: Arc::from(line_vert_ends),
        }
    }

    /// Recolor existing geometry in place for a new `ColorScheme` (or updated filament/tool palette)
    /// without regenerating any tube positions or normals.
    pub fn recolored(&self, buf: &ToolpathBuffer, scheme: ColorScheme) -> Self {
        if self.tube_vert_ends.len() != buf.moves.len()
            || self.line_vert_ends.len() != buf.moves.len()
        {
            return self.clone();
        }

        let move_colors: Vec<[f32; 3]> = if buf.moves.len() >= 2048 {
            buf.moves
                .par_iter()
                .map(|mv| buf.move_color(mv, scheme))
                .collect()
        } else {
            buf.moves
                .iter()
                .map(|mv| buf.move_color(mv, scheme))
                .collect()
        };

        // Recolor tube chunks by copying positions & normals and substituting per-move RGB.
        let mut new_chunks: Vec<Arc<[Vertex]>> = Vec::with_capacity(self.tube_chunks.len());
        let mut global_base = 0u32;
        let mut move_cursor = 0usize;
        for chunk in self.tube_chunks.iter() {
            let mut copy = chunk.to_vec();
            let chunk_len = copy.len() as u32;
            let chunk_end = global_base + chunk_len;
            while move_cursor < self.tube_vert_ends.len() {
                let m_start = if move_cursor == 0 {
                    0
                } else {
                    self.tube_vert_ends[move_cursor - 1]
                };
                let m_end = self.tube_vert_ends[move_cursor];
                if m_end <= global_base {
                    move_cursor += 1;
                    continue;
                }
                if m_start >= chunk_end {
                    break;
                }
                let local_start = m_start.saturating_sub(global_base) as usize;
                let local_end = (m_end.min(chunk_end) - global_base) as usize;
                let color = move_colors[move_cursor];
                for v in &mut copy[local_start..local_end] {
                    v.color = color;
                }
                if m_end <= chunk_end {
                    move_cursor += 1;
                } else {
                    break;
                }
            }
            global_base = chunk_end;
            new_chunks.push(Arc::from(copy));
        }

        // Recolor travel lines.
        let mut new_lines = self.line_verts.to_vec();
        let mut prev_line = 0usize;
        for (m_idx, &end) in self.line_vert_ends.iter().enumerate() {
            let end = (end as usize).min(new_lines.len());
            if end > prev_line {
                let color = move_colors[m_idx];
                for v in &mut new_lines[prev_line..end] {
                    v.color = color;
                }
            }
            prev_line = end;
        }

        Self {
            tube_chunks: Arc::from(new_chunks),
            tube_total: self.tube_total,
            line_verts: Arc::from(new_lines),
            tube_vert_ends: self.tube_vert_ends.clone(),
            line_vert_ends: self.line_vert_ends.clone(),
        }
    }

    /// Compute O(1) GPU draw spans for a contiguous range of move indices.
    pub fn draw_ranges_for_moves(&self, move_range: Range<usize>) -> ToolpathDrawRanges {
        if self.tube_vert_ends.is_empty() {
            return ToolpathDrawRanges {
                tube_start: 0,
                tube_count: self.tube_total,
                line_start: 0,
                line_count: self.line_verts.len() as u32,
            };
        }
        let n = self.tube_vert_ends.len();
        let start = move_range.start.min(n);
        let end = move_range.end.min(n);
        if start >= end {
            return ToolpathDrawRanges::default();
        }
        let tube_start = if start == 0 {
            0
        } else {
            self.tube_vert_ends[start - 1]
        };
        let tube_end = self.tube_vert_ends[end - 1];
        let line_start = if start == 0 {
            0
        } else {
            self.line_vert_ends[start - 1]
        };
        let line_end = self.line_vert_ends[end - 1];
        ToolpathDrawRanges {
            tube_start,
            tube_count: tube_end.saturating_sub(tube_start),
            line_start,
            line_count: line_end.saturating_sub(line_start),
        }
    }

    pub fn tube_vertex_count(&self) -> u32 {
        self.tube_total
    }

    pub fn line_vertex_count(&self) -> u32 {
        self.line_verts.len() as u32
    }
}

fn tessellate_move(
    buf: &ToolpathBuffer,
    mv: &ToolpathMove,
    visibility: PreviewVisibility,
    scheme: ColorScheme,
    volumetric_tubes: bool,
) -> (Vec<Vertex>, Vec<Vertex>) {
    if !visibility.is_visible(mv.role) {
        return (Vec::new(), Vec::new());
    }
    let color = buf.move_color(mv, scheme);
    let mut tubes = Vec::new();
    let mut lines = Vec::new();

    match mv.role {
        ExtrusionRole::Travel => {
            emit_travel_line(&mut lines, mv, color);
        }
        ExtrusionRole::Retract => {
            emit_retract_cone(&mut tubes, mv, color, true);
        }
        ExtrusionRole::Unretract => {
            emit_retract_cone(&mut tubes, mv, color, false);
        }
        ExtrusionRole::Seam => {
            emit_seam_diamond(&mut tubes, mv, color);
        }
        ExtrusionRole::Wipe => {
            emit_wipe_glyph(&mut tubes, mv, color);
        }
        _ if volumetric_tubes => {
            emit_extrusion_tube(&mut tubes, mv, color);
        }
        _ => {
            emit_extrusion_line(&mut lines, mv, color);
        }
    }

    (tubes, lines)
}

/// Emit a crisp 2-vertex line segment for thin-line (non-volumetric) preview mode.
fn emit_extrusion_line(out: &mut Vec<Vertex>, mv: &ToolpathMove, color: [f32; 3]) {
    if mv.length_mm() < 1e-4 {
        return;
    }
    let n = [0.0, 0.0, 1.0];
    let z_mid = (mv.layer_height_mm.max(0.05)) * 0.5;
    out.push(Vertex {
        position: [mv.start.x, mv.start.y, mv.start.z - z_mid],
        normal: n,
        color,
    });
    out.push(Vertex {
        position: [mv.end.x, mv.end.y, mv.end.z - z_mid],
        normal: n,
        color,
    });
}

/// Emit a thin crisp travel line lifted slightly above layer Z to avoid z-fighting.
fn emit_travel_line(out: &mut Vec<Vertex>, mv: &ToolpathMove, color: [f32; 3]) {
    if mv.length_mm() < 1e-4 {
        return;
    }
    let n = [0.0, 0.0, 1.0];
    let lift = 0.03;
    out.push(Vertex {
        position: [mv.start.x, mv.start.y, mv.start.z + lift],
        normal: n,
        color,
    });
    out.push(Vertex {
        position: [mv.end.x, mv.end.y, mv.end.z + lift],
        normal: n,
        color,
    });
}

/// Emit a 3D volumetric hexagonal stadium tube scaled by `line_width_mm` × `layer_height_mm`
/// with outward per-face normals and watertight end caps.
pub(crate) fn emit_extrusion_tube(out: &mut Vec<Vertex>, mv: &ToolpathMove, color: [f32; 3]) {
    let w = mv.line_width_mm.clamp(0.08, 4.0);
    let h = mv.layer_height_mm.clamp(0.04, 2.0);
    // G-code Z marks the top of the printed slab; offset centerline down by h/2 so
    // layer 0 rests flush on z=0 and stacked layers meet cleanly with visible ridges.
    let shift_z = if mv.start.z.min(mv.end.z) >= h * 0.5 {
        -h * 0.5
    } else {
        0.0
    };
    let a = mv.start + Vec3::new(0.0, 0.0, shift_z);
    let b = mv.end + Vec3::new(0.0, 0.0, shift_z);
    emit_stadium_capsule(out, a, b, w, h, color);
}

fn emit_stadium_capsule(
    out: &mut Vec<Vertex>,
    a: Vec3,
    b: Vec3,
    width: f32,
    height: f32,
    color: [f32; 3],
) {
    let delta = b - a;
    let len = delta.length();
    if !len.is_finite() || len < 1e-4 {
        return;
    }
    let dir = delta / len;
    let helper = if dir.z.abs() < 0.99 { Vec3::Z } else { Vec3::X };
    let side = dir.cross(helper).normalize_or_zero();
    if side.length_squared() < 1e-8 {
        return;
    }
    let up = side.cross(dir).normalize_or_zero();

    let hw = width * 0.5;
    let hh = height * 0.5;
    // Flat top/bottom width leaves beveled left & right flanks that highlight layer ridges.
    let fw = (hw - hh * 0.45).max(hw * 0.38);

    let offsets: [(f32, f32); 6] = [
        (fw, hh),   // 0: top-right
        (hw, 0.0),  // 1: mid-right
        (fw, -hh),  // 2: bottom-right
        (-fw, -hh), // 3: bottom-left
        (-hw, 0.0), // 4: mid-left
        (-fw, hh),  // 5: top-left
    ];

    let mut ring_a = [Vec3::ZERO; 6];
    let mut ring_b = [Vec3::ZERO; 6];
    let mut radial = [Vec3::ZERO; 6];
    for i in 0..6 {
        let off = side * offsets[i].0 + up * offsets[i].1;
        radial[i] = off;
        ring_a[i] = a + off;
        ring_b[i] = b + off;
    }

    out.reserve(60);

    // 6 side quads (12 triangles)
    for i in 0..6 {
        let j = (i + 1) % 6;
        let outward = radial[i] + radial[j];
        push_outward_tri(out, ring_a[i], ring_a[j], ring_b[j], color, outward);
        push_outward_tri(out, ring_a[i], ring_b[j], ring_b[i], color, outward);
    }

    // Start cap (4 triangles, outward = -dir)
    for i in 1..5 {
        push_outward_tri(out, ring_a[0], ring_a[i], ring_a[i + 1], color, -dir);
    }

    // End cap (4 triangles, outward = +dir)
    for i in 1..5 {
        push_outward_tri(out, ring_b[0], ring_b[i], ring_b[i + 1], color, dir);
    }
}

/// Upward 3D cone for `Retract` (`upward = true`), downward 3D cone for `Unretract` (`upward = false`).
fn emit_retract_cone(out: &mut Vec<Vertex>, mv: &ToolpathMove, color: [f32; 3], upward: bool) {
    let w = mv.line_width_mm.clamp(0.20, 1.5);
    let h = mv.layer_height_mm.clamp(0.10, 1.0);
    let radius = (w * 0.72).clamp(0.22, 0.75);
    let cone_h = (h * 2.6).clamp(0.45, 1.5);

    let (base, tip, axis) = if upward {
        (mv.start, mv.start + Vec3::new(0.0, 0.0, cone_h), Vec3::Z)
    } else {
        (mv.start + Vec3::new(0.0, 0.0, cone_h), mv.start, -Vec3::Z)
    };

    const SEGS: usize = 6;
    let mut ring = [Vec3::ZERO; SEGS];
    for (i, slot) in ring.iter_mut().enumerate() {
        let theta = i as f32 / SEGS as f32 * std::f32::consts::TAU;
        *slot = base + Vec3::new(theta.cos() * radius, theta.sin() * radius, 0.0);
    }

    out.reserve(SEGS * 3 + (SEGS - 2) * 3);
    for i in 0..SEGS {
        let j = (i + 1) % SEGS;
        let radial = (ring[i] - base) + (ring[j] - base) + axis * radius;
        push_outward_tri(out, ring[i], ring[j], tip, color, radial);
    }
    for i in 1..(SEGS - 1) {
        push_outward_tri(out, ring[0], ring[i], ring[i + 1], color, -axis);
    }
}

/// 3D octahedron / diamond marker for `Seam` points.
fn emit_seam_diamond(out: &mut Vec<Vertex>, mv: &ToolpathMove, color: [f32; 3]) {
    let w = mv.line_width_mm.clamp(0.20, 1.5);
    let h = mv.layer_height_mm.clamp(0.10, 1.0);
    let r = (w * 0.62).clamp(0.20, 0.60);
    let hh = (h * 0.90).clamp(0.18, 0.60);
    let shift_z = if mv.start.z >= h * 0.5 { -h * 0.5 } else { 0.0 };
    let center = mv.start + Vec3::new(0.0, 0.0, shift_z);
    emit_octahedron(out, center, r, hh, color);
}

/// Thin lifted volumetric ribbon for `Wipe` trajectories (or diamond if zero-length).
fn emit_wipe_glyph(out: &mut Vec<Vertex>, mv: &ToolpathMove, color: [f32; 3]) {
    let w = (mv.line_width_mm.clamp(0.15, 2.0) * 0.45).max(0.10);
    let h = (mv.layer_height_mm.clamp(0.08, 1.0) * 0.55).max(0.06);
    let lift = Vec3::new(0.0, 0.0, 0.03);
    if mv.length_mm() >= 1e-4 {
        emit_stadium_capsule(out, mv.start + lift, mv.end + lift, w, h, color);
    } else {
        emit_octahedron(out, mv.start + lift, w, h, color);
    }
}

fn emit_octahedron(out: &mut Vec<Vertex>, center: Vec3, r: f32, hh: f32, color: [f32; 3]) {
    let top = center + Vec3::new(0.0, 0.0, hh);
    let bot = center - Vec3::new(0.0, 0.0, hh);
    let eq = [
        center + Vec3::new(r, 0.0, 0.0),
        center + Vec3::new(0.0, r, 0.0),
        center + Vec3::new(-r, 0.0, 0.0),
        center + Vec3::new(0.0, -r, 0.0),
    ];
    out.reserve(24);
    for i in 0..4 {
        let j = (i + 1) % 4;
        let out_top = (eq[i] - center) + (eq[j] - center) + Vec3::new(0.0, 0.0, hh);
        push_outward_tri(out, eq[i], eq[j], top, color, out_top);
        let out_bot = (eq[i] - center) + (eq[j] - center) - Vec3::new(0.0, 0.0, hh);
        push_outward_tri(out, eq[j], eq[i], bot, color, out_bot);
    }
}

/// Emit one CCW triangle whose geometric normal aligns with `outward` and is unit-length.
fn push_outward_tri(
    out: &mut Vec<Vertex>,
    a: Vec3,
    b: Vec3,
    c: Vec3,
    color: [f32; 3],
    outward: Vec3,
) {
    let mut pts = [a, b, c];
    let mut n = (b - a).cross(c - a);
    let len_sq = n.length_squared();
    if !len_sq.is_finite() || len_sq < 1e-14 {
        return;
    }
    if n.dot(outward) < 0.0 {
        pts.swap(1, 2);
        n = -n;
    }
    let n = n / len_sq.sqrt();
    let n3 = [n.x, n.y, n.z];
    for p in pts {
        out.push(Vertex {
            position: [p.x, p.y, p.z],
            normal: n3,
            color,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use elysian_preview::{FilamentMeta, SliceRange};

    #[allow(clippy::too_many_arguments)]
    fn test_move(
        layer: u32,
        from: [f32; 3],
        to: [f32; 3],
        role: ExtrusionRole,
        speed: f32,
        flow: f32,
        extruder: u8,
        filament: u8,
    ) -> ToolpathMove {
        ToolpathMove::from_processed(
            from,
            to,
            role,
            speed,
            flow,
            layer,
            to[2],
            (layer + 1) as f32 * 10.0,
            if layer == 0 { 0 } else { 100 },
            extruder,
            filament,
            0.42,
            0.20,
            0.0,
            0.0,
        )
    }

    fn sample_multi_layer_buffer() -> ToolpathBuffer {
        let moves = vec![
            test_move(
                0,
                [0.0, 0.0, 0.2],
                [20.0, 0.0, 0.2],
                ExtrusionRole::OuterWall,
                80.0,
                6.0,
                0,
                0,
            ),
            test_move(
                0,
                [20.0, 0.0, 0.2],
                [20.0, 20.0, 0.2],
                ExtrusionRole::InnerWall,
                140.0,
                11.0,
                0,
                0,
            ),
            test_move(
                0,
                [20.0, 20.0, 0.2],
                [20.0, 20.0, 0.2],
                ExtrusionRole::Retract,
                40.0,
                0.0,
                0,
                0,
            ),
            test_move(
                0,
                [20.0, 20.0, 0.2],
                [0.0, 20.0, 0.2],
                ExtrusionRole::Travel,
                400.0,
                0.0,
                0,
                0,
            ),
            test_move(
                1,
                [0.0, 0.0, 0.4],
                [20.0, 0.0, 0.4],
                ExtrusionRole::SparseInfill,
                240.0,
                20.0,
                1,
                1,
            ),
            test_move(
                1,
                [20.0, 0.0, 0.4],
                [18.0, 0.0, 0.4],
                ExtrusionRole::Wipe,
                80.0,
                0.0,
                1,
                1,
            ),
            test_move(
                1,
                [18.0, 0.0, 0.4],
                [18.0, 0.0, 0.4],
                ExtrusionRole::Seam,
                0.0,
                0.0,
                1,
                1,
            ),
            test_move(
                1,
                [18.0, 0.0, 0.4],
                [18.0, 0.0, 0.4],
                ExtrusionRole::Unretract,
                40.0,
                0.0,
                1,
                1,
            ),
        ];
        let filaments = vec![
            FilamentMeta {
                id: 0,
                name: "PLA 0".into(),
                color: [0.9, 0.2, 0.1],
                diameter_mm: 1.75,
                density_g_cm3: 1.24,
                cost_per_kg: 20.0,
            },
            FilamentMeta {
                id: 1,
                name: "PLA 1".into(),
                color: [0.1, 0.8, 0.3],
                diameter_mm: 1.75,
                density_g_cm3: 1.24,
                cost_per_kg: 20.0,
            },
        ];
        ToolpathBuffer::from_moves_with_filaments(moves, &filaments)
    }

    #[test]
    fn volumetric_tubes_and_markers_have_non_degenerate_ccw_normals() {
        let buf = sample_multi_layer_buffer();
        let mesh = ToolpathGpuMesh::build(&buf, PreviewVisibility::all(), ColorScheme::LineType);

        assert!(mesh.tube_vertex_count() > 0);
        assert_eq!(mesh.tube_vertex_count() % 3, 0);
        assert_eq!(
            mesh.line_vertex_count(),
            2,
            "single travel move -> 2 line verts"
        );

        let mut total_tris = 0usize;
        for chunk in mesh.tube_chunks.iter() {
            assert_eq!(chunk.len() % 3, 0);
            for tri in chunk.as_chunks::<3>().0 {
                total_tris += 1;
                let a = Vec3::from(tri[0].position);
                let b = Vec3::from(tri[1].position);
                let c = Vec3::from(tri[2].position);
                let geom = (b - a).cross(c - a);
                assert!(
                    geom.length_squared() > 1e-12,
                    "degenerate triangle found: {a:?}, {b:?}, {c:?}"
                );
                let stored = Vec3::from(tri[0].normal);
                assert!(
                    (stored.length() - 1.0).abs() < 1e-4,
                    "normal must be unit length, got {stored:?}"
                );
                assert!(
                    geom.dot(stored) > 0.0,
                    "triangle winding must match outward normal for back-face culling"
                );
            }
        }
        // 3 extrusion tubes (20 tris each) + 1 wipe tube (20 tris) + 2 retract/unretract cones (10 each) + 1 seam octahedron (8) = 108 tris
        assert_eq!(total_tris, 108);
    }

    #[test]
    fn extrusion_tube_dimensions_scale_with_width_and_height() {
        let mut narrow = Vec::new();
        let mut wide = Vec::new();
        let mut mv = test_move(
            0,
            [0.0, 0.0, 0.4],
            [10.0, 0.0, 0.4],
            ExtrusionRole::OuterWall,
            100.0,
            8.0,
            0,
            0,
        );
        mv.line_width_mm = 0.4;
        mv.layer_height_mm = 0.2;
        emit_extrusion_tube(&mut narrow, &mv, [1.0, 0.5, 0.2]);

        mv.line_width_mm = 1.2;
        mv.layer_height_mm = 0.6;
        emit_extrusion_tube(&mut wide, &mv, [1.0, 0.5, 0.2]);

        let y_span = |vs: &[Vertex]| {
            let min = vs
                .iter()
                .map(|v| v.position[1])
                .fold(f32::INFINITY, f32::min);
            let max = vs
                .iter()
                .map(|v| v.position[1])
                .fold(f32::NEG_INFINITY, f32::max);
            max - min
        };
        let z_span = |vs: &[Vertex]| {
            let min = vs
                .iter()
                .map(|v| v.position[2])
                .fold(f32::INFINITY, f32::min);
            let max = vs
                .iter()
                .map(|v| v.position[2])
                .fold(f32::NEG_INFINITY, f32::max);
            max - min
        };

        assert!((y_span(&narrow) - 0.4).abs() < 1e-4);
        assert!((z_span(&narrow) - 0.2).abs() < 1e-4);
        assert!((y_span(&wide) - 1.2).abs() < 1e-4);
        assert!((z_span(&wide) - 0.6).abs() < 1e-4);
    }

    #[test]
    fn recolor_preserves_geometry_and_updates_all_seven_schemes() {
        let buf = sample_multi_layer_buffer();
        let base = ToolpathGpuMesh::build(&buf, PreviewVisibility::all(), ColorScheme::LineType);

        for &scheme in ColorScheme::ALL {
            let recolored = base.recolored(&buf, scheme);
            assert_eq!(recolored.tube_vertex_count(), base.tube_vertex_count());
            assert_eq!(recolored.line_vertex_count(), base.line_vertex_count());
            assert!(Arc::ptr_eq(&recolored.tube_vert_ends, &base.tube_vert_ends));
            assert!(Arc::ptr_eq(&recolored.line_vert_ends, &base.line_vert_ends));

            // Positions and normals must remain bit-identical
            for (c_old, c_new) in base.tube_chunks.iter().zip(recolored.tube_chunks.iter()) {
                for (a, b) in c_old.iter().zip(c_new.iter()) {
                    assert_eq!(a.position, b.position);
                    assert_eq!(a.normal, b.normal);
                }
            }

            // First extrusion move color must match `buf.move_color`
            let expected = buf.move_color(&buf.moves[0], scheme);
            assert_eq!(recolored.tube_chunks[0][0].color, expected);
        }
    }

    #[test]
    fn fast_layer_and_move_range_slicing_uses_vertex_spans() {
        let buf = sample_multi_layer_buffer();
        let mesh = ToolpathGpuMesh::build(&buf, PreviewVisibility::all(), ColorScheme::LineType);

        let full =
            mesh.draw_ranges_for_moves(buf.moves_in_range(SliceRange::full(buf.layer_count())));
        assert_eq!(full.tube_start, 0);
        assert_eq!(full.tube_count, mesh.tube_vertex_count());
        assert_eq!(full.line_start, 0);
        assert_eq!(full.line_count, mesh.line_vertex_count());

        // Layer 0 only: 2 extrusions (120 verts) + 1 retract cone (30 verts) = 150 tube verts, 2 line verts
        let l0 = mesh.draw_ranges_for_moves(buf.moves_in_range(SliceRange::single_layer(0, None)));
        assert_eq!(l0.tube_start, 0);
        assert_eq!(l0.tube_count, 150);
        assert_eq!(l0.line_start, 0);
        assert_eq!(l0.line_count, 2);

        // Layer 1 only: starts at 150, covers sparse infill (60) + wipe (60) + seam (24) + unretract (30) = 174
        let l1 = mesh.draw_ranges_for_moves(buf.moves_in_range(SliceRange::single_layer(1, None)));
        assert_eq!(l1.tube_start, 150);
        assert_eq!(l1.tube_count, 174);
        assert_eq!(l1.line_count, 0);

        // Single-layer move cutoff: first move of layer 1 only (SparseInfill -> 60 verts)
        let l1_m1 =
            mesh.draw_ranges_for_moves(buf.moves_in_range(SliceRange::single_layer(1, Some(1))));
        assert_eq!(l1_m1.tube_start, 150);
        assert_eq!(l1_m1.tube_count, 60);
    }

    #[test]
    fn thin_line_mode_replaces_extrusion_tubes_with_lines() {
        let buf = sample_multi_layer_buffer();
        let tubes = ToolpathGpuMesh::build_with_mode(
            &buf,
            PreviewVisibility::all(),
            ColorScheme::LineType,
            true,
        );
        let lines = ToolpathGpuMesh::build_with_mode(
            &buf,
            PreviewVisibility::all(),
            ColorScheme::LineType,
            false,
        );
        assert!(
            lines.tube_vertex_count() < tubes.tube_vertex_count(),
            "thin-line mode must omit extrusion tubes ({} vs {})",
            lines.tube_vertex_count(),
            tubes.tube_vertex_count()
        );
        assert!(
            lines.line_vertex_count() > tubes.line_vertex_count(),
            "thin-line mode must emit extrusion line vertices ({} vs {})",
            lines.line_vertex_count(),
            tubes.line_vertex_count()
        );
    }
}
