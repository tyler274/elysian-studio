//! Bambu-compatible sliced `.gcode.3mf` archive packer (single- and multi-plate).
//!
//! Emits full Bambu Studio metadata structure:
//! - `[Content_Types].xml`, `_rels/.rels` (with thumbnail relationship), `3D/3dmodel.model`
//! - `Metadata/plate_<N>.gcode` + `Metadata/plate_<N>.gcode.md5` (uppercase MD5 hex)
//! - `Metadata/plate_<N>.png` + `Metadata/plate_<N>_small.png` (stored uncompressed like Bambu Studio)
//! - `Metadata/plate_<N>.json` + `Metadata/filament_sequence.json`
//! - `Metadata/slice_info.config` (XML with header, per-plate metadata, objects, filaments, H2C nozzles, layer filament lists)
//! - `Metadata/project_settings.config` (JSON)
//! - `Metadata/model_settings.config` (XML)

use std::io::{Cursor, Write};

use flate2::write::ZlibEncoder;
use flate2::Compression;
use serde_json::{json, Map, Value};
use thiserror::Error;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

use crate::cloud_api::{md5_hex, SLICER_CLIENT_VERSION};

#[derive(Debug, Error)]
pub enum PackError {
    #[error("zip: {0}")]
    Zip(#[from] zip::result::ZipError),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("pack: {0}")]
    Message(String),
}

const CONTENT_TYPES: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
  <Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
  <Default Extension="model" ContentType="application/vnd.ms-package.3dmanufacturing-3dmodel+xml"/>
  <Default Extension="png" ContentType="image/png"/>
  <Default Extension="gcode" ContentType="text/x.gcode"/>
  <Default Extension="xml" ContentType="application/xml"/>
  <Default Extension="json" ContentType="application/json"/>
</Types>
"#;

fn build_rels_xml(first_plate_idx: u32) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\">\n\
  <Relationship Target=\"/3D/3dmodel.model\" Id=\"rel-1\" Type=\"http://schemas.microsoft.com/3dmanufacturing/2013/01/3dmodel\"/>\n\
  <Relationship Target=\"/Metadata/plate_{first_plate_idx}.png\" Id=\"rel-2\" Type=\"http://schemas.openxmlformats.org/package/2006/relationships/metadata/thumbnail\"/>\n\
</Relationships>\n"
    )
}

#[derive(Debug, Clone, PartialEq)]
pub struct SliceNozzleInfo {
    /// 0-based nozzle / extruder index.
    pub index: u32,
    pub diameter: f64,
    pub nozzle_type: String,
    pub extruder_id: u32,
}

impl Default for SliceNozzleInfo {
    fn default() -> Self {
        Self {
            index: 0,
            diameter: 0.4,
            nozzle_type: "hardened_steel".into(),
            extruder_id: 0,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LayerFilamentList {
    /// Space-separated 0-based filament indices active in this layer range (e.g. `"0 1"`).
    pub filament_list: String,
    /// Space-separated inclusive layer range (e.g. `"0 120"`).
    pub layer_ranges: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SliceFilamentInfo {
    /// 1-based filament slot index in `slice_info.config`.
    pub id: u32,
    pub filament_id: String,
    pub filament_type: String,
    pub color: String,
    pub used_m: f64,
    pub used_g: f64,
    pub nozzle_diameter: f64,
    pub used_for_object: bool,
    pub used_for_support: bool,
}

impl Default for SliceFilamentInfo {
    fn default() -> Self {
        Self {
            id: 1,
            filament_id: "GFA00".into(),
            filament_type: "PLA".into(),
            color: "#FFFFFF".into(),
            used_m: 0.0,
            used_g: 0.0,
            nozzle_diameter: 0.4,
            used_for_object: true,
            used_for_support: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SliceObjectInfo {
    pub identify_id: u32,
    pub name: String,
    pub skipped: bool,
}

/// Per-plate input for [`pack_sliced_3mf`].
#[derive(Debug, Clone, PartialEq)]
pub struct PlatePackInput {
    /// 1-based plate index (`plate_1`, `plate_2`, ...).
    pub plate_index: u32,
    pub name: String,
    pub gcode: String,
    pub thumbnail_png: Option<Vec<u8>>,
    pub small_thumbnail_png: Option<Vec<u8>>,
    pub prediction_secs: u64,
    pub weight_g: f64,
    pub printer_model_id: String,
    pub nozzle_diameters: Vec<f64>,
    pub extruder_type: String,
    pub nozzle_volume_types: Vec<String>,
    pub filament_maps: Vec<u32>,
    pub nozzles: Vec<SliceNozzleInfo>,
    pub layer_filament_lists: Vec<LayerFilamentList>,
    pub filament_change_sequence: Vec<u32>,
    pub plate_json: Option<String>,
    pub support_used: bool,
    pub label_object_enabled: bool,
    pub filaments: Vec<SliceFilamentInfo>,
    pub objects: Vec<SliceObjectInfo>,
}

impl PlatePackInput {
    pub fn minimal(plate_index: u32, gcode: impl Into<String>) -> Self {
        Self {
            plate_index: plate_index.max(1),
            name: String::new(),
            gcode: gcode.into(),
            thumbnail_png: None,
            small_thumbnail_png: None,
            prediction_secs: 0,
            weight_g: 0.0,
            printer_model_id: String::new(),
            nozzle_diameters: vec![0.4],
            extruder_type: String::new(),
            nozzle_volume_types: Vec::new(),
            filament_maps: Vec::new(),
            nozzles: Vec::new(),
            layer_filament_lists: Vec::new(),
            filament_change_sequence: Vec::new(),
            plate_json: None,
            support_used: false,
            label_object_enabled: false,
            filaments: Vec::new(),
            objects: Vec::new(),
        }
    }
}

/// Multi-plate sliced project descriptor for [`pack_sliced_3mf`].
#[derive(Debug, Clone, PartialEq)]
pub struct Sliced3mfInput {
    pub title: String,
    pub client_version: String,
    pub plates: Vec<PlatePackInput>,
    pub project_settings_json: Option<String>,
    pub model_settings_xml: Option<String>,
}

impl Default for Sliced3mfInput {
    fn default() -> Self {
        Self {
            title: "Elysian Print".into(),
            client_version: SLICER_CLIENT_VERSION.into(),
            plates: Vec::new(),
            project_settings_json: None,
            model_settings_xml: None,
        }
    }
}

/// Generate a crisp pure-Rust RGBA PNG thumbnail representing a build plate with grid lines
/// when the caller did not supply a rendered 3D plate preview.
pub fn generate_fallback_plate_png(width: u32, height: u32) -> Vec<u8> {
    let w = width.clamp(16, 1024);
    let h = height.clamp(16, 1024);
    let mut raw = Vec::with_capacity((w as usize * 4 + 1) * h as usize);
    let pad_x = w / 8;
    let pad_y = h / 8;
    let grid_step = (w / 10).max(8);
    let cx = w / 2;
    let cy = h / 2;
    let box_r = (w.min(h) / 5).max(6);

    for y in 0..h {
        raw.push(0u8); // filter type 0 (None)
        for x in 0..w {
            let in_plate = x >= pad_x && x < w - pad_x && y >= pad_y && y < h - pad_y;
            let on_border =
                in_plate && (x == pad_x || x + 1 == w - pad_x || y == pad_y || y + 1 == h - pad_y);
            let on_grid = in_plate
                && ((x - pad_x).is_multiple_of(grid_step) || (y - pad_y).is_multiple_of(grid_step));
            let dx = x.abs_diff(cx);
            let dy = y.abs_diff(cy);
            let in_part = dx < box_r && dy < box_r;
            let on_part_edge = in_part && (dx + 1 == box_r || dy + 1 == box_r);

            let (r, g, b, a) = if on_part_edge {
                (0x3E, 0xD2, 0x89, 0xFF)
            } else if in_part {
                (0x1E, 0x9E, 0x62, 0xFF)
            } else if on_border {
                (0x52, 0x5A, 0x66, 0xFF)
            } else if on_grid {
                (0x2F, 0x35, 0x3F, 0xFF)
            } else if in_plate {
                (0x24, 0x29, 0x31, 0xFF)
            } else {
                (0x16, 0x19, 0x1E, 0xFF)
            };
            raw.extend_from_slice(&[r, g, b, a]);
        }
    }

    let mut zlib = ZlibEncoder::new(Vec::new(), Compression::fast());
    let _ = zlib.write_all(&raw);
    let idat = zlib.finish().unwrap_or_default();

    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&w.to_be_bytes());
    ihdr.extend_from_slice(&h.to_be_bytes());
    ihdr.push(8); // bit depth
    ihdr.push(6); // color type RGBA
    ihdr.push(0); // compression
    ihdr.push(0); // filter
    ihdr.push(0); // interlace

    let mut png = Vec::with_capacity(64 + idat.len());
    png.extend_from_slice(b"\x89PNG\r\n\x1a\n");
    write_png_chunk(&mut png, b"IHDR", &ihdr);
    write_png_chunk(&mut png, b"IDAT", &idat);
    write_png_chunk(&mut png, b"IEND", &[]);
    png
}

fn write_png_chunk(out: &mut Vec<u8>, chunk_type: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(chunk_type);
    out.extend_from_slice(data);
    let crc = crc32_ieee(chunk_type, data);
    out.extend_from_slice(&crc.to_be_bytes());
}

fn crc32_ieee(prefix: &[u8], data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in prefix.iter().chain(data.iter()) {
        crc ^= u32::from(b);
        for _ in 0..8 {
            if (crc & 1) != 0 {
                crc = (crc >> 1) ^ 0xEDB8_8320;
            } else {
                crc >>= 1;
            }
        }
    }
    !crc
}

fn extract_gcode_comment_value<'a>(gcode: &'a str, prefixes: &[&str]) -> Option<&'a str> {
    for line in gcode.lines().take(200) {
        let trimmed = line.trim();
        for &p in prefixes {
            if let Some(rest) = trimmed.strip_prefix(p) {
                let v = rest.trim();
                if !v.is_empty() {
                    return Some(v);
                }
            }
        }
    }
    None
}

fn parse_hms_duration_secs(s: &str) -> u64 {
    let mut total = 0u64;
    for tok in s.split_whitespace() {
        if let Some(v) = tok.strip_suffix('d') {
            total += v.parse::<u64>().unwrap_or(0) * 86400;
        } else if let Some(v) = tok.strip_suffix('h') {
            total += v.parse::<u64>().unwrap_or(0) * 3600;
        } else if let Some(v) = tok.strip_suffix('m') {
            total += v.parse::<u64>().unwrap_or(0) * 60;
        } else if let Some(v) = tok.strip_suffix('s') {
            total += v.parse::<u64>().unwrap_or(0);
        }
    }
    total
}

/// Pack a single-plate G-code string into a Bambu-compatible `.gcode.3mf` archive.
///
/// Preserves the legacy 1-argument signature used by existing callers while parsing
/// standard Bambu G-code header comments and emitting `Metadata/plate_1.gcode`,
/// `Metadata/plate_1.gcode.md5`, `Metadata/plate_1.png`, `Metadata/plate_1_small.png`,
/// `Metadata/plate_1.json`, `Metadata/filament_sequence.json`,
/// `Metadata/slice_info.config`, `Metadata/project_settings.config`, and
/// `Metadata/model_settings.config`.
pub fn pack_gcode_3mf(gcode: &str) -> Result<Vec<u8>, PackError> {
    let mut plate = PlatePackInput::minimal(1, gcode);
    if let Some(model_id) =
        extract_gcode_comment_value(gcode, &["; model id = ", "; printer_model_id = "])
    {
        plate.printer_model_id = model_id.to_string();
    }
    if let Some(t) = extract_gcode_comment_value(
        gcode,
        &["; total estimated time: ", "; model printing time: "],
    ) {
        plate.prediction_secs = parse_hms_duration_secs(t);
    }
    if let Some(w) = extract_gcode_comment_value(
        gcode,
        &[
            "; total filament weight [g] : ",
            "; total filament weight [g]: ",
        ],
    ) {
        if let Ok(grams) = w.split(',').next().unwrap_or(w).trim().parse::<f64>() {
            plate.weight_g = grams;
        }
    }
    if let Some(ft) = extract_gcode_comment_value(gcode, &["; filament_type = "]) {
        let color = extract_gcode_comment_value(gcode, &["; filament_colour = "])
            .and_then(|c| c.split(';').next())
            .unwrap_or("#FFFFFF");
        plate.filaments.push(SliceFilamentInfo {
            id: 1,
            filament_id: "GFA00".into(),
            filament_type: ft.split(';').next().unwrap_or("PLA").trim().to_string(),
            color: color.trim().to_string(),
            used_m: 0.0,
            used_g: plate.weight_g,
            nozzle_diameter: 0.4,
            used_for_object: true,
            used_for_support: false,
        });
    }
    let input = Sliced3mfInput {
        plates: vec![plate],
        ..Sliced3mfInput::default()
    };
    pack_sliced_3mf(&input)
}

/// Pack a full multi-plate Bambu-compatible sliced `.gcode.3mf` archive.
pub fn pack_sliced_3mf(input: &Sliced3mfInput) -> Result<Vec<u8>, PackError> {
    pack_3mf_inner(input, true)
}

/// Pack a small config-only `.3mf` (omits G-code payloads, keeps metadata + thumbnails)
/// for the stock cloud print step `[B]` (Print History thumbnails).
pub fn pack_config_3mf(input: &Sliced3mfInput) -> Result<Vec<u8>, PackError> {
    pack_3mf_inner(input, false)
}

fn build_default_project_settings_json(input: &Sliced3mfInput) -> String {
    let first = input.plates.first();
    let nozzle_diameters: Vec<String> = first
        .map(|p| {
            if p.nozzle_diameters.is_empty() {
                vec!["0.4".to_string()]
            } else {
                p.nozzle_diameters
                    .iter()
                    .map(|d| format!("{d:.1}"))
                    .collect()
            }
        })
        .unwrap_or_else(|| vec!["0.4".to_string()]);
    let filament_types: Vec<String> = first
        .filter(|p| !p.filaments.is_empty())
        .map(|p| {
            p.filaments
                .iter()
                .map(|f| f.filament_type.clone())
                .collect()
        })
        .unwrap_or_else(|| vec!["PLA".to_string()]);
    let filament_colours: Vec<String> = first
        .filter(|p| !p.filaments.is_empty())
        .map(|p| p.filaments.iter().map(|f| f.color.clone()).collect())
        .unwrap_or_else(|| vec!["#FFFFFF".to_string()]);
    let filament_ids: Vec<String> = first
        .filter(|p| !p.filaments.is_empty())
        .map(|p| p.filaments.iter().map(|f| f.filament_id.clone()).collect())
        .unwrap_or_else(|| vec!["GFA00".to_string()]);
    let printer_model = first
        .map(|p| p.printer_model_id.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("Bambu Lab H2C");
    let cli_ver = if input.client_version.trim().is_empty() {
        SLICER_CLIENT_VERSION
    } else {
        input.client_version.trim()
    };
    json!({
        "version": cli_ver,
        "printer_model": printer_model,
        "nozzle_diameter": nozzle_diameters,
        "filament_type": filament_types,
        "filament_colour": filament_colours,
        "filament_ids": filament_ids,
        "layer_height": "0.2",
        "curr_bed_type": "Textured PEI Plate",
    })
    .to_string()
}

fn build_default_plate_json(plate: &PlatePackInput) -> String {
    let colors: Vec<&str> = if plate.filaments.is_empty() {
        vec!["#FFFFFF"]
    } else {
        plate.filaments.iter().map(|f| f.color.as_str()).collect()
    };
    let ids: Vec<u32> = if plate.filaments.is_empty() {
        vec![0]
    } else {
        plate
            .filaments
            .iter()
            .map(|f| f.id.saturating_sub(1))
            .collect()
    };
    let nozzle_d = plate.nozzle_diameters.first().copied().unwrap_or(0.4);
    let bbox_objects: Vec<Value> = plate
        .objects
        .iter()
        .map(|o| {
            json!({
                "area": 400.0,
                "bbox": [100.0, 100.0, 120.0, 120.0],
                "id": o.identify_id,
                "layer_height": 0.2,
                "name": o.name,
            })
        })
        .collect();
    json!({
        "bbox_all": [100.0, 100.0, 120.0, 120.0],
        "bbox_objects": bbox_objects,
        "bed_type": "textured_plate",
        "filament_colors": colors,
        "filament_ids": ids,
        "first_extruder": 0,
        "is_seq_print": false,
        "nozzle_diameter": nozzle_d,
        "version": 2,
    })
    .to_string()
}

fn build_filament_sequence_json(input: &Sliced3mfInput) -> String {
    let mut root = Map::new();
    for (i, plate) in input.plates.iter().enumerate() {
        let idx = if plate.plate_index == 0 {
            (i + 1) as u32
        } else {
            plate.plate_index
        };
        let seq: Vec<u32> = if !plate.filament_change_sequence.is_empty() {
            plate.filament_change_sequence.clone()
        } else if !plate.filaments.is_empty() {
            plate.filaments.iter().map(|f| f.id.max(1)).collect()
        } else {
            vec![1]
        };
        root.insert(format!("plate_{idx}"), json!({ "sequence": seq }));
    }
    Value::Object(root).to_string()
}

fn pack_3mf_inner(input: &Sliced3mfInput, include_gcode: bool) -> Result<Vec<u8>, PackError> {
    if input.plates.is_empty() {
        return Err(PackError::Message("at least one plate is required".into()));
    }
    let first_idx = input
        .plates
        .first()
        .map(|p| p.plate_index.max(1))
        .unwrap_or(1);

    let mut cursor = Cursor::new(Vec::new());
    {
        let mut zip = ZipWriter::new(&mut cursor);
        let deflated = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        let stored = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);

        zip.start_file("[Content_Types].xml", deflated)?;
        zip.write_all(CONTENT_TYPES.as_bytes())?;

        let rels = build_rels_xml(first_idx);
        zip.start_file("_rels/.rels", deflated)?;
        zip.write_all(rels.as_bytes())?;

        let model_xml = build_3dmodel_xml(&input.title);
        zip.start_file("3D/3dmodel.model", deflated)?;
        zip.write_all(model_xml.as_bytes())?;

        let slice_info = build_slice_info_xml(input);
        zip.start_file("Metadata/slice_info.config", deflated)?;
        zip.write_all(slice_info.as_bytes())?;

        let project_settings = match input
            .project_settings_json
            .as_deref()
            .filter(|s| !s.trim().is_empty())
        {
            Some(s) => s.to_string(),
            None => build_default_project_settings_json(input),
        };
        zip.start_file("Metadata/project_settings.config", deflated)?;
        zip.write_all(project_settings.as_bytes())?;

        let model_settings = match input.model_settings_xml.as_deref() {
            Some(xml) if !xml.trim().is_empty() => xml.to_string(),
            _ => build_model_settings_xml(input),
        };
        zip.start_file("Metadata/model_settings.config", deflated)?;
        zip.write_all(model_settings.as_bytes())?;

        let filament_seq = build_filament_sequence_json(input);
        zip.start_file("Metadata/filament_sequence.json", deflated)?;
        zip.write_all(filament_seq.as_bytes())?;

        let mut cached_fallback_lg: Option<Vec<u8>> = None;
        let mut cached_fallback_sm: Option<Vec<u8>> = None;

        for (i, plate) in input.plates.iter().enumerate() {
            let idx = if plate.plate_index == 0 {
                (i + 1) as u32
            } else {
                plate.plate_index
            };
            if include_gcode {
                let gcode_bytes = plate.gcode.as_bytes();
                let gcode_md5 = md5_hex(gcode_bytes).to_ascii_uppercase();
                zip.start_file(format!("Metadata/plate_{idx}.gcode"), deflated)?;
                zip.write_all(gcode_bytes)?;
                zip.start_file(format!("Metadata/plate_{idx}.gcode.md5"), deflated)?;
                zip.write_all(gcode_md5.as_bytes())?;
            }
            let plate_json = match plate.plate_json.as_deref().filter(|s| !s.trim().is_empty()) {
                Some(s) => s.to_string(),
                None => build_default_plate_json(plate),
            };
            zip.start_file(format!("Metadata/plate_{idx}.json"), deflated)?;
            zip.write_all(plate_json.as_bytes())?;

            // Bambu Studio stores PNGs uncompressed inside .3mf archives.
            let png_bytes: &[u8] = match plate.thumbnail_png.as_deref().filter(|b| !b.is_empty()) {
                Some(png) => png,
                None => {
                    cached_fallback_lg.get_or_insert_with(|| generate_fallback_plate_png(256, 256))
                }
            };
            zip.start_file(format!("Metadata/plate_{idx}.png"), stored)?;
            zip.write_all(png_bytes)?;

            let small_png_bytes: &[u8] = match plate
                .small_thumbnail_png
                .as_deref()
                .filter(|b| !b.is_empty())
            {
                Some(png) => png,
                None => {
                    cached_fallback_sm.get_or_insert_with(|| generate_fallback_plate_png(128, 128))
                }
            };
            zip.start_file(format!("Metadata/plate_{idx}_small.png"), stored)?;
            zip.write_all(small_png_bytes)?;
        }

        zip.finish()?;
    }
    Ok(cursor.into_inner())
}

fn build_3dmodel_xml(title: &str) -> String {
    let title = if title.trim().is_empty() {
        "Elysian Print"
    } else {
        title.trim()
    };
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
<model unit=\"millimeter\" xml:lang=\"en-US\" xmlns=\"http://schemas.microsoft.com/3dmanufacturing/core/2015/02\">\n\
  <metadata name=\"Application\">BambuStudio</metadata>\n\
  <metadata name=\"Title\">{}</metadata>\n\
  <resources/>\n\
  <build/>\n\
</model>\n",
        xml_escape(title)
    )
}

/// Build Bambu-compatible `Metadata/slice_info.config` XML matching `bbs_3mf.cpp`.
pub fn build_slice_info_xml(input: &Sliced3mfInput) -> String {
    let cli_ver = if input.client_version.trim().is_empty() {
        SLICER_CLIENT_VERSION
    } else {
        input.client_version.trim()
    };
    let mut out = String::from("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<config>\n");
    out.push_str("  <header>\n");
    out.push_str("    <header_item key=\"X-BBL-Client-Type\" value=\"slicer\"/>\n");
    out.push_str(&format!(
        "    <header_item key=\"X-BBL-Client-Version\" value=\"{}\"/>\n",
        xml_escape(cli_ver)
    ));
    out.push_str("  </header>\n");

    for (i, plate) in input.plates.iter().enumerate() {
        let idx = if plate.plate_index == 0 {
            (i + 1) as u32
        } else {
            plate.plate_index
        };
        let nozzles = if plate.nozzle_diameters.is_empty() {
            "0.4".to_string()
        } else {
            plate
                .nozzle_diameters
                .iter()
                .map(|d| format!("{d:.1}"))
                .collect::<Vec<_>>()
                .join(",")
        };
        out.push_str("  <plate>\n");
        out.push_str(&format!("    <metadata key=\"index\" value=\"{idx}\"/>\n"));
        out.push_str(&format!(
            "    <metadata key=\"printer_model_id\" value=\"{}\"/>\n",
            xml_escape(&plate.printer_model_id)
        ));
        out.push_str(&format!(
            "    <metadata key=\"nozzle_diameters\" value=\"{nozzles}\"/>\n"
        ));
        out.push_str("    <metadata key=\"timelapse_type\" value=\"0\"/>\n");
        out.push_str(&format!(
            "    <metadata key=\"prediction\" value=\"{}\"/>\n",
            plate.prediction_secs
        ));
        out.push_str(&format!(
            "    <metadata key=\"weight\" value=\"{:.2}\"/>\n",
            plate.weight_g
        ));
        out.push_str("    <metadata key=\"outside\" value=\"false\"/>\n");
        out.push_str(&format!(
            "    <metadata key=\"support_used\" value=\"{}\"/>\n",
            plate.support_used
        ));
        out.push_str(&format!(
            "    <metadata key=\"label_object_enabled\" value=\"{}\"/>\n",
            plate.label_object_enabled
        ));
        if !plate.extruder_type.is_empty() {
            out.push_str(&format!(
                "    <metadata key=\"extruder_type\" value=\"{}\"/>\n",
                xml_escape(&plate.extruder_type)
            ));
        }
        if !plate.nozzle_volume_types.is_empty() {
            out.push_str(&format!(
                "    <metadata key=\"nozzle_volume_type\" value=\"{}\"/>\n",
                xml_escape(&plate.nozzle_volume_types.join(","))
            ));
        }
        if !plate.filament_maps.is_empty() {
            let fmaps = plate
                .filament_maps
                .iter()
                .map(u32::to_string)
                .collect::<Vec<_>>()
                .join(" ");
            out.push_str(&format!(
                "    <metadata key=\"filament_maps\" value=\"{fmaps}\"/>\n"
            ));
        }
        for obj in &plate.objects {
            out.push_str(&format!(
                "    <object identify_id=\"{}\" name=\"{}\" skipped=\"{}\" />\n",
                obj.identify_id,
                xml_escape(&obj.name),
                obj.skipped
            ));
        }
        for fil in &plate.filaments {
            out.push_str(&format!(
                "    <filament id=\"{}\" tray_info_idx=\"{}\" type=\"{}\" color=\"{}\" used_m=\"{:.2}\" used_g=\"{:.2}\" nozzle_diameter=\"{:.1}\" used_for_object=\"{}\" used_for_support=\"{}\"/>\n",
                fil.id.max(1),
                xml_escape(&fil.filament_id),
                xml_escape(&fil.filament_type),
                xml_escape(&fil.color),
                fil.used_m,
                fil.used_g,
                fil.nozzle_diameter,
                fil.used_for_object,
                fil.used_for_support,
            ));
        }
        for noz in &plate.nozzles {
            out.push_str(&format!(
                "    <nozzle index=\"{}\" diameter=\"{:.1}\" type=\"{}\" extruder_id=\"{}\"/>\n",
                noz.index,
                noz.diameter,
                xml_escape(&noz.nozzle_type),
                noz.extruder_id
            ));
        }
        if !plate.layer_filament_lists.is_empty() {
            out.push_str("    <layer_filament_lists>\n");
            for lfl in &plate.layer_filament_lists {
                out.push_str(&format!(
                    "      <layer_filament_list filament_list=\"{}\" layer_ranges=\"{}\"/>\n",
                    xml_escape(&lfl.filament_list),
                    xml_escape(&lfl.layer_ranges)
                ));
            }
            out.push_str("    </layer_filament_lists>\n");
        }
        out.push_str("  </plate>\n");
    }

    out.push_str("</config>\n");
    out
}

/// Build Bambu-compatible `Metadata/model_settings.config` XML describing plates & G-code/thumbnail links.
pub fn build_model_settings_xml(input: &Sliced3mfInput) -> String {
    let mut out = String::from("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<config>\n");
    for (i, plate) in input.plates.iter().enumerate() {
        let idx = if plate.plate_index == 0 {
            (i + 1) as u32
        } else {
            plate.plate_index
        };
        out.push_str("  <plate>\n");
        out.push_str(&format!(
            "    <metadata key=\"plater_id\" value=\"{idx}\"/>\n"
        ));
        out.push_str(&format!(
            "    <metadata key=\"plater_name\" value=\"{}\"/>\n",
            xml_escape(&plate.name)
        ));
        out.push_str("    <metadata key=\"locked\" value=\"false\"/>\n");
        out.push_str(&format!(
            "    <metadata key=\"gcode_file\" value=\"Metadata/plate_{idx}.gcode\"/>\n"
        ));
        out.push_str(&format!(
            "    <metadata key=\"thumbnail_file\" value=\"Metadata/plate_{idx}.png\"/>\n"
        ));
        out.push_str(&format!(
            "    <metadata key=\"thumbnail_no_light_file\" value=\"Metadata/plate_{idx}_small.png\"/>\n"
        ));
        for obj in &plate.objects {
            out.push_str(&format!(
                "    <model_instance>\n      <metadata key=\"object_id\" value=\"{}\"/>\n      <metadata key=\"instance_id\" value=\"0\"/>\n    </model_instance>\n",
                obj.identify_id
            ));
        }
        out.push_str("  </plate>\n");
    }
    out.push_str("</config>\n");
    out
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

/// Keep FTPS / MQTT names in `[A-Za-z0-9._-]`.
pub fn sanitize_remote_name(name: &str) -> String {
    let stem = name
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(name)
        .trim()
        .trim_end_matches(".gcode.3mf")
        .trim_end_matches(".gcode")
        .trim_end_matches(".3mf");
    let mut out = String::new();
    for ch in stem.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-') {
            out.push(ch);
        } else if !out.ends_with('-') {
            out.push('-');
        }
    }
    let out = out.trim_matches(|c| c == '-' || c == '.').to_string();
    if out.is_empty() {
        "job".into()
    } else {
        out
    }
}

/// Decode standard XML entities (`&amp;`, `&lt;`, `&gt;`, `&quot;`, `&apos;`) and
/// valid decimal/hex numeric character references, leaving unknown or invalid
/// references (such as `&nbsp;`, `&#0;`, `&#xd800;`) verbatim (OBN `model_title_test.cpp`).
fn decode_xml_entities(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'&' {
            if let Some(semi_rel) = input[i + 1..].find(';') {
                let entity = &input[i + 1..i + 1 + semi_rel];
                let decoded = match entity {
                    "amp" => Some('&'),
                    "lt" => Some('<'),
                    "gt" => Some('>'),
                    "quot" => Some('"'),
                    "apos" => Some('\''),
                    s if s.starts_with("#x") || s.starts_with("#X") => {
                        u32::from_str_radix(&s[2..], 16)
                            .ok()
                            .filter(|&cp| cp != 0 && !(0xD800..=0xDFFF).contains(&cp))
                            .and_then(char::from_u32)
                    }
                    s if s.starts_with('#') => s[1..]
                        .parse::<u32>()
                        .ok()
                        .filter(|&cp| cp != 0 && !(0xD800..=0xDFFF).contains(&cp))
                        .and_then(char::from_u32),
                    _ => None,
                };
                if let Some(ch) = decoded {
                    out.push(ch);
                    i += semi_rel + 2;
                    continue;
                }
            }
        }
        let ch = input[i..].chars().next().unwrap_or('\0');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Extract `<metadata name="target_name">...</metadata>` from `3D/3dmodel.model` XML
/// (OBN `model_metadata_test.cpp` & `model_title_test.cpp`).
///
/// Skips comments (`<!-- ... -->`) and CDATA outside elements, handles single/double quotes,
/// whitespace around `=`, `>` inside quoted attribute values, literal CDATA inside element
/// body, inline comments inside body, and rejects look-alike tag/attribute names.
pub fn xml_metadata_value(xml: &str, target_name: &str) -> String {
    let bytes = xml.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'<' {
            i += 1;
            continue;
        }
        if xml[i..].starts_with("<!--") {
            match xml[i + 4..].find("-->") {
                Some(end) => {
                    i += 4 + end + 3;
                    continue;
                }
                None => return String::new(),
            }
        }
        if xml[i..].starts_with("<![CDATA[") {
            match xml[i + 9..].find("]]>") {
                Some(end) => {
                    i += 9 + end + 3;
                    continue;
                }
                None => return String::new(),
            }
        }
        // Check exact `<metadata` followed by whitespace, `>`, or `/`.
        let rest = &xml[i..];
        let is_metadata = rest.starts_with("<metadata")
            && rest
                .as_bytes()
                .get(9)
                .is_some_and(|&b| b.is_ascii_whitespace() || b == b'>' || b == b'/');
        if !is_metadata {
            i += 1;
            continue;
        }
        // Parse tag attributes respecting quotes so `>` inside quotes doesn't close the tag.
        let mut j = i + 9;
        let mut quote: Option<u8> = None;
        let mut tag_end = None;
        while j < bytes.len() {
            let b = bytes[j];
            if let Some(q) = quote {
                if b == q {
                    quote = None;
                }
            } else if b == b'"' || b == b'\'' {
                quote = Some(b);
            } else if b == b'>' {
                tag_end = Some(j);
                break;
            }
            j += 1;
        }
        let Some(end_idx) = tag_end else {
            return String::new();
        };
        let attr_str = &xml[i + 9..end_idx];
        let self_closing = attr_str.trim_end().ends_with('/');
        let matched = parse_xml_attr(attr_str, "name").as_deref() == Some(target_name);
        i = end_idx + 1;
        if !matched {
            continue;
        }
        if self_closing {
            return String::new();
        }
        // Accumulate body until `</metadata>`, keeping CDATA literal and skipping comments.
        let mut body = String::new();
        while i < bytes.len() {
            if xml[i..].starts_with("</metadata>") {
                return body;
            }
            if xml[i..].starts_with("<!--") {
                match xml[i + 4..].find("-->") {
                    Some(end) => {
                        i += 4 + end + 3;
                        continue;
                    }
                    None => return String::new(),
                }
            }
            if xml[i..].starts_with("<![CDATA[") {
                match xml[i + 9..].find("]]>") {
                    Some(end) => {
                        body.push_str(&xml[i + 9..i + 9 + end]);
                        i += 9 + end + 3;
                        continue;
                    }
                    None => return String::new(),
                }
            }
            let next_lt = xml[i..].find('<').unwrap_or(bytes.len() - i);
            if next_lt == 0 {
                // Unclosed or unexpected `<`
                let ch = xml[i..].chars().next().unwrap_or('\0');
                body.push(ch);
                i += ch.len_utf8();
            } else {
                body.push_str(&decode_xml_entities(&xml[i..i + next_lt]));
                i += next_lt;
            }
        }
        // Unterminated `<metadata name="Title">`
        return String::new();
    }
    String::new()
}

fn parse_xml_attr(attrs: &str, want_key: &str) -> Option<String> {
    let bytes = attrs.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && (bytes[i].is_ascii_whitespace() || bytes[i] == b'/') {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let k_start = i;
        while i < bytes.len()
            && !bytes[i].is_ascii_whitespace()
            && bytes[i] != b'='
            && bytes[i] != b'/'
        {
            i += 1;
        }
        let key = &attrs[k_start..i];
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] != b'=' {
            continue;
        }
        i += 1;
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() || (bytes[i] != b'"' && bytes[i] != b'\'') {
            continue;
        }
        let q = bytes[i];
        i += 1;
        let v_start = i;
        while i < bytes.len() && bytes[i] != q {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let val = &attrs[v_start..i];
        i += 1;
        if key == want_key {
            return Some(decode_xml_entities(val));
        }
    }
    None
}

/// Extract `<metadata name="Title">` from `3D/3dmodel.model` XML (OBN `model_title_test.cpp`).
pub fn model_title_from_3dmodel(xml: &str) -> String {
    xml_metadata_value(xml, "Title")
}

/// Extract `<metadata name="DesignModelId">` from `3D/3dmodel.model` inside a `.3mf` archive
/// (OBN `model_metadata_test.cpp`). Returns `Err` if file is missing, not a ZIP, or lacks
/// `3D/3dmodel.model`.
pub fn makerworld_design_id_from_3mf(path: &std::path::Path) -> Result<String, PackError> {
    let file = std::fs::File::open(path)?;
    let mut archive = zip::ZipArchive::new(file)?;
    let mut model = archive
        .by_name("3D/3dmodel.model")
        .map_err(|e| PackError::Message(format!("missing 3D/3dmodel.model: {e}")))?;
    let mut xml = String::new();
    std::io::Read::read_to_string(&mut model, &mut xml)?;
    Ok(xml_metadata_value(&xml, "DesignModelId"))
}

/// Extract sliced plate indices (`<metadata key="index" value="N"/>`) from `Metadata/slice_info.config`
/// (OBN `model_title_test.cpp`).
pub fn plates_from_slice_info(xml: &str) -> Vec<u32> {
    let mut out = Vec::new();
    let mut rest = xml;
    while let Some(pos) = rest.find("<plate>") {
        let after = &rest[pos + 7..];
        let block_end = after.find("</plate>").unwrap_or(after.len());
        let block = &after[..block_end];
        let mut scan = block;
        while let Some(mpos) = scan.find("<metadata") {
            let mrest = &scan[mpos + 9..];
            let Some(mend) = mrest.find('>') else {
                break;
            };
            let attrs = &mrest[..mend];
            if parse_xml_attr(attrs, "key").as_deref() == Some("index") {
                if let Some(idx) =
                    parse_xml_attr(attrs, "value").and_then(|v| v.parse::<u32>().ok())
                {
                    if idx > 0 && !out.contains(&idx) {
                        out.push(idx);
                    }
                }
            }
            scan = &mrest[mend + 1..];
        }
        rest = &after[block_end..];
    }
    out
}

/// Extract a named entry from a `.3mf` ZIP archive in memory (OBN `cover_cache_test.cpp`).
pub fn read_3mf_entry(bytes: &[u8], entry_name: &str) -> Result<Option<Vec<u8>>, PackError> {
    let mut archive = zip::ZipArchive::new(Cursor::new(bytes))?;
    let result = match archive.by_name(entry_name) {
        Ok(mut entry) => {
            let mut out = Vec::new();
            std::io::Read::read_to_end(&mut entry, &mut out)?;
            Ok(Some(out))
        }
        Err(zip::result::ZipError::FileNotFound) => Ok(None),
        Err(e) => Err(PackError::Zip(e)),
    };
    result
}

/// Candidate file metadata for title-based cover matching (OBN `model_title_test.cpp`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoverFileCandidate {
    pub storage: String,
    pub path: String,
    pub mtime: i64,
}

/// Walk merged storage listings newest-first (deduplicating paths across storages, capping at 64
/// newest `.gcode.3mf` files) and return the first file whose 3MF title equals `model_name` and
/// whose `slice_info.config` lists `plate_idx` (OBN `model_title_test.cpp`).
pub fn match_model_by_title<FRead, FPlates>(
    listings: &[CoverFileCandidate],
    model_name: &str,
    plate_idx: u32,
    mut read_title: FRead,
    mut read_plates: FPlates,
) -> Option<CoverFileCandidate>
where
    FRead: FnMut(&str, &str) -> Option<String>,
    FPlates: FnMut(&str) -> Vec<u32>,
{
    let mut seen = std::collections::HashSet::new();
    let mut sorted: Vec<CoverFileCandidate> = listings
        .iter()
        .filter(|c| c.path.ends_with(".gcode.3mf") && seen.insert(c.path.clone()))
        .cloned()
        .collect();
    sorted.sort_by_key(|a| std::cmp::Reverse(a.mtime));
    for cand in sorted.into_iter().take(64) {
        if let Some(title) = read_title(&cand.path, &cand.storage) {
            if title == model_name {
                let plates = read_plates(&cand.path);
                if plates.is_empty() || plates.contains(&plate_idx) {
                    return Some(cand);
                }
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use zip::ZipArchive;

    fn read_entry(zip: &mut ZipArchive<Cursor<Vec<u8>>>, name: &str) -> String {
        let mut file = zip.by_name(name).unwrap_or_else(|e| panic!("{name}: {e}"));
        let mut body = String::new();
        file.read_to_string(&mut body).unwrap();
        body
    }

    #[test]
    fn packs_plate_gcode_with_full_bambu_metadata() {
        let gcode = "; LAYER\nG1 X1\n";
        let bytes = pack_gcode_3mf(gcode).unwrap();
        let mut zip = ZipArchive::new(Cursor::new(bytes)).unwrap();

        let body = read_entry(&mut zip, "Metadata/plate_1.gcode");
        assert!(body.contains("G1 X1"));

        let md5 = read_entry(&mut zip, "Metadata/plate_1.gcode.md5");
        assert_eq!(md5, md5_hex(gcode.as_bytes()).to_ascii_uppercase());

        let slice_info = read_entry(&mut zip, "Metadata/slice_info.config");
        assert!(slice_info.contains("<metadata key=\"index\" value=\"1\"/>"));
        assert!(slice_info.contains("X-BBL-Client-Type"));

        let proj_cfg = read_entry(&mut zip, "Metadata/project_settings.config");
        let proj_v: Value = serde_json::from_str(&proj_cfg).unwrap();
        assert!(proj_v["nozzle_diameter"].is_array());
        assert!(proj_v["filament_type"].is_array());

        let rels = read_entry(&mut zip, "_rels/.rels");
        assert!(rels.contains("/Metadata/plate_1.png"));
        assert!(rels.contains("metadata/thumbnail"));

        let plate_json = read_entry(&mut zip, "Metadata/plate_1.json");
        let pj: Value = serde_json::from_str(&plate_json).unwrap();
        assert!(pj["bbox_all"].is_array());

        let fil_seq = read_entry(&mut zip, "Metadata/filament_sequence.json");
        let fs_v: Value = serde_json::from_str(&fil_seq).unwrap();
        assert!(fs_v["plate_1"]["sequence"].is_array());

        let mut png_bytes = Vec::new();
        zip.by_name("Metadata/plate_1.png")
            .unwrap()
            .read_to_end(&mut png_bytes)
            .unwrap();
        assert!(png_bytes.starts_with(b"\x89PNG\r\n\x1a\n"));

        let mut small_png = Vec::new();
        zip.by_name("Metadata/plate_1_small.png")
            .unwrap()
            .read_to_end(&mut small_png)
            .unwrap();
        assert!(small_png.starts_with(b"\x89PNG\r\n\x1a\n"));

        let model_cfg = read_entry(&mut zip, "Metadata/model_settings.config");
        assert!(model_cfg.contains("Metadata/plate_1.gcode"));
        assert!(model_cfg.contains("Metadata/plate_1.png"));

        let model_xml = read_entry(&mut zip, "3D/3dmodel.model");
        assert!(model_xml.contains("<metadata name=\"Title\">"));
    }

    #[test]
    fn packs_h2c_dual_nozzle_and_layer_filament_lists() {
        let mut p1 = PlatePackInput::minimal(1, "; model id = O1C2\nG1 X10\n");
        p1.printer_model_id = "O1C2".into();
        p1.extruder_type = "dual".into();
        p1.nozzle_diameters = vec![0.4, 0.4];
        p1.nozzle_volume_types = vec!["Standard".into(), "Standard".into()];
        p1.filament_maps = vec![1, 2];
        p1.nozzles = vec![
            SliceNozzleInfo {
                index: 0,
                diameter: 0.4,
                nozzle_type: "hardened_steel".into(),
                extruder_id: 0,
            },
            SliceNozzleInfo {
                index: 1,
                diameter: 0.4,
                nozzle_type: "hardened_steel".into(),
                extruder_id: 1,
            },
        ];
        p1.layer_filament_lists = vec![LayerFilamentList {
            filament_list: "0 1".into(),
            layer_ranges: "0 99".into(),
        }];
        p1.filament_change_sequence = vec![1, 2, 1];
        let input = Sliced3mfInput {
            plates: vec![p1],
            ..Sliced3mfInput::default()
        };
        let bytes = pack_sliced_3mf(&input).unwrap();
        let mut zip = ZipArchive::new(Cursor::new(bytes)).unwrap();
        let slice_info = read_entry(&mut zip, "Metadata/slice_info.config");
        assert!(slice_info.contains("extruder_type\" value=\"dual\""));
        assert!(slice_info.contains("nozzle_volume_type\" value=\"Standard,Standard\""));
        assert!(slice_info.contains("filament_maps\" value=\"1 2\""));
        assert!(slice_info.contains(
            "<nozzle index=\"1\" diameter=\"0.4\" type=\"hardened_steel\" extruder_id=\"1\"/>"
        ));
        assert!(slice_info
            .contains("<layer_filament_list filament_list=\"0 1\" layer_ranges=\"0 99\"/>"));
        let fil_seq: Value =
            serde_json::from_str(&read_entry(&mut zip, "Metadata/filament_sequence.json")).unwrap();
        assert_eq!(fil_seq["plate_1"]["sequence"], json!([1, 2, 1]));
    }

    #[test]
    fn packs_multi_plate_sliced_3mf_with_thumbnails_and_config_variant() {
        let fake_png = b"\x89PNG\r\n\x1a\nFAKEPNG".to_vec();
        let mut p1 = PlatePackInput::minimal(1, "; plate 1\nG1 X10\n");
        p1.name = "First Plate".into();
        p1.printer_model_id = "O1C2".into();
        p1.nozzle_diameters = vec![0.4, 0.4];
        p1.prediction_secs = 2160;
        p1.weight_g = 18.64;
        p1.thumbnail_png = Some(fake_png.clone());
        p1.filaments.push(SliceFilamentInfo {
            id: 1,
            filament_id: "GFA00".into(),
            filament_type: "PLA".into(),
            color: "#E06640".into(),
            used_m: 6.25,
            used_g: 18.64,
            nozzle_diameter: 0.4,
            used_for_object: true,
            used_for_support: false,
        });
        p1.objects.push(SliceObjectInfo {
            identify_id: 10,
            name: "Benchy & Hull".into(),
            skipped: false,
        });

        let mut p2 = PlatePackInput::minimal(2, "; plate 2\nG1 X20\n");
        p2.name = "Second Plate".into();

        let input = Sliced3mfInput {
            title: "Multi Plate <Test>".into(),
            client_version: "02.08.02.61".into(),
            plates: vec![p1, p2],
            project_settings_json: Some(r#"{"layer_height":"0.20"}"#.into()),
            model_settings_xml: None,
        };

        let bytes = pack_sliced_3mf(&input).unwrap();
        let mut zip = ZipArchive::new(Cursor::new(bytes)).unwrap();
        assert!(read_entry(&mut zip, "Metadata/plate_1.gcode").contains("G1 X10"));
        assert!(read_entry(&mut zip, "Metadata/plate_2.gcode").contains("G1 X20"));
        assert_eq!(
            read_entry(&mut zip, "Metadata/plate_2.gcode.md5"),
            md5_hex(b"; plate 2\nG1 X20\n").to_ascii_uppercase()
        );
        assert_eq!(
            read_entry(&mut zip, "Metadata/project_settings.config"),
            r#"{"layer_height":"0.20"}"#
        );

        let slice_info = read_entry(&mut zip, "Metadata/slice_info.config");
        assert!(slice_info.contains("printer_model_id\" value=\"O1C2\""));
        assert!(slice_info.contains("nozzle_diameters\" value=\"0.4,0.4\""));
        assert!(slice_info.contains("Benchy &amp; Hull"));
        assert!(slice_info.contains("<metadata key=\"index\" value=\"2\"/>"));

        let mut png_entry = zip.by_name("Metadata/plate_1.png").unwrap();
        assert_eq!(png_entry.compression(), CompressionMethod::Stored);
        let mut png_bytes = Vec::new();
        png_entry.read_to_end(&mut png_bytes).unwrap();
        assert_eq!(png_bytes, fake_png);

        // Config-only 3MF omits .gcode payloads but preserves metadata & thumbnails.
        let cfg_bytes = pack_config_3mf(&input).unwrap();
        let mut cfg_zip = ZipArchive::new(Cursor::new(cfg_bytes)).unwrap();
        assert!(cfg_zip.by_name("Metadata/plate_1.gcode").is_err());
        assert!(cfg_zip.by_name("Metadata/plate_1.png").is_ok());
        assert!(cfg_zip.by_name("Metadata/slice_info.config").is_ok());
    }

    #[test]
    fn sanitizes_names() {
        assert_eq!(sanitize_remote_name("cube.gcode"), "cube");
        assert_eq!(sanitize_remote_name("/tmp/My Cube (1).gcode"), "My-Cube-1");
        assert_eq!(sanitize_remote_name("..."), "job");
    }
}
