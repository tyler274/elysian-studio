//! SVG 2D-to-3D extrude loader (`<rect>`, `<circle>`, `<ellipse>`, `<polygon>`,
//! `<polyline>`, and `<path d="...">` with ear-clipping triangulation and
//! watertight 3D prism extrusion).

use std::path::Path;

use elysian_geom::TriangleMesh;
use elysian_model::Model;
use glam::{Vec2, Vec3};
use quick_xml::events::{BytesStart, Event};
use quick_xml::Reader;

use crate::IoError;

/// Default extrusion thickness (mm) when importing an `.svg` via `load_model`.
pub const DEFAULT_SVG_EXTRUDE_MM: f32 = 2.0;

/// Load an `.svg` file and extrude its 2D shapes along `+Z` by `extrude_height_mm`.
pub fn load_svg(path: impl AsRef<Path>, extrude_height_mm: f32) -> Result<TriangleMesh, IoError> {
    let text = std::fs::read_to_string(path.as_ref())?;
    load_svg_str(&text, extrude_height_mm)
}

/// Parse SVG XML text and extrude its 2D shapes along `+Z` by `extrude_height_mm`.
pub fn load_svg_str(src: &str, extrude_height_mm: f32) -> Result<TriangleMesh, IoError> {
    let height = extrude_height_mm.clamp(0.1, 500.0);
    let loops = parse_svg_loops(src)?;
    if loops.is_empty() {
        return Err(IoError::Message(
            "SVG contains no extrudable shapes (rect/circle/ellipse/polygon/path)".into(),
        ));
    }

    // Flip SVG Y-down to 3D Y-up and normalize XY so min corner sits at (0, 0).
    let mut flipped: Vec<Vec<Vec2>> = loops
        .into_iter()
        .map(|pts| pts.into_iter().map(|p| Vec2::new(p.x, -p.y)).collect())
        .collect();

    let mut min_x = f32::INFINITY;
    let mut min_y = f32::INFINITY;
    for poly in &flipped {
        for p in poly {
            min_x = min_x.min(p.x);
            min_y = min_y.min(p.y);
        }
    }
    if min_x.is_finite() && min_y.is_finite() {
        let shift = Vec2::new(min_x, min_y);
        for poly in &mut flipped {
            for p in poly {
                *p -= shift;
            }
        }
    }

    let mut mesh = TriangleMesh::default();
    for poly in flipped {
        extrude_polygon(&mut mesh, &poly, height);
    }
    if mesh.indices.is_empty() {
        return Err(IoError::Message(
            "SVG shapes were degenerate and produced no triangles".into(),
        ));
    }
    Ok(mesh)
}

/// Load an `.svg` file into a [`Model`] using [`DEFAULT_SVG_EXTRUDE_MM`].
pub fn load_model_svg(path: impl AsRef<Path>) -> Result<Model, IoError> {
    let path = path.as_ref();
    let mesh = load_svg(path, DEFAULT_SVG_EXTRUDE_MM)?;
    let name = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("svg_extrude")
        .to_string();
    Ok(Model::from_mesh(name, mesh))
}

#[derive(Clone, Copy)]
struct Affine2 {
    // [a c e; b d f; 0 0 1]
    a: f32,
    b: f32,
    c: f32,
    d: f32,
    e: f32,
    f: f32,
}

impl Default for Affine2 {
    fn default() -> Self {
        Self {
            a: 1.0,
            b: 0.0,
            c: 0.0,
            d: 1.0,
            e: 0.0,
            f: 0.0,
        }
    }
}

impl Affine2 {
    fn mul(self, rhs: Self) -> Self {
        Self {
            a: self.a * rhs.a + self.c * rhs.b,
            b: self.b * rhs.a + self.d * rhs.b,
            c: self.a * rhs.c + self.c * rhs.d,
            d: self.b * rhs.c + self.d * rhs.d,
            e: self.a * rhs.e + self.c * rhs.f + self.e,
            f: self.b * rhs.e + self.d * rhs.f + self.f,
        }
    }

    fn apply(self, p: Vec2) -> Vec2 {
        Vec2::new(
            self.a * p.x + self.c * p.y + self.e,
            self.b * p.x + self.d * p.y + self.f,
        )
    }

    fn parse(s: &str) -> Self {
        let mut acc = Self::default();
        let mut rest = s.trim();
        while !rest.is_empty() {
            let Some(open) = rest.find('(') else {
                break;
            };
            let Some(close) = rest[open..].find(')') else {
                break;
            };
            let op = rest[..open].trim().trim_start_matches(',');
            let args_str = &rest[open + 1..open + close];
            let nums: Vec<f32> = args_str
                .split(|c: char| c == ',' || c.is_whitespace())
                .filter(|t| !t.is_empty())
                .filter_map(|t| t.parse::<f32>().ok())
                .collect();
            let xf = match op {
                "translate" => Self {
                    e: nums.first().copied().unwrap_or(0.0),
                    f: nums.get(1).copied().unwrap_or(0.0),
                    ..Self::default()
                },
                "scale" => {
                    let sx = nums.first().copied().unwrap_or(1.0);
                    let sy = nums.get(1).copied().unwrap_or(sx);
                    Self {
                        a: sx,
                        d: sy,
                        ..Self::default()
                    }
                }
                "rotate" => {
                    let deg = nums.first().copied().unwrap_or(0.0);
                    let rad = deg.to_radians();
                    let (sin, cos) = rad.sin_cos();
                    let r = Self {
                        a: cos,
                        b: sin,
                        c: -sin,
                        d: cos,
                        e: 0.0,
                        f: 0.0,
                    };
                    if nums.len() >= 3 {
                        let cx = nums[1];
                        let cy = nums[2];
                        let t1 = Self {
                            e: cx,
                            f: cy,
                            ..Self::default()
                        };
                        let t2 = Self {
                            e: -cx,
                            f: -cy,
                            ..Self::default()
                        };
                        t1.mul(r).mul(t2)
                    } else {
                        r
                    }
                }
                "matrix" if nums.len() >= 6 => Self {
                    a: nums[0],
                    b: nums[1],
                    c: nums[2],
                    d: nums[3],
                    e: nums[4],
                    f: nums[5],
                },
                _ => Self::default(),
            };
            acc = acc.mul(xf);
            rest = rest[open + close + 1..].trim();
        }
        acc
    }
}

fn parse_svg_loops(src: &str) -> Result<Vec<Vec<Vec2>>, IoError> {
    let mut reader = Reader::from_str(src);
    reader.config_mut().trim_text(true);
    let mut buf = Vec::new();
    let mut loops = Vec::new();
    let mut xf_stack = vec![Affine2::default()];

    loop {
        match reader.read_event_into(&mut buf)? {
            Event::Start(e) => {
                let parent = *xf_stack.last().unwrap_or(&Affine2::default());
                let local = attr_str(&e, b"transform")
                    .map(|s| Affine2::parse(&s))
                    .unwrap_or_default();
                let cur = parent.mul(local);
                collect_shape_element(&e, cur, &mut loops);
                xf_stack.push(cur);
            }
            Event::Empty(e) => {
                let parent = *xf_stack.last().unwrap_or(&Affine2::default());
                let local = attr_str(&e, b"transform")
                    .map(|s| Affine2::parse(&s))
                    .unwrap_or_default();
                let cur = parent.mul(local);
                collect_shape_element(&e, cur, &mut loops);
            }
            Event::End(_) => {
                if xf_stack.len() > 1 {
                    xf_stack.pop();
                }
            }
            Event::Eof => break,
            _ => {}
        }
        buf.clear();
    }
    Ok(loops)
}

fn collect_shape_element(e: &BytesStart<'_>, xf: Affine2, out: &mut Vec<Vec<Vec2>>) {
    let local = e.local_name();
    match local.as_ref() {
        b"rect" => {
            let x = attr_len(e, b"x").unwrap_or(0.0);
            let y = attr_len(e, b"y").unwrap_or(0.0);
            let w = attr_len(e, b"width").unwrap_or(0.0);
            let h = attr_len(e, b"height").unwrap_or(0.0);
            if w > 1e-4 && h > 1e-4 {
                let pts = vec![
                    Vec2::new(x, y),
                    Vec2::new(x + w, y),
                    Vec2::new(x + w, y + h),
                    Vec2::new(x, y + h),
                ];
                push_transformed(pts, xf, out);
            }
        }
        b"circle" => {
            let cx = attr_len(e, b"cx").unwrap_or(0.0);
            let cy = attr_len(e, b"cy").unwrap_or(0.0);
            let r = attr_len(e, b"r").unwrap_or(0.0);
            if r > 1e-4 {
                const SEGS: usize = 32;
                let pts: Vec<Vec2> = (0..SEGS)
                    .map(|i| {
                        let a = i as f32 / SEGS as f32 * std::f32::consts::TAU;
                        Vec2::new(cx + r * a.cos(), cy + r * a.sin())
                    })
                    .collect();
                push_transformed(pts, xf, out);
            }
        }
        b"ellipse" => {
            let cx = attr_len(e, b"cx").unwrap_or(0.0);
            let cy = attr_len(e, b"cy").unwrap_or(0.0);
            let rx = attr_len(e, b"rx").unwrap_or(0.0);
            let ry = attr_len(e, b"ry").unwrap_or(0.0);
            if rx > 1e-4 && ry > 1e-4 {
                const SEGS: usize = 32;
                let pts: Vec<Vec2> = (0..SEGS)
                    .map(|i| {
                        let a = i as f32 / SEGS as f32 * std::f32::consts::TAU;
                        Vec2::new(cx + rx * a.cos(), cy + ry * a.sin())
                    })
                    .collect();
                push_transformed(pts, xf, out);
            }
        }
        b"polygon" | b"polyline" => {
            if let Some(pts_str) = attr_str(e, b"points") {
                let nums: Vec<f32> = pts_str
                    .split(|c: char| c == ',' || c.is_whitespace())
                    .filter(|t| !t.is_empty())
                    .filter_map(|t| t.parse::<f32>().ok())
                    .collect();
                let pts: Vec<Vec2> = nums
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|&[x, y]| Vec2::new(x, y))
                    .collect();
                push_transformed(pts, xf, out);
            }
        }
        b"path" => {
            if let Some(d) = attr_str(e, b"d") {
                for subpath in parse_path_d(&d) {
                    push_transformed(subpath, xf, out);
                }
            }
        }
        _ => {}
    }
}

fn push_transformed(pts: Vec<Vec2>, xf: Affine2, out: &mut Vec<Vec<Vec2>>) {
    let cleaned = dedupe_loop(pts.into_iter().map(|p| xf.apply(p)).collect());
    if cleaned.len() >= 3 {
        out.push(cleaned);
    }
}

fn attr_str(e: &BytesStart<'_>, key: &[u8]) -> Option<String> {
    e.try_get_attribute(key)
        .ok()
        .flatten()
        .and_then(|a| String::from_utf8(a.value.into_owned()).ok())
}

fn attr_len(e: &BytesStart<'_>, key: &[u8]) -> Option<f32> {
    let raw = attr_str(e, key)?;
    let s = raw.trim();
    if let Some(v) = s.strip_suffix("mm") {
        v.trim().parse::<f32>().ok()
    } else if let Some(v) = s.strip_suffix("cm") {
        v.trim().parse::<f32>().ok().map(|n| n * 10.0)
    } else if let Some(v) = s.strip_suffix("in") {
        v.trim().parse::<f32>().ok().map(|n| n * 25.4)
    } else if let Some(v) = s.strip_suffix("px") {
        v.trim().parse::<f32>().ok()
    } else {
        s.parse::<f32>().ok()
    }
}

/// Tokenize & flatten an SVG `<path d="...">` into closed/open 2D point loops.
fn parse_path_d(d: &str) -> Vec<Vec<Vec2>> {
    let tokens = tokenize_path_d(d);
    let mut loops: Vec<Vec<Vec2>> = Vec::new();
    let mut cur_loop: Vec<Vec2> = Vec::new();
    let mut cur = Vec2::ZERO;
    let mut start = Vec2::ZERO;
    let mut last_ctrl: Option<Vec2> = None;
    let mut cmd: Option<char> = None;
    let mut i = 0;

    let read_f = |tokens: &[PathTok], idx: &mut usize| -> Option<f32> {
        match tokens.get(*idx) {
            Some(PathTok::Num(v)) => {
                *idx += 1;
                Some(*v)
            }
            _ => None,
        }
    };

    while i < tokens.len() {
        if let PathTok::Cmd(c) = tokens[i] {
            cmd = Some(c);
            i += 1;
            if c == 'Z' || c == 'z' {
                cur = start;
                if cur_loop.len() >= 3 {
                    loops.push(std::mem::take(&mut cur_loop));
                } else {
                    cur_loop.clear();
                }
                last_ctrl = None;
                continue;
            }
        }
        let Some(c) = cmd else {
            i += 1;
            continue;
        };
        match c {
            'M' | 'm' => {
                let (Some(x), Some(y)) = (read_f(&tokens, &mut i), read_f(&tokens, &mut i)) else {
                    break;
                };
                if cur_loop.len() >= 3 {
                    loops.push(std::mem::take(&mut cur_loop));
                } else {
                    cur_loop.clear();
                }
                cur = if c == 'm' {
                    cur + Vec2::new(x, y)
                } else {
                    Vec2::new(x, y)
                };
                start = cur;
                cur_loop.push(cur);
                last_ctrl = None;
                // Subsequent coordinate pairs after M/m are implicit L/l.
                cmd = Some(if c == 'm' { 'l' } else { 'L' });
            }
            'L' | 'l' => {
                let (Some(x), Some(y)) = (read_f(&tokens, &mut i), read_f(&tokens, &mut i)) else {
                    break;
                };
                cur = if c == 'l' {
                    cur + Vec2::new(x, y)
                } else {
                    Vec2::new(x, y)
                };
                cur_loop.push(cur);
                last_ctrl = None;
            }
            'H' | 'h' => {
                let Some(x) = read_f(&tokens, &mut i) else {
                    break;
                };
                cur.x = if c == 'h' { cur.x + x } else { x };
                cur_loop.push(cur);
                last_ctrl = None;
            }
            'V' | 'v' => {
                let Some(y) = read_f(&tokens, &mut i) else {
                    break;
                };
                cur.y = if c == 'v' { cur.y + y } else { y };
                cur_loop.push(cur);
                last_ctrl = None;
            }
            'C' | 'c' => {
                let (Some(x1), Some(y1), Some(x2), Some(y2), Some(x), Some(y)) = (
                    read_f(&tokens, &mut i),
                    read_f(&tokens, &mut i),
                    read_f(&tokens, &mut i),
                    read_f(&tokens, &mut i),
                    read_f(&tokens, &mut i),
                    read_f(&tokens, &mut i),
                ) else {
                    break;
                };
                let base = if c == 'c' { cur } else { Vec2::ZERO };
                let p1 = base + Vec2::new(x1, y1);
                let p2 = base + Vec2::new(x2, y2);
                let p3 = base + Vec2::new(x, y);
                sample_cubic(&mut cur_loop, cur, p1, p2, p3, 8);
                cur = p3;
                last_ctrl = Some(p2);
            }
            'S' | 's' => {
                let (Some(x2), Some(y2), Some(x), Some(y)) = (
                    read_f(&tokens, &mut i),
                    read_f(&tokens, &mut i),
                    read_f(&tokens, &mut i),
                    read_f(&tokens, &mut i),
                ) else {
                    break;
                };
                let base = if c == 's' { cur } else { Vec2::ZERO };
                let p1 = last_ctrl.map(|lc| cur * 2.0 - lc).unwrap_or(cur);
                let p2 = base + Vec2::new(x2, y2);
                let p3 = base + Vec2::new(x, y);
                sample_cubic(&mut cur_loop, cur, p1, p2, p3, 8);
                cur = p3;
                last_ctrl = Some(p2);
            }
            'Q' | 'q' => {
                let (Some(x1), Some(y1), Some(x), Some(y)) = (
                    read_f(&tokens, &mut i),
                    read_f(&tokens, &mut i),
                    read_f(&tokens, &mut i),
                    read_f(&tokens, &mut i),
                ) else {
                    break;
                };
                let base = if c == 'q' { cur } else { Vec2::ZERO };
                let p1 = base + Vec2::new(x1, y1);
                let p2 = base + Vec2::new(x, y);
                sample_quad(&mut cur_loop, cur, p1, p2, 8);
                cur = p2;
                last_ctrl = Some(p1);
            }
            'T' | 't' => {
                let (Some(x), Some(y)) = (read_f(&tokens, &mut i), read_f(&tokens, &mut i)) else {
                    break;
                };
                let base = if c == 't' { cur } else { Vec2::ZERO };
                let p1 = last_ctrl.map(|lc| cur * 2.0 - lc).unwrap_or(cur);
                let p2 = base + Vec2::new(x, y);
                sample_quad(&mut cur_loop, cur, p1, p2, 8);
                cur = p2;
                last_ctrl = Some(p1);
            }
            'A' | 'a' => {
                let (Some(rx), Some(ry), Some(_rot), Some(_large), Some(_sweep), Some(x), Some(y)) = (
                    read_f(&tokens, &mut i),
                    read_f(&tokens, &mut i),
                    read_f(&tokens, &mut i),
                    read_f(&tokens, &mut i),
                    read_f(&tokens, &mut i),
                    read_f(&tokens, &mut i),
                    read_f(&tokens, &mut i),
                ) else {
                    break;
                };
                let target = if c == 'a' {
                    cur + Vec2::new(x, y)
                } else {
                    Vec2::new(x, y)
                };
                let mid = (cur + target) * 0.5;
                let r = rx.abs().max(ry.abs());
                if r > 1e-4 {
                    let chord = target - cur;
                    let half = chord.length() * 0.5;
                    let sag = (r * r - half * half).max(0.0).sqrt();
                    let perp = Vec2::new(-chord.y, chord.x).normalize_or_zero();
                    let ctrl = mid + perp * (r - sag).min(half);
                    sample_quad(&mut cur_loop, cur, ctrl, target, 8);
                } else {
                    cur_loop.push(target);
                }
                cur = target;
                last_ctrl = None;
            }
            _ => {
                i += 1;
            }
        }
    }
    if cur_loop.len() >= 3 {
        loops.push(cur_loop);
    }
    loops
}

#[derive(Debug, Clone, Copy)]
enum PathTok {
    Cmd(char),
    Num(f32),
}

fn tokenize_path_d(d: &str) -> Vec<PathTok> {
    let mut out = Vec::new();
    let bytes = d.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_whitespace() || b == b',' {
            i += 1;
            continue;
        }
        if b.is_ascii_alphabetic() {
            out.push(PathTok::Cmd(b as char));
            i += 1;
            continue;
        }
        let start = i;
        if bytes[i] == b'+' || bytes[i] == b'-' {
            i += 1;
        }
        let mut saw_dot = false;
        while i < bytes.len() {
            let c = bytes[i];
            if c.is_ascii_digit() {
                i += 1;
            } else if c == b'.' && !saw_dot {
                saw_dot = true;
                i += 1;
            } else if c == b'e' || c == b'E' {
                i += 1;
                if i < bytes.len() && (bytes[i] == b'+' || bytes[i] == b'-') {
                    i += 1;
                }
            } else {
                break;
            }
        }
        if i > start {
            if let Ok(v) = d[start..i].parse::<f32>() {
                if v.is_finite() {
                    out.push(PathTok::Num(v));
                }
            }
        } else {
            i += 1;
        }
    }
    out
}

fn sample_cubic(out: &mut Vec<Vec2>, p0: Vec2, p1: Vec2, p2: Vec2, p3: Vec2, steps: usize) {
    for s in 1..=steps {
        let t = s as f32 / steps as f32;
        let u = 1.0 - t;
        let p =
            p0 * (u * u * u) + p1 * (3.0 * u * u * t) + p2 * (3.0 * u * t * t) + p3 * (t * t * t);
        out.push(p);
    }
}

fn sample_quad(out: &mut Vec<Vec2>, p0: Vec2, p1: Vec2, p2: Vec2, steps: usize) {
    for s in 1..=steps {
        let t = s as f32 / steps as f32;
        let u = 1.0 - t;
        let p = p0 * (u * u) + p1 * (2.0 * u * t) + p2 * (t * t);
        out.push(p);
    }
}

fn dedupe_loop(pts: Vec<Vec2>) -> Vec<Vec2> {
    let mut out: Vec<Vec2> = Vec::with_capacity(pts.len());
    for p in pts {
        if !p.x.is_finite() || !p.y.is_finite() {
            continue;
        }
        if out
            .last()
            .is_some_and(|prev| (*prev - p).length_squared() < 1e-8)
        {
            continue;
        }
        out.push(p);
    }
    if out.len() >= 2 && (out[0] - *out.last().unwrap()).length_squared() < 1e-8 {
        out.pop();
    }
    out
}

fn signed_area_2d(pts: &[Vec2]) -> f32 {
    let mut area = 0.0_f32;
    for i in 0..pts.len() {
        let a = pts[i];
        let b = pts[(i + 1) % pts.len()];
        area += a.x * b.y - b.x * a.y;
    }
    area * 0.5
}

fn extrude_polygon(mesh: &mut TriangleMesh, raw: &[Vec2], height: f32) {
    if raw.len() < 3 {
        return;
    }
    let area = signed_area_2d(raw);
    if area.abs() < 1e-6 {
        return;
    }
    // Ensure CCW winding for outward normals.
    let pts: Vec<Vec2> = if area > 0.0 {
        raw.to_vec()
    } else {
        raw.iter().copied().rev().collect()
    };

    let cap_tris = ear_clip_ccw(&pts);
    if cap_tris.is_empty() {
        return;
    }

    let n = pts.len() as u32;
    let base = mesh.vertices.len() as u32;
    // Bottom ring (z = 0): base..base+n
    for p in &pts {
        mesh.vertices.push(Vec3::new(p.x, p.y, 0.0));
    }
    // Top ring (z = height): base+n..base+2*n
    for p in &pts {
        mesh.vertices.push(Vec3::new(p.x, p.y, height));
    }
    // Top cap (+Z, CCW) and bottom cap (-Z, CW)
    for [a, b, c] in cap_tris {
        mesh.indices
            .push([base + n + a, base + n + b, base + n + c]);
        mesh.indices.push([base + a, base + c, base + b]);
    }
    // Side walls (outward CCW)
    for i in 0..n {
        let j = (i + 1) % n;
        let b0 = base + i;
        let b1 = base + j;
        let t0 = base + n + i;
        let t1 = base + n + j;
        mesh.indices.push([b0, b1, t1]);
        mesh.indices.push([b0, t1, t0]);
    }
}

/// Simple O(n²) ear-clipping triangulator for a CCW 2D polygon.
fn ear_clip_ccw(pts: &[Vec2]) -> Vec<[u32; 3]> {
    let mut idx: Vec<usize> = (0..pts.len()).collect();
    let mut tris = Vec::with_capacity(pts.len().saturating_sub(2));
    let mut guard = pts.len() * pts.len() + 16;

    while idx.len() > 3 && guard > 0 {
        guard -= 1;
        let m = idx.len();
        let mut clipped = false;
        for k in 0..m {
            let i_prev = idx[(k + m - 1) % m];
            let i_curr = idx[k];
            let i_next = idx[(k + 1) % m];
            let a = pts[i_prev];
            let b = pts[i_curr];
            let c = pts[i_next];
            if cross2(b - a, c - a) <= 1e-7 {
                continue;
            }
            let contains_other = idx.iter().any(|&other| {
                other != i_prev
                    && other != i_curr
                    && other != i_next
                    && point_in_tri(pts[other], a, b, c)
            });
            if !contains_other {
                tris.push([i_prev as u32, i_curr as u32, i_next as u32]);
                idx.remove(k);
                clipped = true;
                break;
            }
        }
        if !clipped {
            break;
        }
    }
    if idx.len() == 3 {
        tris.push([idx[0] as u32, idx[1] as u32, idx[2] as u32]);
    } else if tris.is_empty() && pts.len() >= 3 {
        // Fallback fan if polygon was mildly self-intersecting.
        for i in 1..pts.len() - 1 {
            tris.push([0, i as u32, (i + 1) as u32]);
        }
    }
    tris
}

fn cross2(a: Vec2, b: Vec2) -> f32 {
    a.x * b.y - a.y * b.x
}

fn point_in_tri(p: Vec2, a: Vec2, b: Vec2, c: Vec2) -> bool {
    let c1 = cross2(b - a, p - a);
    let c2 = cross2(c - b, p - b);
    let c3 = cross2(a - c, p - c);
    c1 >= -1e-6 && c2 >= -1e-6 && c3 >= -1e-6
}
