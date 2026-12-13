//! Mesh primitives, planar cut with cap closing, connected-component split,
//! and object / volume / plate CRUD operations on [`Model`].

use std::collections::{BTreeMap, HashMap};
use std::f32::consts::{PI, TAU};

use elysian_config::BedShape;
use elysian_geom::{Aabb3, TriangleMesh};
use glam::{Vec2, Vec3};

use crate::{
    drop_instance_to_bed, Instance, Model, ModelObject, ModelVolume, PartPlate, VolumeType,
};

/// Built-in parametric primitive meshes matching Bambu Studio's "Add Primitive".
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PrimitiveKind {
    Cube,
    Cylinder,
    Sphere,
    Disc,
}

impl PrimitiveKind {
    pub const ALL: [Self; 4] = [Self::Cube, Self::Cylinder, Self::Sphere, Self::Disc];

    pub fn label(self) -> &'static str {
        match self {
            Self::Cube => "Cube",
            Self::Cylinder => "Cylinder",
            Self::Sphere => "Sphere",
            Self::Disc => "Disc",
        }
    }

    pub fn default_size_mm(self) -> f32 {
        match self {
            Self::Cube => 20.0,
            Self::Cylinder => 20.0,
            Self::Sphere => 20.0,
            Self::Disc => 30.0,
        }
    }
}

impl std::fmt::Display for PrimitiveKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.label())
    }
}

/// Generate a closed, outward-CCW, manifold [`TriangleMesh`] resting on `Z = 0`
/// centered at `XY = (0, 0)`.
pub fn primitive_mesh(kind: PrimitiveKind, size_mm: f32) -> TriangleMesh {
    let s = size_mm.max(0.5);
    match kind {
        PrimitiveKind::Cube => make_cube(s, s, s),
        PrimitiveKind::Cylinder => make_cylinder(s * 0.5, s, 32),
        PrimitiveKind::Sphere => make_sphere(s * 0.5, 24, 16),
        PrimitiveKind::Disc => make_cylinder(s * 0.5, (s * 0.15).max(1.0), 32),
    }
}

fn make_cube(w: f32, d: f32, h: f32) -> TriangleMesh {
    let hx = w * 0.5;
    let hy = d * 0.5;
    let vertices = vec![
        Vec3::new(-hx, -hy, 0.0), // 0
        Vec3::new(hx, -hy, 0.0),  // 1
        Vec3::new(hx, hy, 0.0),   // 2
        Vec3::new(-hx, hy, 0.0),  // 3
        Vec3::new(-hx, -hy, h),   // 4
        Vec3::new(hx, -hy, h),    // 5
        Vec3::new(hx, hy, h),     // 6
        Vec3::new(-hx, hy, h),    // 7
    ];
    let indices = vec![
        [0, 3, 2],
        [0, 2, 1], // bottom (-Z)
        [4, 5, 6],
        [4, 6, 7], // top (+Z)
        [0, 1, 5],
        [0, 5, 4], // front (-Y)
        [2, 3, 7],
        [2, 7, 6], // back (+Y)
        [3, 0, 4],
        [3, 4, 7], // left (-X)
        [1, 2, 6],
        [1, 6, 5], // right (+X)
    ];
    TriangleMesh { vertices, indices }
}

fn make_cylinder(radius: f32, height: f32, segments: u32) -> TriangleMesh {
    let n = segments.max(6);
    let mut vertices = Vec::with_capacity((2 + 2 * n) as usize);
    let mut indices = Vec::with_capacity((4 * n) as usize);
    vertices.push(Vec3::new(0.0, 0.0, 0.0)); // 0: bottom center
    vertices.push(Vec3::new(0.0, 0.0, height)); // 1: top center
    for i in 0..n {
        let theta = TAU * (i as f32) / (n as f32);
        let (s, c) = theta.sin_cos();
        vertices.push(Vec3::new(radius * c, radius * s, 0.0));
    }
    for i in 0..n {
        let theta = TAU * (i as f32) / (n as f32);
        let (s, c) = theta.sin_cos();
        vertices.push(Vec3::new(radius * c, radius * s, height));
    }
    let b0 = 2;
    let t0 = 2 + n;
    for i in 0..n {
        let next = (i + 1) % n;
        let bi = b0 + i;
        let bn = b0 + next;
        let ti = t0 + i;
        let tn = t0 + next;
        // Bottom cap (-Z)
        indices.push([0, bn, bi]);
        // Top cap (+Z)
        indices.push([1, ti, tn]);
        // Side quad (outward)
        indices.push([bi, bn, tn]);
        indices.push([bi, tn, ti]);
    }
    TriangleMesh { vertices, indices }
}

fn make_sphere(radius: f32, lon: u32, lat: u32) -> TriangleMesh {
    let lon = lon.max(8);
    let lat = lat.max(6);
    let rings = lat - 1;
    let mut vertices = Vec::with_capacity((2 + rings * lon) as usize);
    let mut indices = Vec::with_capacity((2 * lon + 2 * (rings.saturating_sub(1)) * lon) as usize);
    // 0 = south pole, 1 = north pole
    vertices.push(Vec3::new(0.0, 0.0, 0.0));
    vertices.push(Vec3::new(0.0, 0.0, radius * 2.0));
    for j in 1..lat {
        let phi = -PI * 0.5 + PI * (j as f32) / (lat as f32);
        let (sp, cp) = phi.sin_cos();
        let z = radius + radius * sp;
        let rr = radius * cp;
        for i in 0..lon {
            let theta = TAU * (i as f32) / (lon as f32);
            let (st, ct) = theta.sin_cos();
            vertices.push(Vec3::new(rr * ct, rr * st, z));
        }
    }
    // South cap
    for i in 0..lon {
        let next = (i + 1) % lon;
        indices.push([0, 2 + next, 2 + i]);
    }
    // Middle bands
    for r in 0..(rings - 1) {
        let a0 = 2 + r * lon;
        let b0 = 2 + (r + 1) * lon;
        for i in 0..lon {
            let next = (i + 1) % lon;
            let ai = a0 + i;
            let an = a0 + next;
            let bi = b0 + i;
            let bn = b0 + next;
            indices.push([ai, an, bn]);
            indices.push([ai, bn, bi]);
        }
    }
    // North cap
    let last0 = 2 + (rings - 1) * lon;
    for i in 0..lon {
        let next = (i + 1) % lon;
        indices.push([1, last0 + i, last0 + next]);
    }
    TriangleMesh { vertices, indices }
}

/// Signed volume of a closed mesh (positive for outward CCW winding).
pub fn mesh_signed_volume(mesh: &TriangleMesh) -> f64 {
    let mut sum = 0.0_f64;
    for tri in &mesh.indices {
        let [a, b, c] = mesh.triangle(*tri);
        let ax = f64::from(a.x);
        let ay = f64::from(a.y);
        let az = f64::from(a.z);
        let bx = f64::from(b.x);
        let by = f64::from(b.y);
        let bz = f64::from(b.z);
        let cx = f64::from(c.x);
        let cy = f64::from(c.y);
        let cz = f64::from(c.z);
        let cross_x = by * cz - bz * cy;
        let cross_y = bz * cx - bx * cz;
        let cross_z = bx * cy - by * cx;
        sum += ax * cross_x + ay * cross_y + az * cross_z;
    }
    sum / 6.0
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
struct QuantKey(i64, i64, i64);

fn quantize_vertex(v: Vec3, scale: f32) -> QuantKey {
    QuantKey(
        (v.x * scale).round() as i64,
        (v.y * scale).round() as i64,
        (v.z * scale).round() as i64,
    )
}

/// Verify whether `mesh` is closed and edge-manifold (every directed edge has
/// exactly one oppositely directed twin edge after vertex welding at `1e-3` mm).
pub fn is_mesh_manifold(mesh: &TriangleMesh) -> bool {
    if mesh.indices.is_empty() {
        return false;
    }
    let mut edges: HashMap<(QuantKey, QuantKey), usize> =
        HashMap::with_capacity(mesh.indices.len() * 3);
    for tri in &mesh.indices {
        let [a, b, c] = mesh.triangle(*tri);
        let ka = quantize_vertex(a, 1000.0);
        let kb = quantize_vertex(b, 1000.0);
        let kc = quantize_vertex(c, 1000.0);
        if ka == kb || kb == kc || kc == ka {
            return false;
        }
        for (u, v) in [(ka, kb), (kb, kc), (kc, ka)] {
            *edges.entry((u, v)).or_insert(0) += 1;
        }
    }
    edges
        .iter()
        .all(|(&(u, v), &count)| count == 1 && edges.get(&(v, u)).copied() == Some(1))
}

/// Merge coincident vertices (within `1e-4` mm) and remap triangle indices (C++ `its_merge_vertices`).
pub fn merge_mesh_vertices(mesh: &mut TriangleMesh) {
    let mut new_verts: Vec<Vec3> = Vec::with_capacity(mesh.vertices.len());
    let mut map: HashMap<QuantKey, u32> = HashMap::with_capacity(mesh.vertices.len());
    let mut old_to_new: Vec<u32> = Vec::with_capacity(mesh.vertices.len());
    for &v in &mesh.vertices {
        let key = quantize_vertex(v, 10_000.0);
        let idx = *map.entry(key).or_insert_with(|| {
            let id = new_verts.len() as u32;
            new_verts.push(v);
            id
        });
        old_to_new.push(idx);
    }
    for tri in &mut mesh.indices {
        tri[0] = old_to_new[tri[0] as usize];
        tri[1] = old_to_new[tri[1] as usize];
        tri[2] = old_to_new[tri[2] as usize];
    }
    mesh.vertices = new_verts;
}

/// Split a [`TriangleMesh`] into its edge-connected shells (matching C++ `its_split`).
///
/// Uses shared vertex-index edges for indexed meshes (preserving separate shells that
/// touch only at a single non-manifold vertex or coincident merged shells), and falls
/// back to quantized-position edge welding for unindexed triangle soups.
pub fn split_mesh_connected_components(mesh: &TriangleMesh) -> Vec<TriangleMesh> {
    let n = mesh.indices.len();
    if n == 0 {
        return Vec::new();
    }
    let mut parent: Vec<usize> = (0..n).collect();
    let mut rank: Vec<u8> = vec![0; n];

    fn find(parent: &mut [usize], mut x: usize) -> usize {
        while parent[x] != x {
            parent[x] = parent[parent[x]];
            x = parent[x];
        }
        x
    }

    fn union(parent: &mut [usize], rank: &mut [u8], a: usize, b: usize) {
        let ra = find(parent, a);
        let rb = find(parent, b);
        if ra == rb {
            return;
        }
        if rank[ra] < rank[rb] {
            parent[ra] = rb;
        } else if rank[ra] > rank[rb] {
            parent[rb] = ra;
        } else {
            parent[rb] = ra;
            rank[ra] += 1;
        }
    }

    // Detect if the mesh shares vertex indices or is an unindexed triangle soup.
    let mut edge_owner_idx: HashMap<(u32, u32), usize> = HashMap::with_capacity(n * 3);
    let mut shared_edge_hits = 0usize;
    for (ti, &[a, b, c]) in mesh.indices.iter().enumerate() {
        for (u, v) in [(a, b), (b, c), (c, a)] {
            let edge = if u <= v { (u, v) } else { (v, u) };
            if let Some(&prev_ti) = edge_owner_idx.get(&edge) {
                union(&mut parent, &mut rank, prev_ti, ti);
                shared_edge_hits += 1;
            } else {
                edge_owner_idx.insert(edge, ti);
            }
        }
    }

    // If no edges were shared by index (unindexed STL triangle soup), fall back to
    // quantized-position edge connectivity.
    if shared_edge_hits == 0 && n > 1 {
        let mut edge_owner_pos: HashMap<(QuantKey, QuantKey), usize> =
            HashMap::with_capacity(n * 3);
        for (ti, tri) in mesh.indices.iter().enumerate() {
            let Some(&va) = mesh.vertices.get(tri[0] as usize) else {
                continue;
            };
            let Some(&vb) = mesh.vertices.get(tri[1] as usize) else {
                continue;
            };
            let Some(&vc) = mesh.vertices.get(tri[2] as usize) else {
                continue;
            };
            let ka = quantize_vertex(va, 10_000.0);
            let kb = quantize_vertex(vb, 10_000.0);
            let kc = quantize_vertex(vc, 10_000.0);
            for (u, v) in [(ka, kb), (kb, kc), (kc, ka)] {
                let edge = if u <= v { (u, v) } else { (v, u) };
                if let Some(&prev_ti) = edge_owner_pos.get(&edge) {
                    union(&mut parent, &mut rank, prev_ti, ti);
                } else {
                    edge_owner_pos.insert(edge, ti);
                }
            }
        }
    }

    let mut groups: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for ti in 0..n {
        let root = find(&mut parent, ti);
        groups.entry(root).or_default().push(ti);
    }

    let mut out = Vec::with_capacity(groups.len());
    for tris in groups.into_values() {
        let mut sub_verts = Vec::new();
        let mut sub_indices = Vec::with_capacity(tris.len());
        let mut remap: HashMap<u32, u32> = HashMap::new();
        for ti in tris {
            let tri = mesh.indices[ti];
            let mut mapped = [0u32; 3];
            for (k, &vi) in tri.iter().enumerate() {
                let nv = *remap.entry(vi).or_insert_with(|| {
                    let idx = sub_verts.len() as u32;
                    sub_verts.push(mesh.vertices[vi as usize]);
                    idx
                });
                mapped[k] = nv;
            }
            sub_indices.push(mapped);
        }
        out.push(TriangleMesh {
            vertices: sub_verts,
            indices: sub_indices,
        });
    }
    out
}

/// An oriented cutting plane (`(p - origin) · normal = 0`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CutPlane {
    pub origin: Vec3,
    pub normal: Vec3,
}

impl CutPlane {
    pub fn horizontal_z(z: f32) -> Self {
        Self {
            origin: Vec3::new(0.0, 0.0, z),
            normal: Vec3::Z,
        }
    }

    pub fn normalized(self) -> Self {
        let n = self.normal.normalize_or_zero();
        Self {
            origin: self.origin,
            normal: if n.length_squared() < 1e-12 {
                Vec3::Z
            } else {
                n
            },
        }
    }

    #[inline]
    pub fn signed_distance(self, p: Vec3) -> f32 {
        (p - self.origin).dot(self.normal)
    }
}

/// Result of slicing a mesh by a [`CutPlane`].
#[derive(Debug, Clone)]
pub struct CutResult {
    /// Half-space `(p - origin) · normal <= 0` (below Z for horizontal cut).
    pub lower: Option<TriangleMesh>,
    /// Half-space `(p - origin) · normal >= 0` (above Z for horizontal cut).
    pub upper: Option<TriangleMesh>,
    /// Number of boundary segments closed along the cut plane.
    pub cut_segments: usize,
}

/// Convenience helper for cutting a mesh by a horizontal plane `Z = z`.
pub fn cut_mesh_at_z(mesh: &TriangleMesh, z: f32) -> CutResult {
    cut_mesh_at_plane(mesh, CutPlane::horizontal_z(z))
}

/// Clip `mesh` into lower (`<= 0`) and upper (`>= 0`) halves along `plane`
/// and close the cross-section on both halves via ear-clipping triangulation.
pub fn cut_mesh_at_plane(mesh: &TriangleMesh, plane: CutPlane) -> CutResult {
    const EPS: f32 = 1e-5;
    let plane = plane.normalized();

    let mut lower = MeshBuilder::default();
    let mut upper = MeshBuilder::default();

    for tri in &mesh.indices {
        let pts = mesh.triangle(*tri);
        let ds = [
            plane.signed_distance(pts[0]),
            plane.signed_distance(pts[1]),
            plane.signed_distance(pts[2]),
        ];

        let all_lo = ds.iter().all(|&d| d <= EPS);
        let all_hi = ds.iter().all(|&d| d >= -EPS);

        if all_lo && all_hi {
            // Coplanar triangle: place according to face normal alignment with cut plane.
            let n = (pts[1] - pts[0]).cross(pts[2] - pts[0]);
            if n.dot(plane.normal) >= 0.0 {
                lower.push_tri(pts[0], pts[1], pts[2]);
            } else {
                upper.push_tri(pts[0], pts[1], pts[2]);
            }
            continue;
        }
        if all_lo {
            lower.push_tri(pts[0], pts[1], pts[2]);
            continue;
        }
        if all_hi {
            upper.push_tri(pts[0], pts[1], pts[2]);
            continue;
        }

        // Straddling triangle: clip polygon against d <= 0 and d >= 0 in cyclic order.
        let lo_poly = clip_polygon_halfspace(&pts, &ds, true, EPS);
        let hi_poly = clip_polygon_halfspace(&pts, &ds, false, EPS);
        emit_convex_fan(&mut lower, &lo_poly);
        emit_convex_fan(&mut upper, &hi_poly);
    }

    let mut cut_segments = 0;
    if !lower.indices.is_empty() && !upper.indices.is_empty() {
        let open_edges = extract_open_plane_edges(&lower, plane);
        cut_segments = open_edges.len();
        if !open_edges.is_empty() {
            // Reverse open edges of `lower` so the cap stitches cleanly onto `lower`.
            let cap_edges: Vec<(Vec3, Vec3)> =
                open_edges.into_iter().map(|(a, b)| (b, a)).collect();
            let cap_tris = triangulate_plane_edges(&cap_edges, plane);
            for [a, b, c] in cap_tris {
                lower.push_tri(a, b, c);
                upper.push_tri(a, c, b);
            }
        }
    }

    CutResult {
        lower: lower.finish(),
        upper: upper.finish(),
        cut_segments,
    }
}

#[derive(Default)]
struct MeshBuilder {
    vertices: Vec<Vec3>,
    indices: Vec<[u32; 3]>,
    weld: HashMap<QuantKey, u32>,
}

impl MeshBuilder {
    fn add_vertex(&mut self, v: Vec3) -> u32 {
        let key = quantize_vertex(v, 10_000.0);
        if let Some(&idx) = self.weld.get(&key) {
            return idx;
        }
        let idx = self.vertices.len() as u32;
        self.vertices.push(v);
        self.weld.insert(key, idx);
        idx
    }

    fn push_tri(&mut self, a: Vec3, b: Vec3, c: Vec3) {
        let ia = self.add_vertex(a);
        let ib = self.add_vertex(b);
        let ic = self.add_vertex(c);
        if ia == ib || ib == ic || ic == ia {
            return;
        }
        let area2 = (self.vertices[ib as usize] - self.vertices[ia as usize])
            .cross(self.vertices[ic as usize] - self.vertices[ia as usize])
            .length_squared();
        if area2 <= 1e-12 {
            return;
        }
        self.indices.push([ia, ib, ic]);
    }

    fn finish(self) -> Option<TriangleMesh> {
        if self.indices.is_empty() {
            None
        } else {
            Some(TriangleMesh {
                vertices: self.vertices,
                indices: self.indices,
            })
        }
    }
}

fn clip_polygon_halfspace(pts: &[Vec3; 3], ds: &[f32; 3], keep_lower: bool, eps: f32) -> Vec<Vec3> {
    let mut out = Vec::with_capacity(4);
    let inside = |d: f32| if keep_lower { d <= eps } else { d >= -eps };
    for i in 0..3 {
        let j = (i + 1) % 3;
        let p0 = pts[i];
        let p1 = pts[j];
        let d0 = ds[i];
        let d1 = ds[j];
        let in0 = inside(d0);
        let in1 = inside(d1);
        if in0 {
            out.push(p0);
        }
        if in0 != in1 {
            let denom = d0 - d1;
            if denom.abs() > 1e-12 {
                let t = (d0 / denom).clamp(0.0, 1.0);
                out.push(p0.lerp(p1, t));
            }
        }
    }
    // Deduplicate adjacent nearly-identical vertices
    let mut clean: Vec<Vec3> = Vec::with_capacity(out.len());
    for p in out {
        if clean
            .last()
            .is_none_or(|prev| prev.distance_squared(p) > 1e-10)
        {
            clean.push(p);
        }
    }
    if clean.len() >= 2
        && clean
            .first()
            .unwrap()
            .distance_squared(*clean.last().unwrap())
            <= 1e-10
    {
        clean.pop();
    }
    clean
}

fn emit_convex_fan(builder: &mut MeshBuilder, poly: &[Vec3]) {
    if poly.len() < 3 {
        return;
    }
    let v0 = poly[0];
    for w in poly[1..].windows(2) {
        builder.push_tri(v0, w[0], w[1]);
    }
}

/// Collect unmatched directed boundary edges of `mesh` whose endpoints both lie on `plane`.
fn extract_open_plane_edges(mesh: &MeshBuilder, plane: CutPlane) -> Vec<(Vec3, Vec3)> {
    const PLANE_TOL: f32 = 2e-3;
    let mut counts: HashMap<(u32, u32), isize> = HashMap::new();
    for &[a, b, c] in &mesh.indices {
        for (u, v) in [(a, b), (b, c), (c, a)] {
            let pu = mesh.vertices[u as usize];
            let pv = mesh.vertices[v as usize];
            if plane.signed_distance(pu).abs() <= PLANE_TOL
                && plane.signed_distance(pv).abs() <= PLANE_TOL
                && u != v
            {
                if let Some(rev) = counts.get_mut(&(v, u)) {
                    if *rev > 0 {
                        *rev -= 1;
                        continue;
                    }
                }
                *counts.entry((u, v)).or_insert(0) += 1;
            }
        }
    }
    let mut out = Vec::new();
    for ((u, v), c) in counts {
        for _ in 0..c.max(0) {
            out.push((mesh.vertices[u as usize], mesh.vertices[v as usize]));
        }
    }
    out
}

fn plane_basis(normal: Vec3) -> (Vec3, Vec3) {
    let ref_vec = if normal.z.abs() < 0.9 {
        Vec3::Z
    } else {
        Vec3::X
    };
    let u = ref_vec.cross(normal).normalize();
    let v = normal.cross(u).normalize();
    (u, v)
}

fn triangulate_plane_edges(edges: &[(Vec3, Vec3)], plane: CutPlane) -> Vec<[Vec3; 3]> {
    let (bu, bv) = plane_basis(plane.normal);
    let loops = chain_directed_edges(edges);
    if loops.is_empty() {
        return Vec::new();
    }

    // Project each loop into the plane's 2D (u, v) frame and compute signed area.
    let mut loops_2d: Vec<(Vec<Vec3>, Vec<Vec2>, f32)> = Vec::new();
    let mut total_area = 0.0_f32;
    for lp in loops {
        if lp.len() < 3 {
            continue;
        }
        let pts2: Vec<Vec2> = lp
            .iter()
            .map(|&p| {
                let d = p - plane.origin;
                Vec2::new(d.dot(bu), d.dot(bv))
            })
            .collect();
        let area = polygon_signed_area_2d(&pts2);
        if area.abs() > 1e-7 {
            total_area += area;
            loops_2d.push((lp, pts2, area));
        }
    }
    if loops_2d.is_empty() {
        return Vec::new();
    }

    // If overall signed area is negative (e.g. inward-wound input mesh like legacy cube),
    // flip loops to positive CCW for ear-clipping and flip emitted triangles back.
    let flip = total_area < 0.0;
    if flip {
        for (p3, p2, area) in &mut loops_2d {
            p3.reverse();
            p2.reverse();
            *area = -*area;
        }
    }

    let mut outers: Vec<(Vec<Vec3>, Vec<Vec2>)> = Vec::new();
    let mut holes: Vec<(Vec<Vec3>, Vec<Vec2>)> = Vec::new();
    for (p3, p2, area) in loops_2d {
        if area > 0.0 {
            outers.push((p3, p2));
        } else {
            holes.push((p3, p2));
        }
    }

    // Sort holes by rightmost X descending so bridging never crosses an unbridged hole.
    holes.sort_by(|(_, a), (_, b)| {
        let ma = a.iter().map(|p| p.x).fold(f32::NEG_INFINITY, f32::max);
        let mb = b.iter().map(|p| p.x).fold(f32::NEG_INFINITY, f32::max);
        mb.total_cmp(&ma)
    });

    for (h3, h2) in holes {
        if let Some(&sample) = h2.first() {
            if let Some(oi) = outers
                .iter()
                .position(|(_, o2)| point_in_polygon_2d(sample, o2))
            {
                let (o3, o2) = &mut outers[oi];
                bridge_hole_into_outer(o3, o2, &h3, &h2);
            }
        }
    }

    let mut tris = Vec::new();
    for (p3, p2) in outers {
        for [i0, i1, i2] in ear_clip_2d(&p2) {
            if flip {
                tris.push([p3[i0], p3[i2], p3[i1]]);
            } else {
                tris.push([p3[i0], p3[i1], p3[i2]]);
            }
        }
    }
    tris
}

fn chain_directed_edges(edges: &[(Vec3, Vec3)]) -> Vec<Vec<Vec3>> {
    let mut adj: HashMap<QuantKey, Vec<usize>> = HashMap::new();
    for (i, &(a, _)) in edges.iter().enumerate() {
        adj.entry(quantize_vertex(a, 1000.0)).or_default().push(i);
    }
    let mut used = vec![false; edges.len()];
    let mut loops = Vec::new();

    for start in 0..edges.len() {
        if used[start] {
            continue;
        }
        used[start] = true;
        let mut chain = vec![edges[start].0, edges[start].1];
        let start_key = quantize_vertex(edges[start].0, 1000.0);

        loop {
            let cur = *chain.last().unwrap();
            let cur_key = quantize_vertex(cur, 1000.0);
            if chain.len() >= 3 && cur_key == start_key {
                chain.pop();
                break;
            }
            let next_edge = adj
                .get(&cur_key)
                .and_then(|list| list.iter().copied().find(|&idx| !used[idx]))
                .or_else(|| {
                    // Nearest-endpoint fallback for slight numerical gaps.
                    let mut best = None;
                    let mut best_d2 = 1e-2_f32;
                    for (idx, &(a, _)) in edges.iter().enumerate() {
                        if used[idx] {
                            continue;
                        }
                        let d2 = cur.distance_squared(a);
                        if d2 < best_d2 {
                            best_d2 = d2;
                            best = Some(idx);
                        }
                    }
                    best
                });
            let Some(ni) = next_edge else {
                break;
            };
            used[ni] = true;
            chain.push(edges[ni].1);
            if chain.len() > edges.len() + 2 {
                break;
            }
        }
        if chain.len() >= 3 {
            loops.push(chain);
        }
    }
    loops
}

fn polygon_signed_area_2d(pts: &[Vec2]) -> f32 {
    let n = pts.len();
    if n < 3 {
        return 0.0;
    }
    let mut sum = 0.0_f32;
    for i in 0..n {
        let a = pts[i];
        let b = pts[(i + 1) % n];
        sum += a.x * b.y - b.x * a.y;
    }
    sum * 0.5
}

fn point_in_polygon_2d(p: Vec2, poly: &[Vec2]) -> bool {
    let mut inside = false;
    let n = poly.len();
    for i in 0..n {
        let a = poly[i];
        let b = poly[(i + 1) % n];
        if ((a.y > p.y) != (b.y > p.y))
            && (p.x < (b.x - a.x) * (p.y - a.y) / (b.y - a.y + 1e-12) + a.x)
        {
            inside = !inside;
        }
    }
    inside
}

fn bridge_hole_into_outer(
    outer3: &mut Vec<Vec3>,
    outer2: &mut Vec<Vec2>,
    hole3: &[Vec3],
    hole2: &[Vec2],
) {
    if outer2.is_empty() || hole2.is_empty() {
        return;
    }
    // Rightmost vertex of hole
    let (hi, _) = hole2
        .iter()
        .enumerate()
        .max_by(|(_, a), (_, b)| a.x.total_cmp(&b.x))
        .unwrap();
    let hp = hole2[hi];
    // Pick closest outer vertex with x >= hp.x (or overall closest if none)
    let oi = outer2
        .iter()
        .enumerate()
        .filter(|(_, p)| p.x >= hp.x - 1e-4)
        .min_by(|(_, a), (_, b)| a.distance_squared(hp).total_cmp(&b.distance_squared(hp)))
        .or_else(|| {
            outer2
                .iter()
                .enumerate()
                .min_by(|(_, a), (_, b)| a.distance_squared(hp).total_cmp(&b.distance_squared(hp)))
        })
        .map(|(i, _)| i)
        .unwrap_or(0);

    let mut new3 = Vec::with_capacity(outer3.len() + hole3.len() + 2);
    let mut new2 = Vec::with_capacity(outer2.len() + hole2.len() + 2);
    new3.extend_from_slice(&outer3[..=oi]);
    new2.extend_from_slice(&outer2[..=oi]);
    for k in 0..=hole3.len() {
        let idx = (hi + k) % hole3.len();
        new3.push(hole3[idx]);
        new2.push(hole2[idx]);
    }
    new3.push(outer3[oi]);
    new2.push(outer2[oi]);
    new3.extend_from_slice(&outer3[oi + 1..]);
    new2.extend_from_slice(&outer2[oi + 1..]);
    *outer3 = new3;
    *outer2 = new2;
}

fn cross2(a: Vec2, b: Vec2, c: Vec2) -> f32 {
    (b.x - a.x) * (c.y - a.y) - (b.y - a.y) * (c.x - a.x)
}

fn point_in_tri_2d(p: Vec2, a: Vec2, b: Vec2, c: Vec2) -> bool {
    let c1 = cross2(a, b, p);
    let c2 = cross2(b, c, p);
    let c3 = cross2(c, a, p);
    c1 >= -1e-6 && c2 >= -1e-6 && c3 >= -1e-6
}

fn ear_clip_2d(pts: &[Vec2]) -> Vec<[usize; 3]> {
    let mut ring: Vec<usize> = (0..pts.len()).collect();
    let mut tris = Vec::with_capacity(pts.len().saturating_sub(2));
    while ring.len() > 3 {
        let n = ring.len();
        let mut ear_found = None;
        for i in 0..n {
            let prev = ring[(i + n - 1) % n];
            let curr = ring[i];
            let next = ring[(i + 1) % n];
            let a = pts[prev];
            let b = pts[curr];
            let c = pts[next];
            if cross2(a, b, c) <= 1e-7 {
                continue;
            }
            let mut blocked = false;
            for &other in &ring {
                if other == prev || other == curr || other == next {
                    continue;
                }
                if pts[other].distance_squared(a) < 1e-10
                    || pts[other].distance_squared(b) < 1e-10
                    || pts[other].distance_squared(c) < 1e-10
                {
                    continue;
                }
                if point_in_tri_2d(pts[other], a, b, c) {
                    blocked = true;
                    break;
                }
            }
            if !blocked {
                ear_found = Some(i);
                break;
            }
        }
        let idx = ear_found.unwrap_or_else(|| {
            // Degenerate fallback: pick vertex with largest positive cross product.
            (0..n)
                .max_by(|&i, &j| {
                    let ci = cross2(
                        pts[ring[(i + n - 1) % n]],
                        pts[ring[i]],
                        pts[ring[(i + 1) % n]],
                    );
                    let cj = cross2(
                        pts[ring[(j + n - 1) % n]],
                        pts[ring[j]],
                        pts[ring[(j + 1) % n]],
                    );
                    ci.total_cmp(&cj)
                })
                .unwrap_or(0)
        });
        let prev = ring[(idx + n - 1) % n];
        let curr = ring[idx];
        let next = ring[(idx + 1) % n];
        tris.push([prev, curr, next]);
        ring.remove(idx);
    }
    if ring.len() == 3 {
        tris.push([ring[0], ring[1], ring[2]]);
    }
    tris
}

impl Model {
    fn next_object_id(&self) -> u32 {
        self.objects.iter().map(|o| o.object_id).max().unwrap_or(0) + 1
    }

    fn ensure_plate(&mut self, plate: usize) -> usize {
        if self.plates.is_empty() {
            self.plates.push(PartPlate {
                name: "Plate 1".into(),
                object_indices: (0..self.objects.len()).collect(),
                locked: false,
            });
        }
        plate.min(self.plates.len() - 1)
    }

    /// Recompute local printable AABBs for every object (for UI gizmo/picking caches).
    pub fn object_aabbs(&self) -> Vec<Aabb3> {
        self.objects
            .iter()
            .map(|o| o.mesh.aabb().unwrap_or_else(Aabb3::empty))
            .collect()
    }

    /// Compute a clean non-overlapping bed XY offset for placing a new object of
    /// `local_aabb` onto `plate`.
    fn smart_bed_offset(
        &self,
        plate: usize,
        local_aabb: Aabb3,
        bed: &BedShape,
        near: Option<Aabb3>,
    ) -> Vec3 {
        let (x0, y0, x1, y1) = bed.printable_aabb();
        let (cx, cy) = bed.center();
        let size = local_aabb.size();
        let occupied: Vec<Aabb3> = self
            .plate_object_indices(plate)
            .into_iter()
            .filter_map(|i| {
                let obj = self.objects.get(i)?;
                let inst = obj.instances.first().copied().unwrap_or_default();
                let a = obj.mesh.aabb()?;
                Some(inst.transform_aabb(a))
            })
            .collect();

        let overlaps = |cand: Aabb3| -> bool {
            occupied.iter().any(|o| {
                cand.min.x < o.max.x + 4.0
                    && o.min.x < cand.max.x + 4.0
                    && cand.min.y < o.max.y + 4.0
                    && o.min.y < cand.max.y + 4.0
            })
        };

        // Preferred origin: right next to `near` (for Clone) or bed center (for Add Primitive).
        let base_x = near.map(|a| a.max.x + 8.0).unwrap_or(cx - size.x * 0.5);
        let base_y = near.map(|a| a.min.y).unwrap_or(cy - size.y * 0.5);

        let step_x = (size.x + 8.0).max(12.0);
        let step_y = (size.y + 8.0).max(12.0);

        let mut candidates = vec![(base_x, base_y)];
        for ring in 1..=8 {
            let r = ring as f32;
            for (dx, dy) in [
                (r * step_x, 0.0),
                (-r * step_x, 0.0),
                (0.0, r * step_y),
                (0.0, -r * step_y),
                (r * step_x, r * step_y),
                (-r * step_x, r * step_y),
                (r * step_x, -r * step_y),
                (-r * step_x, -r * step_y),
            ] {
                candidates.push((base_x + dx, base_y + dy));
            }
        }

        for (tx, ty) in candidates {
            if tx < x0 + 2.0 || tx + size.x > x1 - 2.0 || ty < y0 + 2.0 || ty + size.y > y1 - 2.0 {
                continue;
            }
            let offset = Vec3::new(
                tx - local_aabb.min.x,
                ty - local_aabb.min.y,
                -local_aabb.min.z,
            );
            let cand = Aabb3 {
                min: local_aabb.min + offset,
                max: local_aabb.max + offset,
            };
            if !overlaps(cand) {
                return offset;
            }
        }

        // Fallback: place clamped near preferred position.
        let tx = base_x.clamp(x0 + 2.0, (x1 - size.x - 2.0).max(x0 + 2.0));
        let ty = base_y.clamp(y0 + 2.0, (y1 - size.y - 2.0).max(y0 + 2.0));
        Vec3::new(
            tx - local_aabb.min.x,
            ty - local_aabb.min.y,
            -local_aabb.min.z,
        )
    }

    /// Add a parametric primitive (`Cube` / `Cylinder` / `Sphere` / `Disc`) onto `plate`.
    pub fn add_primitive(
        &mut self,
        plate: usize,
        kind: PrimitiveKind,
        size_mm: f32,
        bed: &BedShape,
    ) -> usize {
        let plate = self.ensure_plate(plate);
        // Normalize implicit single-plate indices before adding a new object.
        if self.plates.len() == 1
            && self.plates[0].object_indices.is_empty()
            && !self.objects.is_empty()
        {
            self.plates[0].object_indices = (0..self.objects.len()).collect();
        }
        let mesh = primitive_mesh(kind, size_mm);
        let aabb = mesh.aabb().unwrap_or_else(Aabb3::empty);
        let offset = self.smart_bed_offset(plate, aabb, bed, None);
        let count = self.objects.len() + 1;
        let mut obj = ModelObject::new(format!("{} {count}", kind.label()), mesh);
        obj.object_id = self.next_object_id();
        obj.instances = vec![Instance {
            offset,
            ..Instance::default()
        }];
        let idx = self.objects.len();
        self.objects.push(obj);
        self.plates[plate].object_indices.push(idx);
        idx
    }

    /// Delete `object_idx` and repair all plate object index lists.
    pub fn delete_object(&mut self, object_idx: usize) -> bool {
        if object_idx >= self.objects.len() {
            return false;
        }
        self.objects.remove(object_idx);
        for plate in &mut self.plates {
            plate.object_indices.retain(|&i| i != object_idx);
            for i in &mut plate.object_indices {
                if *i > object_idx {
                    *i -= 1;
                }
            }
        }
        true
    }

    /// Clone `object_idx` onto `plate` with a non-overlapping bed offset.
    pub fn clone_object(
        &mut self,
        plate: usize,
        object_idx: usize,
        bed: &BedShape,
    ) -> Option<usize> {
        let src = self.objects.get(object_idx)?.clone();
        let plate = self.ensure_plate(plate);
        if self.plates.len() == 1 && self.plates[0].object_indices.is_empty() {
            self.plates[0].object_indices = (0..self.objects.len()).collect();
        }
        let local_aabb = src.mesh.aabb().unwrap_or_else(Aabb3::empty);
        let src_inst = src.instances.first().copied().unwrap_or_default();
        let world_aabb = src_inst.transform_aabb(local_aabb);
        let offset = self.smart_bed_offset(plate, local_aabb, bed, Some(world_aabb));

        let mut cloned = src;
        cloned.object_id = self.next_object_id();
        cloned.name = if cloned.name.is_empty() {
            format!("object {}", self.objects.len() + 1)
        } else {
            format!("{} (copy)", cloned.name)
        };
        let mut inst = src_inst;
        inst.offset = offset;
        let mesh_copy = cloned.printable_mesh();
        drop_instance_to_bed(&mesh_copy, &mut inst);
        cloned.instances = vec![inst];

        let idx = self.objects.len();
        self.objects.push(cloned);
        self.plates[plate].object_indices.push(idx);
        Some(idx)
    }

    /// Attach a [`VolumeType::Modifier`] primitive volume centered on `object_idx`.
    pub fn add_modifier_volume(
        &mut self,
        object_idx: usize,
        kind: PrimitiveKind,
        size_mm: f32,
    ) -> Option<usize> {
        self.add_typed_volume(object_idx, VolumeType::Modifier, kind, size_mm)
    }

    /// Attach a [`VolumeType::Negative`] primitive volume centered on `object_idx`.
    pub fn add_negative_volume(
        &mut self,
        object_idx: usize,
        kind: PrimitiveKind,
        size_mm: f32,
    ) -> Option<usize> {
        self.add_typed_volume(object_idx, VolumeType::Negative, kind, size_mm)
    }

    fn add_typed_volume(
        &mut self,
        object_idx: usize,
        volume_type: VolumeType,
        kind: PrimitiveKind,
        size_mm: f32,
    ) -> Option<usize> {
        let obj = self.objects.get_mut(object_idx)?;
        if obj.volumes.is_empty() {
            obj.volumes = obj.volumes_or_mesh();
        }
        let mut mesh = primitive_mesh(kind, size_mm);
        if let (Some(obj_aabb), Some(vol_aabb)) = (obj.mesh.aabb(), mesh.aabb()) {
            let obj_c = (obj_aabb.min + obj_aabb.max) * 0.5;
            let vol_c = (vol_aabb.min + vol_aabb.max) * 0.5;
            mesh.translate(obj_c - vol_c);
        }
        let next_part_id = obj.volumes.iter().map(|v| v.part_id).max().unwrap_or(0) + 1;
        let prefix = match volume_type {
            VolumeType::Modifier => "Modifier",
            VolumeType::Negative => "Negative",
            VolumeType::SupportEnforcer => "Support Enforcer",
            VolumeType::SupportBlocker => "Support Blocker",
            VolumeType::ModelPart => "Part",
        };
        let mut vol = ModelVolume::model_part(
            format!("{prefix}-{}-{}", kind.label(), next_part_id),
            mesh,
            next_part_id,
        );
        vol.volume_type = volume_type;
        let vi = obj.volumes.len();
        obj.volumes.push(vol);
        if volume_type.is_model_part() {
            obj.rebuild_printable_mesh();
        }
        Some(vi)
    }

    /// Remove a volume from `object_idx` (refuses to delete the last remaining model part).
    pub fn delete_volume(&mut self, object_idx: usize, vol_idx: usize) -> bool {
        let Some(obj) = self.objects.get_mut(object_idx) else {
            return false;
        };
        if vol_idx >= obj.volumes.len() {
            return false;
        }
        let model_parts = obj
            .volumes
            .iter()
            .filter(|v| v.volume_type.is_model_part())
            .count();
        if obj.volumes[vol_idx].volume_type.is_model_part() && model_parts <= 1 {
            return false;
        }
        obj.volumes.remove(vol_idx);
        obj.rebuild_printable_mesh();
        true
    }

    /// Split `object_idx` into separate [`ModelObject`]s on `plate` using either
    /// multiple model volumes or disconnected mesh components.
    /// Returns the indices of the resulting objects (empty if nothing split).
    pub fn split_to_objects(&mut self, plate: usize, object_idx: usize) -> Vec<usize> {
        let Some(src) = self.objects.get(object_idx).cloned() else {
            return Vec::new();
        };
        let plate = self.ensure_plate(plate);
        if self.plates.len() == 1 && self.plates[0].object_indices.is_empty() {
            self.plates[0].object_indices = (0..self.objects.len()).collect();
        }
        let inst = src.instances.first().copied().unwrap_or_default();
        let volumes = src.volumes_or_mesh();

        // Gather pieces: each model-part volume split into its connected shells.
        let mut pieces: Vec<(String, TriangleMesh, BTreeMap<String, String>)> = Vec::new();
        for vol in &volumes {
            if !vol.volume_type.is_model_part() {
                continue;
            }
            let world_mesh = inst.apply_to_mesh(&vol.mesh);
            let comps = split_mesh_connected_components(&world_mesh);
            if comps.len() <= 1 {
                if !world_mesh.indices.is_empty() {
                    pieces.push((vol.name.clone(), world_mesh, vol.config.clone()));
                }
            } else {
                for (ci, comp) in comps.into_iter().enumerate() {
                    pieces.push((format!("{}_{}", vol.name, ci + 1), comp, vol.config.clone()));
                }
            }
        }

        if pieces.len() <= 1 {
            return Vec::new();
        }

        // Replace original object with the first piece, append remaining pieces.
        let mut result_indices = Vec::with_capacity(pieces.len());
        let mut iter = pieces.into_iter();
        if let Some((name, mesh, config)) = iter.next() {
            let mut first_obj = ModelObject::new(name, mesh);
            first_obj.object_id = src.object_id;
            first_obj.volumes[0].config = config;
            if let Some(inst0) = first_obj.instances.first_mut() {
                drop_instance_to_bed(&first_obj.mesh, inst0);
            }
            self.objects[object_idx] = first_obj;
            result_indices.push(object_idx);
        }

        for (name, mesh, config) in iter {
            let mut obj = ModelObject::new(name, mesh);
            obj.object_id = self.next_object_id();
            obj.volumes[0].config = config;
            if let Some(inst0) = obj.instances.first_mut() {
                drop_instance_to_bed(&obj.mesh, inst0);
            }
            let idx = self.objects.len();
            self.objects.push(obj);
            self.plates[plate].object_indices.push(idx);
            result_indices.push(idx);
        }

        result_indices
    }

    /// Split disconnected mesh shells inside `object_idx` into separate [`ModelVolume`]
    /// parts of the same object. Returns the new total volume count.
    pub fn split_to_parts(&mut self, object_idx: usize) -> usize {
        let Some(obj) = self.objects.get_mut(object_idx) else {
            return 0;
        };
        let volumes = obj.volumes_or_mesh();
        let mut next_part_id = volumes.iter().map(|v| v.part_id).max().unwrap_or(0) + 1;
        let mut new_volumes = Vec::new();
        for vol in volumes {
            if !vol.volume_type.is_model_part() {
                new_volumes.push(vol);
                continue;
            }
            let comps = split_mesh_connected_components(&vol.mesh);
            if comps.len() <= 1 {
                new_volumes.push(vol);
            } else {
                for (ci, comp) in comps.into_iter().enumerate() {
                    let pid = if ci == 0 {
                        vol.part_id
                    } else {
                        let id = next_part_id;
                        next_part_id += 1;
                        id
                    };
                    let mut part =
                        ModelVolume::model_part(format!("{}_part{}", vol.name, ci + 1), comp, pid);
                    part.config = vol.config.clone();
                    part.hidden = vol.hidden;
                    new_volumes.push(part);
                }
            }
        }
        obj.volumes = new_volumes;
        obj.rebuild_printable_mesh();
        obj.volumes.len()
    }

    /// Perform a horizontal planar cut of `object_idx` at `world_z`.
    /// Returns the object indices of the kept halves, or `None` if the cut missed.
    #[allow(clippy::too_many_arguments)]
    pub fn cut_object_at_z(
        &mut self,
        plate: usize,
        object_idx: usize,
        world_z: f32,
        keep_lower: bool,
        keep_upper: bool,
        drop_upper_to_bed: bool,
        bed: &BedShape,
    ) -> Option<Vec<usize>> {
        if !keep_lower && !keep_upper {
            return None;
        }
        let src = self.objects.get(object_idx)?.clone();
        let plate = self.ensure_plate(plate);
        if self.plates.len() == 1 && self.plates[0].object_indices.is_empty() {
            self.plates[0].object_indices = (0..self.objects.len()).collect();
        }
        let inst = src.instances.first().copied().unwrap_or_default();
        let world_mesh = inst.apply_to_mesh(&src.printable_mesh());
        let cut = cut_mesh_at_z(&world_mesh, world_z);

        let mut kept: Vec<(String, TriangleMesh, bool)> = Vec::new();
        if keep_lower {
            if let Some(lo) = cut.lower {
                kept.push((format!("{}_lower", src.name), lo, false));
            }
        }
        if keep_upper {
            if let Some(hi) = cut.upper {
                kept.push((format!("{}_upper", src.name), hi, drop_upper_to_bed));
            }
        }
        if kept.is_empty() {
            return None;
        }

        let mut result_indices = Vec::with_capacity(kept.len());
        let mut iter = kept.into_iter();
        if let Some((name, mesh, drop_bed)) = iter.next() {
            let mut obj = ModelObject::new(name, mesh);
            obj.object_id = src.object_id;
            if let Some(v0) = src.volumes.first() {
                obj.volumes[0].config = v0.config.clone();
            }
            if drop_bed {
                if let Some(inst0) = obj.instances.first_mut() {
                    drop_instance_to_bed(&obj.mesh, inst0);
                }
            }
            self.objects[object_idx] = obj;
            result_indices.push(object_idx);
        }
        for (name, mesh, drop_bed) in iter {
            let local_aabb = mesh.aabb().unwrap_or_else(Aabb3::empty);
            let mut obj = ModelObject::new(name, mesh);
            obj.object_id = self.next_object_id();
            if let Some(v0) = src.volumes.first() {
                obj.volumes[0].config = v0.config.clone();
            }
            if drop_bed {
                let first_aabb = self.objects[object_idx].mesh.aabb();
                let offset = self.smart_bed_offset(plate, local_aabb, bed, first_aabb);
                obj.instances = vec![Instance {
                    offset,
                    ..Instance::default()
                }];
            }
            let idx = self.objects.len();
            self.objects.push(obj);
            self.plates[plate].object_indices.push(idx);
            result_indices.push(idx);
        }
        Some(result_indices)
    }

    /// Append a new empty build plate and return its index.
    pub fn add_plate(&mut self, name: Option<String>) -> usize {
        if self.plates.len() == 1
            && self.plates[0].object_indices.is_empty()
            && !self.objects.is_empty()
        {
            self.plates[0].object_indices = (0..self.objects.len()).collect();
        }
        let idx = self.plates.len();
        let name = name.unwrap_or_else(|| format!("Plate {}", idx + 1));
        self.plates.push(PartPlate {
            name,
            object_indices: Vec::new(),
            locked: false,
        });
        idx
    }

    /// Delete `plate_idx` (refuses to delete the last remaining plate).
    /// Objects that belonged exclusively to the deleted plate are removed.
    pub fn delete_plate(&mut self, plate_idx: usize) -> bool {
        if self.plates.len() <= 1 || plate_idx >= self.plates.len() {
            return false;
        }
        let removed = self.plates.remove(plate_idx);
        let mut exclusive: Vec<usize> = removed
            .object_indices
            .into_iter()
            .filter(|idx| !self.plates.iter().any(|p| p.object_indices.contains(idx)))
            .collect();
        exclusive.sort_unstable();
        exclusive.dedup();
        for idx in exclusive.into_iter().rev() {
            self.delete_object(idx);
        }
        true
    }

    /// Move `object_idx` from whichever plate(s) reference it onto `target_plate`.
    pub fn move_object_to_plate(&mut self, object_idx: usize, target_plate: usize) -> bool {
        if object_idx >= self.objects.len() || target_plate >= self.plates.len() {
            return false;
        }
        for plate in &mut self.plates {
            plate.object_indices.retain(|&i| i != object_idx);
        }
        self.plates[target_plate].object_indices.push(object_idx);
        true
    }
}
