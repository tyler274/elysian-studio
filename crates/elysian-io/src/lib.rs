#![forbid(unsafe_code)]

mod bbs;
mod obj;
mod svg;
mod threemf;

use std::collections::HashMap;
use std::fs::File;
use std::io::{BufWriter, Cursor};
use std::path::Path;

use elysian_geom::TriangleMesh;
use elysian_model::Model;
use glam::Vec3;
use stl_io::{IndexedMesh, Normal, Triangle, Vertex};
use thiserror::Error;

pub use elysian_model::{decode_bambu_paint_color, encode_bambu_paint_color};
pub use obj::{load_model_obj, load_obj, load_obj_str};
pub use svg::{load_model_svg, load_svg, load_svg_str, DEFAULT_SVG_EXTRUDE_MM};
pub use threemf::{
    load_3mf, load_3mf_bytes, load_3mf_bytes_with_progress, load_3mf_timed, load_3mf_with_progress,
    load_project_3mf, load_project_3mf_bytes, load_project_3mf_with_progress, read_3mf_thumbnail,
    read_3mf_thumbnail_bytes, write_3mf, write_3mf_bytes, write_model_3mf, write_model_3mf_bytes,
    write_model_3mf_bytes_with_thumbnail, write_project_3mf, write_project_3mf_bytes, LoadStage,
    LoadTimings, LoadedProject3mf, ProjectFilamentSlot, ProjectMeta3mf,
};

#[derive(Debug, Error)]
pub enum IoError {
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("zip: {0}")]
    Zip(#[from] zip::result::ZipError),
    #[error("xml: {0}")]
    Xml(#[from] quick_xml::Error),
    #[error("{0}")]
    Message(String),
}

pub fn load_stl(path: impl AsRef<Path>) -> Result<TriangleMesh, IoError> {
    let bytes = std::fs::read(path)?;
    load_stl_bytes(&bytes)
}

/// Parse binary or ASCII STL bytes, tolerating CRLF line endings, trailing tokens
/// on `endloop`/`endfacet`/`endsolid`, and nonstandard/infinite facet normals.
pub fn load_stl_bytes(bytes: &[u8]) -> Result<TriangleMesh, IoError> {
    if bytes.is_empty() {
        return Err(IoError::Message("empty STL file".into()));
    }
    // Check if the payload is an exact-size binary STL (80-byte header + u32 count + 50*count).
    let is_exact_binary = if bytes.len() >= 84 {
        let count = u32::from_le_bytes([bytes[80], bytes[81], bytes[82], bytes[83]]) as usize;
        84usize
            .checked_add(count.saturating_mul(50))
            .is_some_and(|expected| expected == bytes.len() && count > 0)
    } else {
        false
    };

    if is_exact_binary {
        if let Ok(mesh) = read_stl_via_crate(bytes) {
            return Ok(mesh);
        }
    }

    // Try standard `stl_io` first (handles standard ASCII and binary).
    if let Ok(mesh) = read_stl_via_crate(bytes) {
        if !mesh.indices.is_empty() {
            return Ok(mesh);
        }
    }

    // Fall back to lenient ASCII STL parser for CRLF, trailing tokens, and `inf`/invalid normals.
    parse_ascii_stl_lenient(bytes)
}

fn read_stl_via_crate(bytes: &[u8]) -> Result<TriangleMesh, IoError> {
    let mut cursor = Cursor::new(bytes);
    let indexed: IndexedMesh = stl_io::read_stl(&mut cursor)?;
    let vertices = indexed
        .vertices
        .iter()
        .map(|v| Vec3::new(v[0], v[1], v[2]))
        .collect();
    let indices = indexed
        .faces
        .iter()
        .map(|f| {
            [
                f.vertices[0] as u32,
                f.vertices[1] as u32,
                f.vertices[2] as u32,
            ]
        })
        .collect();
    Ok(TriangleMesh { vertices, indices })
}

fn parse_ascii_stl_lenient(bytes: &[u8]) -> Result<TriangleMesh, IoError> {
    let text = std::str::from_utf8(bytes).map_err(|_| {
        IoError::Message("invalid STL: neither valid binary nor UTF-8 ASCII".into())
    })?;
    let trimmed = text.trim_start_matches('\u{feff}').trim_start();
    if !trimmed
        .get(..5)
        .is_some_and(|p| p.eq_ignore_ascii_case("solid"))
    {
        return Err(IoError::Message(
            "invalid STL: ASCII STL must begin with `solid`".into(),
        ));
    }

    let mut vertices: Vec<Vec3> = Vec::new();
    let mut indices: Vec<[u32; 3]> = Vec::new();
    let mut vert_map: HashMap<[u32; 3], u32> = HashMap::new();
    let mut loop_verts: Vec<u32> = Vec::with_capacity(3);

    for raw_line in trimmed.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        let mut parts = line.split_whitespace();
        let Some(kw) = parts.next() else {
            continue;
        };
        if kw.eq_ignore_ascii_case("vertex") {
            let (Some(xs), Some(ys), Some(zs)) = (parts.next(), parts.next(), parts.next()) else {
                return Err(IoError::Message(format!(
                    "invalid STL vertex line: `{line}`"
                )));
            };
            let x: f32 = xs
                .parse()
                .map_err(|_| IoError::Message(format!("invalid STL vertex x: `{xs}`")))?;
            let y: f32 = ys
                .parse()
                .map_err(|_| IoError::Message(format!("invalid STL vertex y: `{ys}`")))?;
            let z: f32 = zs
                .parse()
                .map_err(|_| IoError::Message(format!("invalid STL vertex z: `{zs}`")))?;
            if !x.is_finite() || !y.is_finite() || !z.is_finite() {
                return Err(IoError::Message(format!(
                    "non-finite STL vertex coordinate in `{line}`"
                )));
            }
            // Canonicalize -0.0 to 0.0 for deterministic vertex deduplication.
            let cx = if x == 0.0 { 0.0 } else { x };
            let cy = if y == 0.0 { 0.0 } else { y };
            let cz = if z == 0.0 { 0.0 } else { z };
            let key = [cx.to_bits(), cy.to_bits(), cz.to_bits()];
            let idx = *vert_map.entry(key).or_insert_with(|| {
                let id = vertices.len() as u32;
                vertices.push(Vec3::new(cx, cy, cz));
                id
            });
            loop_verts.push(idx);
            if loop_verts.len() == 3 {
                indices.push([loop_verts[0], loop_verts[1], loop_verts[2]]);
                loop_verts.clear();
            }
        } else if kw.eq_ignore_ascii_case("outer") || kw.eq_ignore_ascii_case("endloop") {
            loop_verts.clear();
        }
        // `facet normal ...`, `endfacet ...`, `solid ...`, `endsolid ...` are intentionally
        // lenient so trailing tokens and invalid/infinite facet normals never fail load.
    }

    if indices.is_empty() {
        return Err(IoError::Message(
            "invalid STL: no triangles found in ASCII STL".into(),
        ));
    }
    Ok(TriangleMesh { vertices, indices })
}

pub fn load_model_stl(path: impl AsRef<Path>) -> Result<Model, IoError> {
    let path = path.as_ref();
    let mesh = load_stl(path)?;
    let name = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("object")
        .to_string();
    Ok(Model::from_mesh(name, mesh))
}

/// Load STL or 3MF by file extension.
///
/// Multi-plate Bambu 3MF uses the first plate (`Metadata/model_settings.config`).
pub fn load_mesh(path: impl AsRef<Path>) -> Result<TriangleMesh, IoError> {
    load_model(path)?
        .mesh_for_plate(0)
        .ok_or_else(|| IoError::Message("file contains no triangles".into()))
}

pub fn load_model(path: impl AsRef<Path>) -> Result<Model, IoError> {
    load_model_with_progress(path, |_| {})
}

/// Same as [`load_model`], with stage callbacks for a progress UI.
pub fn load_model_with_progress(
    path: impl AsRef<Path>,
    mut progress: impl FnMut(LoadStage),
) -> Result<Model, IoError> {
    let path = path.as_ref();
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "3mf" => load_3mf_with_progress(path, progress).map(|(model, _)| model),
        "stl" | "" => {
            progress(LoadStage::OpenArchive);
            let model = load_model_stl(path)?;
            progress(LoadStage::Flatten);
            Ok(model)
        }
        "obj" => {
            progress(LoadStage::OpenArchive);
            let model = load_model_obj(path)?;
            progress(LoadStage::Flatten);
            Ok(model)
        }
        "svg" => {
            progress(LoadStage::OpenArchive);
            let model = load_model_svg(path)?;
            progress(LoadStage::Flatten);
            Ok(model)
        }
        "step" | "stp" => Err(IoError::Message(format!(
            "unsupported mesh format '.{ext}' — STEP CAD import is not available yet (supported: stl|3mf|obj|svg)"
        ))),
        other => Err(IoError::Message(format!(
            "unsupported mesh format '.{other}' (supported: stl|3mf|obj|svg)"
        ))),
    }
}

pub fn write_stl(path: impl AsRef<Path>, mesh: &TriangleMesh) -> Result<(), IoError> {
    let mut triangles = Vec::with_capacity(mesh.indices.len());
    for idx in &mesh.indices {
        let a = mesh.vertices[idx[0] as usize];
        let b = mesh.vertices[idx[1] as usize];
        let c = mesh.vertices[idx[2] as usize];
        let n = (b - a).cross(c - a).normalize_or_zero();
        triangles.push(Triangle {
            normal: Normal::new([n.x, n.y, n.z]),
            vertices: [
                Vertex::new([a.x, a.y, a.z]),
                Vertex::new([b.x, b.y, b.z]),
                Vertex::new([c.x, c.y, c.z]),
            ],
        });
    }
    let mut writer = BufWriter::new(File::create(path)?);
    stl_io::write_stl(&mut writer, triangles.iter())?;
    Ok(())
}
