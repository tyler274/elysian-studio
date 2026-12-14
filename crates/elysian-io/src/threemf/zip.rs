//! 3MF zip package layout (`[Content_Types]`, `_rels`, `3D/3dmodel.model`).

use std::io::{BufReader, Cursor, Read, Seek, Write};
use std::path::Path;
use std::time::Instant;

use rayon::prelude::*;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

use super::parse::{model_from_parsed, parse_xml_bytes, parse_xml_reader, ParsedModel};
use super::xml::normalize_model_path;
use super::{LoadedProject3mf, ProjectFilamentSlot, ProjectMeta3mf};
use crate::IoError;
use elysian_model::Model;
use std::collections::BTreeMap;

pub(crate) const MODEL_PATH: &str = "3D/3dmodel.model";
pub(crate) const MODEL_SETTINGS_PATH: &str = "Metadata/model_settings.config";
pub(crate) const PROJECT_SETTINGS_PATH: &str = "Metadata/project_settings.config";
pub(crate) const LAYER_HEIGHTS_PROFILE_PATH: &str = "Metadata/layer_heights_profile.txt";
const LEGACY_LAYER_HEIGHTS_PROFILE_PATH: &str = "Metadata/Slic3r_PE_layer_heights_profile.txt";
#[allow(dead_code)]
pub(crate) const SLICE_INFO_PATH: &str = "Metadata/slice_info.config";
const RELS_PATH: &str = "_rels/.rels";
const THUMBNAIL_CANDIDATES: &[&str] = &[
    "Metadata/plate_1.png",
    "Metadata/bbl_thumbnail.png",
    "Auxiliaries/.thumbnails/thumbnail_middle.png",
    "Auxiliaries/.thumbnails/thumbnail_small.png",
    "Auxiliaries/.thumbnails/thumbnail_3mf.png",
];

const CONTENT_TYPES: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
  <Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
  <Default Extension="model" ContentType="application/vnd.ms-package.3dmanufacturing-3dmodel+xml"/>
  <Default Extension="config" ContentType="application/xml"/>
  <Default Extension="txt" ContentType="text/plain"/>
  <Default Extension="gcode" ContentType="text/plain"/>
  <Default Extension="md5" ContentType="text/plain"/>
  <Default Extension="png" ContentType="image/png"/>
</Types>
"#;

const RELS: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Target="/3D/3dmodel.model" Id="rel-1" Type="http://schemas.microsoft.com/3dmanufacturing/2013/01/3dmodel"/>
</Relationships>
"#;

pub struct LoadTimings {
    pub open_ms: u128,
    pub inflate_ms: u128,
    pub parse_ms: u128,
    pub flatten_ms: u128,
    pub settings_ms: u128,
    pub triangles: usize,
    pub extra_models: usize,
}

/// Named 3MF open stages for a progress bar (parse is the long Belle path).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoadStage {
    OpenArchive,
    ParseRoot,
    ParseObjects { done: usize, total: usize },
    Flatten,
    Settings,
}

impl LoadStage {
    pub fn label(&self) -> String {
        match self {
            Self::OpenArchive => "Opening archive…".into(),
            Self::ParseRoot => "Parsing 3D model…".into(),
            Self::ParseObjects { done, total } => {
                if *total == 0 {
                    "Parsing object meshes…".into()
                } else {
                    format!("Parsing object meshes ({done}/{total})…")
                }
            }
            Self::Flatten => "Flattening meshes…".into(),
            Self::Settings => "Applying project settings…".into(),
        }
    }

    pub fn fraction(&self) -> f32 {
        match self {
            Self::OpenArchive => 0.04,
            Self::ParseRoot => 0.10,
            Self::ParseObjects { done, total } => 0.12 + 0.40 * ratio(*done, *total),
            Self::Flatten => 0.54,
            Self::Settings => 0.58,
        }
    }
}

fn ratio(done: usize, total: usize) -> f32 {
    if total == 0 {
        1.0
    } else {
        (done as f32 / total as f32).clamp(0.0, 1.0)
    }
}

impl LoadTimings {
    pub fn total_ms(&self) -> u128 {
        self.open_ms + self.inflate_ms + self.parse_ms + self.flatten_ms + self.settings_ms
    }
}

pub(super) fn load_package_seek_progress<R, F>(
    reader: R,
    open_ms: u128,
    progress: F,
) -> Result<(Model, LoadTimings), IoError>
where
    R: Read + Seek,
    F: FnMut(LoadStage),
{
    let (loaded, timings) = load_project_package_seek_progress(reader, open_ms, progress)?;
    Ok((loaded.model, timings))
}

pub(super) fn load_project_package_seek_progress<R, F>(
    reader: R,
    open_ms: u128,
    mut progress: F,
) -> Result<(LoadedProject3mf, LoadTimings), IoError>
where
    R: Read + Seek,
    F: FnMut(LoadStage),
{
    let t_open = Instant::now();
    let mut zip = ZipArchive::new(reader)?;
    let open_ms = open_ms + t_open.elapsed().as_millis();
    let entries = zip_entries(&zip);
    let original = root_model_name(&entries)?;
    let extra_names: Vec<(String, String)> = entries
        .iter()
        .filter(|(orig, norm)| {
            orig != &original && {
                let lower = norm.to_ascii_lowercase();
                lower.ends_with(".model") && !lower.contains("_rels")
            }
        })
        .cloned()
        .collect();

    progress(LoadStage::ParseRoot);
    let t_root = Instant::now();
    let root = {
        let file = zip.by_name(&original)?;
        parse_xml_reader(BufReader::new(file))?
    };
    let mut parse_ms = t_root.elapsed().as_millis();
    let mut inflate_ms = 0u128;

    let extra_total = extra_names.len();
    let extras = if extra_names.len() >= 2 {
        progress(LoadStage::ParseObjects {
            done: 0,
            total: extra_total,
        });
        let t_inf = Instant::now();
        let blobs: Result<Vec<(String, Vec<u8>)>, IoError> = extra_names
            .iter()
            .map(|(orig, norm)| Ok((norm.clone(), zip_entry_bytes(&mut zip, orig)?)))
            .collect();
        let blobs = blobs?;
        inflate_ms = t_inf.elapsed().as_millis();
        let t_parse = Instant::now();
        let parsed: Result<Vec<(String, ParsedModel)>, IoError> = blobs
            .par_iter()
            .map(|(path, bytes)| Ok((path.clone(), parse_xml_bytes(bytes)?)))
            .collect();
        parse_ms += t_parse.elapsed().as_millis();
        progress(LoadStage::ParseObjects {
            done: extra_total,
            total: extra_total,
        });
        parsed?
    } else {
        let mut out = Vec::new();
        for (i, (orig, norm)) in extra_names.iter().enumerate() {
            progress(LoadStage::ParseObjects {
                done: i,
                total: extra_total,
            });
            let t = Instant::now();
            let file = zip.by_name(orig)?;
            let parsed = parse_xml_reader(BufReader::new(file))?;
            parse_ms += t.elapsed().as_millis();
            out.push((norm.clone(), parsed));
        }
        if extra_total > 0 {
            progress(LoadStage::ParseObjects {
                done: extra_total,
                total: extra_total,
            });
        }
        out
    };

    let settings_xml = zip_optional(&mut zip, &entries, MODEL_SETTINGS_PATH)?;
    let project_json = zip_optional(&mut zip, &entries, PROJECT_SETTINGS_PATH)?;
    let layer_heights_txt = match zip_optional(&mut zip, &entries, LAYER_HEIGHTS_PROFILE_PATH)? {
        Some(txt) => Some(txt),
        None => zip_optional(&mut zip, &entries, LEGACY_LAYER_HEIGHTS_PROFILE_PATH)?,
    };
    let thumbnail_png = read_thumbnail_from_archive(&mut zip, &entries)?;
    let extra_n = extras.len();

    progress(LoadStage::Flatten);
    let t_flat = Instant::now();
    let (mut model, raw_meta) = model_from_parsed(root, extras)?;
    let flatten_ms = t_flat.elapsed().as_millis();

    progress(LoadStage::Settings);
    let t_set = Instant::now();
    if let Some(settings_xml) = settings_xml {
        crate::bbs::apply(&mut model, &settings_xml)?;
    }
    if let Some(ref txt) = layer_heights_txt {
        apply_layer_heights_profile_txt(&mut model, txt);
    }
    if let Some(ref project_json) = project_json {
        model.settings = Some(
            elysian_config::settings_from_json(project_json)
                .map_err(|err| IoError::Message(err.to_string()))?,
        );
    }
    let meta = project_meta_from_map(&raw_meta);
    let mut filament_slots = filament_slots_from_map(&raw_meta);
    if filament_slots.is_empty() {
        if let Some(ref json) = project_json {
            filament_slots = fallback_filament_slots_from_project_json(json);
        }
    }
    let settings_ms = t_set.elapsed().as_millis();
    let triangles = model
        .objects
        .iter()
        .map(|o| {
            o.volumes
                .iter()
                .map(|v| v.mesh.indices.len())
                .sum::<usize>()
        })
        .sum();
    Ok((
        LoadedProject3mf {
            model,
            meta,
            filament_slots,
            thumbnail_png,
        },
        LoadTimings {
            open_ms,
            inflate_ms,
            parse_ms,
            flatten_ms,
            settings_ms,
            triangles,
            extra_models: extra_n,
        },
    ))
}

fn read_thumbnail_from_archive<R: Read + Seek>(
    zip: &mut ZipArchive<R>,
    entries: &[(String, String)],
) -> Result<Option<Vec<u8>>, IoError> {
    if let Some(rels) = zip_optional(zip, entries, RELS_PATH)? {
        if let Some(target) = thumbnail_from_rels(&rels) {
            let want = normalize_model_path(&target);
            if let Some(orig) = entries
                .iter()
                .find(|(_, n)| n.eq_ignore_ascii_case(&want))
                .map(|(o, _)| o.clone())
            {
                return Ok(Some(zip_entry_bytes(zip, &orig)?));
            }
        }
    }
    for cand in THUMBNAIL_CANDIDATES {
        if let Some(orig) = entries
            .iter()
            .find(|(_, n)| n.eq_ignore_ascii_case(cand))
            .map(|(o, _)| o.clone())
        {
            return Ok(Some(zip_entry_bytes(zip, &orig)?));
        }
    }
    Ok(None)
}

fn project_meta_from_map(map: &BTreeMap<String, String>) -> ProjectMeta3mf {
    let get = |keys: &[&str]| -> String {
        for key in keys {
            if let Some(v) = map.get(*key) {
                if !v.is_empty() {
                    return v.clone();
                }
            }
        }
        String::new()
    };
    ProjectMeta3mf {
        title: get(&["Title", "title"]),
        author: get(&["Designer", "Author", "author", "designer"]),
        description: get(&["Description", "description"]),
        license: get(&["License", "license"]),
        notes: get(&["Notes", "notes", "ProfileDescription"]),
    }
}

fn filament_slots_from_map(map: &BTreeMap<String, String>) -> Vec<ProjectFilamentSlot> {
    let count: usize = map
        .get("ElysianFilamentCount")
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let mut out = Vec::with_capacity(count);
    for k in 1..=count {
        let id = map
            .get(&format!("ElysianFilament_{k}_Id"))
            .and_then(|s| s.parse::<u8>().ok())
            .unwrap_or(k as u8);
        let name = map
            .get(&format!("ElysianFilament_{k}_Name"))
            .cloned()
            .unwrap_or_else(|| format!("Filament {k}"));
        let material = map
            .get(&format!("ElysianFilament_{k}_Material"))
            .cloned()
            .unwrap_or_else(|| "PLA".into());
        let color = map
            .get(&format!("ElysianFilament_{k}_Color"))
            .cloned()
            .unwrap_or_else(|| "#FF6A13".into());
        let ams_unit = map
            .get(&format!("ElysianFilament_{k}_AmsUnit"))
            .and_then(|s| s.parse::<u8>().ok());
        let ams_slot = map
            .get(&format!("ElysianFilament_{k}_AmsSlot"))
            .and_then(|s| s.parse::<u8>().ok());
        let nozzle_temp_c = map
            .get(&format!("ElysianFilament_{k}_NozzleTemp"))
            .and_then(|s| s.parse::<f64>().ok());
        let bed_temp_c = map
            .get(&format!("ElysianFilament_{k}_BedTemp"))
            .and_then(|s| s.parse::<f64>().ok());
        let flow_ratio = map
            .get(&format!("ElysianFilament_{k}_FlowRatio"))
            .and_then(|s| s.parse::<f64>().ok());
        out.push(ProjectFilamentSlot {
            id,
            name,
            material,
            color,
            ams_unit,
            ams_slot,
            nozzle_temp_c,
            bed_temp_c,
            flow_ratio,
        });
    }
    out
}

/// Lightweight extractor for Bambu `project_settings.config` string arrays
/// (`filament_colour`, `filament_settings_id`, `filament_type`) so stock Bambu
/// 3MF files populate `filament_slots` automatically.
fn fallback_filament_slots_from_project_json(json: &str) -> Vec<ProjectFilamentSlot> {
    let colors = extract_json_string_array(json, "filament_colour");
    let names = extract_json_string_array(json, "filament_settings_id");
    let types = extract_json_string_array(json, "filament_type");
    let n = colors.len().max(names.len()).max(types.len());
    if n == 0 {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        let color = colors
            .get(i)
            .filter(|s| !s.is_empty())
            .cloned()
            .unwrap_or_else(|| "#FF6A13".into());
        let material = types
            .get(i)
            .filter(|s| !s.is_empty())
            .cloned()
            .unwrap_or_else(|| "PLA".into());
        let name = names
            .get(i)
            .filter(|s| !s.is_empty())
            .cloned()
            .unwrap_or_else(|| format!("{material} {}", i + 1));
        out.push(ProjectFilamentSlot {
            id: (i + 1) as u8,
            name,
            material,
            color,
            ams_unit: None,
            ams_slot: None,
            nozzle_temp_c: None,
            bed_temp_c: None,
            flow_ratio: None,
        });
    }
    out
}

fn extract_json_string_array(json: &str, key: &str) -> Vec<String> {
    let needle = format!("\"{key}\"");
    let Some(pos) = json.find(&needle) else {
        return Vec::new();
    };
    let rest = &json[pos + needle.len()..];
    let Some(colon) = rest.find(':') else {
        return Vec::new();
    };
    let rest = rest[colon + 1..].trim_start();
    if !rest.starts_with('[') {
        return Vec::new();
    }
    let mut out = Vec::new();
    let bytes = rest.as_bytes();
    let mut i = 1;
    while i < bytes.len() {
        match bytes[i] {
            b']' => break,
            b'"' => {
                i += 1;
                let mut s = String::new();
                while i < bytes.len() {
                    if bytes[i] == b'\\' && i + 1 < bytes.len() {
                        s.push(bytes[i + 1] as char);
                        i += 2;
                    } else if bytes[i] == b'"' {
                        i += 1;
                        break;
                    } else {
                        s.push(bytes[i] as char);
                        i += 1;
                    }
                }
                out.push(s);
            }
            _ => i += 1,
        }
    }
    out
}

/// PNG bytes for a Home/recents preview. Geometry is not inflated.
pub fn read_3mf_thumbnail(path: impl AsRef<Path>) -> Result<Option<Vec<u8>>, IoError> {
    let file = std::fs::File::open(path.as_ref())?;
    read_3mf_thumbnail_seek(file)
}

pub fn read_3mf_thumbnail_bytes(bytes: &[u8]) -> Result<Option<Vec<u8>>, IoError> {
    read_3mf_thumbnail_seek(Cursor::new(bytes))
}

fn read_3mf_thumbnail_seek<R: Read + Seek>(reader: R) -> Result<Option<Vec<u8>>, IoError> {
    let mut zip = ZipArchive::new(reader)?;
    let entries = zip_entries(&zip);
    if let Some(rels) = zip_optional(&mut zip, &entries, RELS_PATH)? {
        if let Some(target) = thumbnail_from_rels(&rels) {
            let want = normalize_model_path(&target);
            if let Some(orig) = entries
                .iter()
                .find(|(_, n)| n.eq_ignore_ascii_case(&want))
                .map(|(o, _)| o.clone())
            {
                return Ok(Some(zip_entry_bytes(&mut zip, &orig)?));
            }
        }
    }
    for cand in THUMBNAIL_CANDIDATES {
        if let Some(orig) = entries
            .iter()
            .find(|(_, n)| n.eq_ignore_ascii_case(cand))
            .map(|(o, _)| o.clone())
        {
            return Ok(Some(zip_entry_bytes(&mut zip, &orig)?));
        }
    }
    Ok(None)
}

fn thumbnail_from_rels(rels: &str) -> Option<String> {
    for chunk in rels.split('<') {
        let lower = chunk.to_ascii_lowercase();
        if !lower.contains("relationship") {
            continue;
        }
        let png = lower.contains(".png")
            || lower.contains("thumbnail")
            || lower.contains("metadata/plate_");
        if !png {
            continue;
        }
        let target = attr_quoted(chunk, "Target").or_else(|| attr_quoted(chunk, "target"))?;
        if target.to_ascii_lowercase().ends_with(".png") {
            return Some(target);
        }
    }
    None
}

fn attr_quoted(src: &str, key: &str) -> Option<String> {
    let needle = format!("{key}=\"");
    let i = src.find(&needle)?;
    let rest = &src[i + needle.len()..];
    let end = rest.find('"')?;
    Some(rest[..end].to_string())
}

/// Parse canonical Bambu Studio `Metadata/layer_heights_profile.txt`
/// (or legacy PrusaSlicer `Metadata/Slic3r_PE_layer_heights_profile.txt`)
/// and attach each profile onto `model.objects[object_id - 1]`.
///
/// Format (C++ `bbs_3mf.cpp::_extract_layer_heights_profile_config_from_archive`):
/// `object_id=<1-based-index>|<z0>;<h0>;<z1>;<h1>;...`
pub(super) fn apply_layer_heights_profile_txt(model: &mut Model, txt: &str) {
    for raw_line in txt.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        let Some((id_part, data_part)) = line.split_once('|') else {
            continue;
        };
        let Some((_, id_str)) = id_part.split_once('=') else {
            continue;
        };
        let Ok(object_id) = id_str.trim().parse::<usize>() else {
            continue;
        };
        if object_id == 0 {
            continue;
        }
        let Some(obj) = model.objects.get_mut(object_id - 1) else {
            continue;
        };
        let vals: Vec<f64> = data_part
            .split(';')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .filter_map(|s| s.parse::<f64>().ok())
            .collect();
        if vals.len() < 2 || !vals.len().is_multiple_of(2) {
            continue;
        }
        let mut knots = Vec::with_capacity(vals.len() / 2);
        for &[z_mm, height_mm] in vals.as_chunks::<2>().0 {
            if z_mm.is_finite() && height_mm.is_finite() && height_mm > 0.0 {
                knots.push(elysian_model::LayerHeightKnot { z_mm, height_mm });
            }
        }
        if !knots.is_empty() {
            let profile = elysian_model::LayerHeightProfile::from_knots(knots, 0.5, 2.0);
            obj.set_layer_height_profile(Some(&profile));
        }
    }
}

/// Format all object variable layer height profiles into canonical Bambu Studio
/// `Metadata/layer_heights_profile.txt` content (`None` if no object has a profile).
pub(super) fn format_layer_heights_profile_txt(model: &Model) -> Option<String> {
    let mut out = String::new();
    for (idx, obj) in model.objects.iter().enumerate() {
        let Some(profile) = obj.layer_height_profile() else {
            continue;
        };
        if profile.is_empty() {
            continue;
        }
        out.push_str(&format!("object_id={}|", idx + 1));
        for (ki, knot) in profile.knots.iter().enumerate() {
            if ki > 0 {
                out.push(';');
            }
            out.push_str(&format!("{:.6};{:.6}", knot.z_mm, knot.height_mm));
        }
        out.push('\n');
    }
    (!out.is_empty()).then_some(out)
}

pub(super) fn write_package_with_thumbnail(
    model_xml: &str,
    settings_xml: &str,
    project_json: Option<&str>,
    layer_heights_txt: Option<&str>,
    thumbnail_png: Option<&[u8]>,
) -> Result<Vec<u8>, IoError> {
    let mut cursor = Cursor::new(Vec::new());
    {
        let mut zip = ZipWriter::new(&mut cursor);
        let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        zip.start_file("[Content_Types].xml", opts)?;
        zip.write_all(CONTENT_TYPES.as_bytes())?;
        let rels = if thumbnail_png.is_some() {
            r#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Target="/3D/3dmodel.model" Id="rel-1" Type="http://schemas.microsoft.com/3dmanufacturing/2013/01/3dmodel"/>
  <Relationship Target="/Metadata/plate_1.png" Id="rel-2" Type="http://schemas.openxmlformats.org/package/2006/relationships/metadata/thumbnail"/>
</Relationships>
"#
        } else {
            RELS
        };
        zip.start_file(RELS_PATH, opts)?;
        zip.write_all(rels.as_bytes())?;
        zip.start_file(MODEL_PATH, opts)?;
        zip.write_all(model_xml.as_bytes())?;
        zip.start_file(MODEL_SETTINGS_PATH, opts)?;
        zip.write_all(settings_xml.as_bytes())?;
        if let Some(json) = project_json {
            zip.start_file(PROJECT_SETTINGS_PATH, opts)?;
            zip.write_all(json.as_bytes())?;
        }
        if let Some(txt) = layer_heights_txt {
            zip.start_file(LAYER_HEIGHTS_PROFILE_PATH, opts)?;
            zip.write_all(txt.as_bytes())?;
        }
        if let Some(png) = thumbnail_png {
            zip.start_file("Metadata/plate_1.png", opts)?;
            zip.write_all(png)?;
        }
        zip.finish()?;
    }
    Ok(cursor.into_inner())
}

/// Write a full Bambu-compatible sliced `.gcode.3mf` archive containing model XML,
/// `Metadata/model_settings.config`, `Metadata/project_settings.config`,
/// `Metadata/slice_info.config`, and per-plate `Metadata/plate_N.gcode`,
/// `Metadata/plate_N.gcode.md5`, and optional `Metadata/plate_N.png`.
#[allow(dead_code)]
pub(super) fn write_sliced_package(
    model_xml: Option<&str>,
    settings_xml: Option<&str>,
    project_json: Option<&str>,
    slice_info_xml: &str,
    plates: &[crate::bbs::SlicedPlateInfo],
) -> Result<Vec<u8>, IoError> {
    let mut cursor = Cursor::new(Vec::new());
    {
        let mut zip = ZipWriter::new(&mut cursor);
        let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        zip.start_file("[Content_Types].xml", opts)?;
        zip.write_all(CONTENT_TYPES.as_bytes())?;

        let first_thumb = plates
            .iter()
            .find(|p| p.thumbnail_png.is_some())
            .map(|p| p.plate_index.max(1));
        let mut rels = String::from(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
             <Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\">\n",
        );
        if model_xml.is_some() {
            rels.push_str(
                "  <Relationship Target=\"/3D/3dmodel.model\" Id=\"rel-1\" Type=\"http://schemas.microsoft.com/3dmanufacturing/2013/01/3dmodel\"/>\n",
            );
        } else if let Some(first) = plates.first() {
            let idx = first.plate_index.max(1);
            rels.push_str(&format!(
                "  <Relationship Target=\"/Metadata/plate_{idx}.gcode\" Id=\"rel-1\" Type=\"http://schemas.microsoft.com/3dmanufacturing/2013/01/3dmodel\"/>\n"
            ));
        }
        if let Some(t_idx) = first_thumb {
            rels.push_str(&format!(
                "  <Relationship Target=\"/Metadata/plate_{t_idx}.png\" Id=\"rel-2\" Type=\"http://schemas.openxmlformats.org/package/2006/relationships/metadata/thumbnail\"/>\n"
            ));
        }
        rels.push_str("</Relationships>\n");

        zip.start_file(RELS_PATH, opts)?;
        zip.write_all(rels.as_bytes())?;
        if let Some(xml) = model_xml {
            zip.start_file(MODEL_PATH, opts)?;
            zip.write_all(xml.as_bytes())?;
        }
        if let Some(settings) = settings_xml {
            zip.start_file(MODEL_SETTINGS_PATH, opts)?;
            zip.write_all(settings.as_bytes())?;
        }
        if let Some(json) = project_json {
            zip.start_file(PROJECT_SETTINGS_PATH, opts)?;
            zip.write_all(json.as_bytes())?;
        }
        zip.start_file(SLICE_INFO_PATH, opts)?;
        zip.write_all(slice_info_xml.as_bytes())?;

        for plate in plates {
            let idx = plate.plate_index.max(1);
            let gcode_path = format!("Metadata/plate_{idx}.gcode");
            let md5_path = format!("Metadata/plate_{idx}.gcode.md5");
            let md5 = crate::bbs::gcode_md5_hex(plate.gcode.as_bytes());
            zip.start_file(&gcode_path, opts)?;
            zip.write_all(plate.gcode.as_bytes())?;
            zip.start_file(&md5_path, opts)?;
            zip.write_all(md5.as_bytes())?;
            if let Some(png) = &plate.thumbnail_png {
                let png_path = format!("Metadata/plate_{idx}.png");
                zip.start_file(&png_path, opts)?;
                zip.write_all(png)?;
            }
        }
        zip.finish()?;
    }
    Ok(cursor.into_inner())
}

fn zip_entries<R: Read + Seek>(zip: &ZipArchive<R>) -> Vec<(String, String)> {
    zip.file_names()
        .map(|n| (n.to_string(), normalize_zip_name(n)))
        .collect()
}

fn root_model_name(entries: &[(String, String)]) -> Result<String, IoError> {
    entries
        .iter()
        .find(|(_, n)| n.eq_ignore_ascii_case(MODEL_PATH))
        .or_else(|| {
            entries.iter().find(|(_, n)| {
                let lower = n.to_ascii_lowercase();
                lower.ends_with(".model") && !lower.contains("_rels")
            })
        })
        .map(|(orig, _)| orig.clone())
        .ok_or_else(|| IoError::Message("3MF has no 3D model part".into()))
}

fn zip_optional<R: Read + Seek>(
    zip: &mut ZipArchive<R>,
    entries: &[(String, String)],
    want: &str,
) -> Result<Option<String>, IoError> {
    let Some(name) = entries
        .iter()
        .find(|(_, n)| n.eq_ignore_ascii_case(want))
        .map(|(orig, _)| orig.clone())
    else {
        return Ok(None);
    };
    Ok(Some(zip_entry_text(zip, &name)?))
}

fn zip_entry_text<R: Read + Seek>(zip: &mut ZipArchive<R>, name: &str) -> Result<String, IoError> {
    let bytes = zip_entry_bytes(zip, name)?;
    String::from_utf8(bytes).map_err(|err| IoError::Message(format!("3MF utf-8: {err}")))
}

fn zip_entry_bytes<R: Read + Seek>(
    zip: &mut ZipArchive<R>,
    name: &str,
) -> Result<Vec<u8>, IoError> {
    let mut file = zip.by_name(name)?;
    let mut buf = Vec::with_capacity(file.size() as usize);
    file.read_to_end(&mut buf)?;
    Ok(buf)
}

fn normalize_zip_name(name: &str) -> String {
    name.replace('\\', "/")
}
