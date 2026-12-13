//! Wavefront `.obj` mesh loader (`v`, `f` with `v/vt/vn`, negative indices,
//! quad/n-gon fan triangulation, and multi-object `o`/`g` groups).

use std::path::Path;

use elysian_geom::TriangleMesh;
use elysian_model::{Model, ModelObject, PartPlate};
use glam::Vec3;

use crate::IoError;

/// Load a Wavefront `.obj` file into a single merged [`TriangleMesh`].
pub fn load_obj(path: impl AsRef<Path>) -> Result<TriangleMesh, IoError> {
    let text = std::fs::read_to_string(path.as_ref())?;
    load_obj_str(&text)
}

/// Parse Wavefront `.obj` text into a single [`TriangleMesh`].
pub fn load_obj_str(src: &str) -> Result<TriangleMesh, IoError> {
    let groups = parse_obj_groups(src, "object")?;
    let mut out = TriangleMesh::default();
    for (_, mesh) in groups {
        out.append(&mesh);
    }
    if out.indices.is_empty() {
        return Err(IoError::Message("OBJ file contains no triangles".into()));
    }
    Ok(out)
}

/// Load a Wavefront `.obj` file as a [`Model`], preserving named `o` object
/// groups when more than one group contains faces.
pub fn load_model_obj(path: impl AsRef<Path>) -> Result<Model, IoError> {
    let path = path.as_ref();
    let default_name = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("object");
    let text = std::fs::read_to_string(path)?;
    let groups = parse_obj_groups(&text, default_name)?;
    let objects: Vec<ModelObject> = groups
        .into_iter()
        .enumerate()
        .map(|(i, (name, mesh))| {
            let mut obj = ModelObject::new(name, mesh);
            obj.object_id = (i + 1) as u32;
            obj
        })
        .collect();
    if objects.is_empty() {
        return Err(IoError::Message("OBJ file contains no triangles".into()));
    }
    let n = objects.len();
    Ok(Model {
        objects,
        plates: vec![PartPlate {
            name: "Plate 1".into(),
            object_indices: (0..n).collect(),
            locked: false,
        }],
        settings: None,
    })
}

fn parse_obj_groups(src: &str, default_name: &str) -> Result<Vec<(String, TriangleMesh)>, IoError> {
    let mut all_verts: Vec<Vec3> = Vec::new();
    let mut groups: Vec<(String, Vec<[u32; 3]>)> = Vec::new();
    let mut cur_name = default_name.to_string();
    let mut cur_faces: Vec<[u32; 3]> = Vec::new();

    for raw_line in src.lines() {
        let line = raw_line.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        let mut parts = line.split_whitespace();
        let Some(tag) = parts.next() else {
            continue;
        };
        match tag {
            "v" => {
                let x = parts
                    .next()
                    .and_then(|s| s.parse::<f32>().ok())
                    .ok_or_else(|| IoError::Message("OBJ vertex missing x".into()))?;
                let y = parts
                    .next()
                    .and_then(|s| s.parse::<f32>().ok())
                    .ok_or_else(|| IoError::Message("OBJ vertex missing y".into()))?;
                let z = parts
                    .next()
                    .and_then(|s| s.parse::<f32>().ok())
                    .ok_or_else(|| IoError::Message("OBJ vertex missing z".into()))?;
                if x.is_finite() && y.is_finite() && z.is_finite() {
                    all_verts.push(Vec3::new(x, y, z));
                } else {
                    all_verts.push(Vec3::ZERO);
                }
            }
            "o" => {
                let next_name = parts.collect::<Vec<_>>().join(" ");
                if !cur_faces.is_empty() {
                    groups.push((cur_name, std::mem::take(&mut cur_faces)));
                }
                cur_name = if next_name.is_empty() {
                    default_name.to_string()
                } else {
                    next_name
                };
            }
            "f" => {
                let mut ring: Vec<u32> = Vec::new();
                for tok in parts {
                    let v_str = tok.split('/').next().unwrap_or("");
                    let Ok(idx) = v_str.parse::<i64>() else {
                        continue;
                    };
                    let resolved = if idx > 0 {
                        (idx - 1) as usize
                    } else if idx < 0 {
                        let abs = (-idx) as usize;
                        if abs <= all_verts.len() {
                            all_verts.len() - abs
                        } else {
                            continue;
                        }
                    } else {
                        continue;
                    };
                    if resolved < all_verts.len() {
                        ring.push(resolved as u32);
                    }
                }
                if ring.len() >= 3 {
                    let v0 = ring[0];
                    for w in ring[1..].windows(2) {
                        if v0 != w[0] && w[0] != w[1] && v0 != w[1] {
                            cur_faces.push([v0, w[0], w[1]]);
                        }
                    }
                }
            }
            _ => {}
        }
    }

    if !cur_faces.is_empty() {
        groups.push((cur_name, cur_faces));
    }

    // Compact vertices per group so each ModelObject owns only its used vertices.
    let mut out = Vec::with_capacity(groups.len());
    for (name, faces) in groups {
        if faces.is_empty() {
            continue;
        }
        let mut remap: Vec<Option<u32>> = vec![None; all_verts.len()];
        let mut verts = Vec::new();
        let mut indices = Vec::with_capacity(faces.len());
        for tri in faces {
            let mut mapped = [0u32; 3];
            for (k, &orig) in tri.iter().enumerate() {
                let slot = &mut remap[orig as usize];
                let idx = match *slot {
                    Some(existing) => existing,
                    None => {
                        let new_idx = verts.len() as u32;
                        verts.push(all_verts[orig as usize]);
                        *slot = Some(new_idx);
                        new_idx
                    }
                };
                mapped[k] = idx;
            }
            indices.push(mapped);
        }
        out.push((
            name,
            TriangleMesh {
                vertices: verts,
                indices,
            },
        ));
    }

    if out.is_empty() {
        return Err(IoError::Message("OBJ file contains no faces".into()));
    }
    Ok(out)
}
