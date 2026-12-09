//! Bambu `Metadata/model_settings.config` (plates, object names, parts).
//!
//! Triangle AMS mapping and assemble-view transforms stay ignored.
//! Object-level process keys overlay onto each volume; part keys win.
//! Parameter-modifier region keys on `<part>` overlay PrintRegion settings.
//! Triangle `paint_supports` / `paint_seam` / `paint_fuzzy_skin` live on the mesh.

use std::collections::BTreeMap;

use elysian_model::{Model, ModelVolume, PartPlate, VolumeType};
use glam::Mat4;
use quick_xml::events::Event;
use quick_xml::Reader;

use crate::IoError;

#[derive(Clone, Copy)]
enum Ctx {
    Root,
    Object,
    Part,
    Plate,
    Instance,
    Skip,
}

#[derive(Default)]
struct PlateRec {
    index: i32,
    name: String,
    locked: bool,
    instances: Vec<(u32, u32)>,
}

#[derive(Default)]
struct InstanceRec {
    object_id: u32,
    instance_id: u32,
}

struct PartRec {
    id: u32,
    subtype: VolumeType,
    name: String,
    matrix: Mat4,
    config: BTreeMap<String, String>,
}

impl Default for PartRec {
    fn default() -> Self {
        Self {
            id: 0,
            subtype: VolumeType::ModelPart,
            name: String::new(),
            matrix: Mat4::IDENTITY,
            config: BTreeMap::new(),
        }
    }
}

/// Apply Bambu model_settings onto a flattened core-3MF [`Model`].
pub fn apply(model: &mut Model, xml: &str) -> Result<(), IoError> {
    let parsed = parse(xml)?;
    if parsed.names.is_empty() && parsed.plates.is_empty() && parsed.parts.is_empty() {
        return Ok(());
    }
    for obj in &mut model.objects {
        if let Some(name) = parsed.names.get(&obj.object_id) {
            obj.name = name.clone();
        }
        if let Some(parts) = parsed.parts.get(&obj.object_id) {
            apply_parts(obj, parts);
        }
        if let Some(cfg) = parsed.object_config.get(&obj.object_id) {
            apply_object_config(obj, cfg);
        }
    }
    if parsed.plates.is_empty() {
        return Ok(());
    }
    let mut out = Vec::with_capacity(parsed.plates.len());
    for plate in parsed.plates {
        let mut indices = Vec::new();
        for &(oid, iid) in &plate.instances {
            for (i, obj) in model.objects.iter().enumerate() {
                if obj.object_id == oid && obj.instance_id == iid {
                    indices.push(i);
                }
            }
        }
        let name = if plate.name.is_empty() {
            format!("Plate {}", plate.index.max(1))
        } else {
            plate.name
        };
        out.push(PartPlate {
            name,
            object_indices: indices,
            locked: plate.locked,
        });
    }
    model.plates = out;
    Ok(())
}

fn apply_parts(obj: &mut elysian_model::ModelObject, parts: &[PartRec]) {
    let object_id = obj.object_id;
    for vol in &mut obj.volumes {
        let Some(part) = find_part(parts, vol.part_id) else {
            continue;
        };
        apply_part_to_volume(vol, part, object_id);
    }
    if obj.volumes.is_empty() {
        if let Some(part) = parts.first() {
            let mut vol = ModelVolume::model_part(obj.name.clone(), obj.mesh.clone(), part.id);
            apply_part_to_volume(&mut vol, part, object_id);
            obj.volumes.push(vol);
        }
    }
    obj.rebuild_printable_mesh();
}

/// Part keys win over object keys (C++ volume config overlays object config).
fn apply_object_config(obj: &mut elysian_model::ModelObject, cfg: &BTreeMap<String, String>) {
    if cfg.is_empty() {
        return;
    }
    for vol in &mut obj.volumes {
        let mut merged = cfg.clone();
        merged.extend(std::mem::take(&mut vol.config));
        vol.config = merged;
    }
}

fn find_part(parts: &[PartRec], part_id: u32) -> Option<&PartRec> {
    parts
        .iter()
        .find(|p| p.id == part_id)
        .or_else(|| (parts.len() == 1).then_some(&parts[0]))
}

fn apply_part_to_volume(vol: &mut ModelVolume, part: &PartRec, object_id: u32) {
    vol.volume_type = part.subtype;
    vol.part_id = part.id;
    if !part.name.is_empty() {
        vol.name = part.name.clone();
    }
    vol.matrix = part.matrix;
    // C++ `_generate_volumes_new`: production-file parts keep the 3MF component
    // transform as the live matrix; `model_settings` `matrix` is source.transform
    // (reload-from-disk) and is not baked on top. Inline single-object meshes
    // still apply the metadata matrix (see `volume_matrix_translates_part`).
    if vol.part_id == object_id && part.matrix != Mat4::IDENTITY {
        vol.mesh.transform(part.matrix);
    }
    vol.config = part.config.clone();
}

/// Serialize plates, object names, and part subtype/matrix as Bambu `model_settings.config`.
///
/// `object_ids[i]` is the 3MF resource id for `model.objects[i]` (`0` skips).
/// `volume_ids[i][j]` is the 3MF id of that object's j-th volume.
pub fn write(model: &Model, object_ids: &[u32], volume_ids: &[Vec<u32>]) -> String {
    let mut out = String::from("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<config>\n");
    for (i, obj) in model.objects.iter().enumerate() {
        let Some(&id) = object_ids.get(i) else {
            continue;
        };
        if id == 0 {
            continue;
        }
        out.push_str(&format!("  <object id=\"{id}\">\n"));
        out.push_str(&format!(
            "    <metadata key=\"name\" value=\"{}\"/>\n",
            xml_escape(&obj.name)
        ));
        let vols = obj.volumes_or_mesh();
        let ids = volume_ids.get(i).cloned().unwrap_or_default();
        for (j, vol) in vols.iter().enumerate() {
            let pid = ids.get(j).copied().filter(|n| *n != 0).unwrap_or(id);
            out.push_str(&format!(
                "    <part id=\"{pid}\" subtype=\"{}\">\n",
                vol.volume_type.as_str()
            ));
            out.push_str(&format!(
                "      <metadata key=\"name\" value=\"{}\"/>\n",
                xml_escape(&vol.name)
            ));
            out.push_str(&format!(
                "      <metadata key=\"matrix\" value=\"{}\"/>\n",
                matrix_string(vol.matrix)
            ));
            for (key, value) in &vol.config {
                out.push_str(&format!(
                    "      <metadata key=\"{}\" value=\"{}\"/>\n",
                    xml_escape(key),
                    xml_escape(value)
                ));
            }
            out.push_str("    </part>\n");
        }
        out.push_str("  </object>\n");
    }
    for (pi, plate) in model.plates.iter().enumerate() {
        let idx = pi + 1;
        out.push_str("  <plate>\n");
        out.push_str(&format!(
            "    <metadata key=\"plater_id\" value=\"{idx}\"/>\n"
        ));
        out.push_str(&format!(
            "    <metadata key=\"plater_name\" value=\"{}\"/>\n",
            xml_escape(&plate.name)
        ));
        let locked = if plate.locked { "true" } else { "false" };
        out.push_str(&format!(
            "    <metadata key=\"locked\" value=\"{locked}\"/>\n"
        ));
        for &oi in &plate.object_indices {
            let Some(&id) = object_ids.get(oi) else {
                continue;
            };
            if id == 0 {
                continue;
            }
            let inst_count = model
                .objects
                .get(oi)
                .map(|o| o.instances.len().max(1))
                .unwrap_or(1);
            for iid in 0..inst_count {
                out.push_str(&format!(
                    "    <model_instance>\n      <metadata key=\"object_id\" value=\"{id}\"/>\n      <metadata key=\"instance_id\" value=\"{iid}\"/>\n    </model_instance>\n"
                ));
            }
        }
        out.push_str("  </plate>\n");
    }
    out.push_str("</config>\n");
    out
}

/// Per-filament usage entry in `Metadata/slice_info.config`.
#[allow(dead_code)]
#[derive(Debug, Clone, PartialEq)]
pub struct SliceFilamentInfo {
    /// 1-based filament index.
    pub id: u32,
    pub tray_info_idx: String,
    pub filament_type: String,
    pub color: String,
    pub used_m: f64,
    pub used_g: f64,
    pub nozzle_diameter: f64,
}

/// Per-object entry in `Metadata/slice_info.config`.
#[allow(dead_code)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SliceObjectInfo {
    pub identify_id: u32,
    pub name: String,
    pub skipped: bool,
}

/// Metadata and G-code payload for one sliced plate in a `.gcode.3mf` archive.
#[allow(dead_code)]
#[derive(Debug, Clone, PartialEq)]
pub struct SlicedPlateInfo {
    /// 1-based plate index (`1` -> `Metadata/plate_1.gcode`).
    pub plate_index: usize,
    pub printer_model_id: String,
    pub nozzle_diameters: Vec<f64>,
    pub timelapse_type: i32,
    pub prediction_s: u64,
    pub weight_g: f64,
    pub support_used: bool,
    pub outside: bool,
    pub label_object_enabled: bool,
    pub filament_maps: Vec<i32>,
    pub objects: Vec<SliceObjectInfo>,
    pub filaments: Vec<SliceFilamentInfo>,
    pub gcode: String,
    pub thumbnail_png: Option<Vec<u8>>,
}

impl Default for SlicedPlateInfo {
    fn default() -> Self {
        Self {
            plate_index: 1,
            printer_model_id: String::new(),
            nozzle_diameters: vec![0.4],
            timelapse_type: 0,
            prediction_s: 0,
            weight_g: 0.0,
            support_used: false,
            outside: false,
            label_object_enabled: true,
            filament_maps: vec![1],
            objects: Vec::new(),
            filaments: Vec::new(),
            gcode: String::new(),
            thumbnail_png: None,
        }
    }
}

/// Serialize `Metadata/slice_info.config` matching Bambu Studio's XML schema.
#[allow(dead_code)]
pub fn write_slice_info_config(plates: &[SlicedPlateInfo]) -> String {
    let mut out = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <config>\n\
           <header>\n\
             <header_item key=\"X-BBL-Client-Type\" value=\"slicer\"/>\n\
             <header_item key=\"X-BBL-Client-Version\" value=\"02.09.02.99\"/>\n\
           </header>\n",
    );
    for plate in plates {
        let idx = plate.plate_index.max(1);
        let diameters = if plate.nozzle_diameters.is_empty() {
            "0.4".to_string()
        } else {
            plate
                .nozzle_diameters
                .iter()
                .map(|d| format!("{d:.2}"))
                .collect::<Vec<_>>()
                .join(",")
        };
        let maps = plate
            .filament_maps
            .iter()
            .map(i32::to_string)
            .collect::<Vec<_>>()
            .join(" ");
        out.push_str("  <plate>\n");
        out.push_str(&format!("    <metadata key=\"index\" value=\"{idx}\"/>\n"));
        out.push_str(&format!(
            "    <metadata key=\"printer_model_id\" value=\"{}\"/>\n",
            xml_escape(&plate.printer_model_id)
        ));
        out.push_str(&format!(
            "    <metadata key=\"nozzle_diameters\" value=\"{diameters}\"/>\n"
        ));
        out.push_str(&format!(
            "    <metadata key=\"timelapse_type\" value=\"{}\"/>\n",
            plate.timelapse_type
        ));
        out.push_str(&format!(
            "    <metadata key=\"prediction\" value=\"{}\"/>\n",
            plate.prediction_s
        ));
        out.push_str(&format!(
            "    <metadata key=\"weight\" value=\"{:.2}\"/>\n",
            plate.weight_g
        ));
        out.push_str(&format!(
            "    <metadata key=\"outside\" value=\"{}\"/>\n",
            plate.outside
        ));
        out.push_str(&format!(
            "    <metadata key=\"support_used\" value=\"{}\"/>\n",
            plate.support_used
        ));
        out.push_str(&format!(
            "    <metadata key=\"label_object_enabled\" value=\"{}\"/>\n",
            plate.label_object_enabled
        ));
        out.push_str(&format!(
            "    <metadata key=\"filament_maps\" value=\"{maps}\"/>\n"
        ));
        for obj in &plate.objects {
            out.push_str(&format!(
                "    <object identify_id=\"{}\" name=\"{}\" skipped=\"{}\" />\n",
                obj.identify_id,
                xml_escape(&obj.name),
                obj.skipped
            ));
        }
        for fil in &plate.filaments {
            let color = if fil.color.is_empty() {
                "#FFFFFF"
            } else {
                fil.color.as_str()
            };
            let ftype = if fil.filament_type.is_empty() {
                "PLA"
            } else {
                fil.filament_type.as_str()
            };
            let nozzle = if fil.nozzle_diameter > 0.0 {
                fil.nozzle_diameter
            } else {
                0.4
            };
            out.push_str(&format!(
                "    <filament id=\"{}\" tray_info_idx=\"{}\" type=\"{}\" color=\"{}\" used_m=\"{:.2}\" used_g=\"{:.2}\" nozzle_diameter=\"{:.2}\"/>\n",
                fil.id.max(1),
                xml_escape(&fil.tray_info_idx),
                xml_escape(ftype),
                xml_escape(color),
                fil.used_m,
                fil.used_g,
                nozzle
            ));
        }
        out.push_str("  </plate>\n");
    }
    out.push_str("</config>\n");
    out
}

/// Serialize `Metadata/model_settings.config`, optionally attaching `gcode_file`
/// and `thumbnail_file` metadata to plates present in `sliced_plates`.
#[allow(dead_code)]
pub fn write_with_sliced_plates(
    model: &Model,
    object_ids: &[u32],
    volume_ids: &[Vec<u32>],
    sliced_plates: &[SlicedPlateInfo],
) -> String {
    let mut base = write(model, object_ids, volume_ids);
    if sliced_plates.is_empty() {
        return base;
    }
    for sp in sliced_plates {
        let idx = sp.plate_index.max(1);
        let marker = format!("    <metadata key=\"plater_id\" value=\"{idx}\"/>\n");
        let mut extra = format!(
            "    <metadata key=\"gcode_file\" value=\"Metadata/plate_{idx}.gcode\"/>\n"
        );
        if sp.thumbnail_png.is_some() {
            extra.push_str(&format!(
                "    <metadata key=\"thumbnail_file\" value=\"Metadata/plate_{idx}.png\"/>\n"
            ));
        }
        if let Some(pos) = base.find(&marker) {
            let insert_at = pos + marker.len();
            base.insert_str(insert_at, &extra);
        }
    }
    base
}

/// Pure safe-Rust RFC 1321 MD5 digest formatted as 32 uppercase hex characters
/// (Bambu `Metadata/plate_N.gcode.md5` format).
#[allow(dead_code)]
pub fn gcode_md5_hex(data: &[u8]) -> String {
    const S: [u32; 64] = [
        7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20, 5,
        9, 14, 20, 5, 9, 14, 20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 6, 10,
        15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
    ];
    const K: [u32; 64] = [
        0xd76aa478, 0xe8c7b756, 0x242070db, 0xc1bdceee, 0xf57c0faf, 0x4787c62a, 0xa8304613,
        0xfd469501, 0x698098d8, 0x8b44f7af, 0xffff5bb1, 0x895cd7be, 0x6b901122, 0xfd987193,
        0xa679438e, 0x49b40821, 0xf61e2562, 0xc040b340, 0x265e5a51, 0xe9b6c7aa, 0xd62f105d,
        0x02441453, 0xd8a1e681, 0xe7d3fbc8, 0x21e1cde6, 0xc33707d6, 0xf4d50d87, 0x455a14ed,
        0xa9e3e905, 0xfcefa3f8, 0x676f02d9, 0x8d2a4c8a, 0xfffa3942, 0x8771f681, 0x6d9d6122,
        0xfde5380c, 0xa4beea44, 0x4bdecfa9, 0xf6bb4b60, 0xbebfbc70, 0x289b7ec6, 0xeaa127fa,
        0xd4ef3085, 0x04881d05, 0xd9d4d039, 0xe6db99e5, 0x1fa27cf8, 0xc4ac5665, 0xf4292244,
        0x432aff97, 0xab9423a7, 0xfc93a039, 0x655b59c3, 0x8f0ccc92, 0xffeff47d, 0x85845dd1,
        0x6fa87e4f, 0xfe2ce6e0, 0xa3014314, 0x4e0811a1, 0xf7537e82, 0xbd3af235, 0x2ad7d2bb,
        0xeb86d391,
    ];

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut padded = Vec::with_capacity(data.len() + 72);
    padded.extend_from_slice(data);
    padded.push(0x80);
    while padded.len() % 64 != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_le_bytes());

    let mut a0: u32 = 0x67452301;
    let mut b0: u32 = 0xefcdab89;
    let mut c0: u32 = 0x98badcfe;
    let mut d0: u32 = 0x10325476;

    for chunk in padded.chunks_exact(64) {
        let mut m = [0u32; 16];
        for (i, word) in chunk.chunks_exact(4).enumerate() {
            m[i] = u32::from_le_bytes([word[0], word[1], word[2], word[3]]);
        }
        let (mut a, mut b, mut c, mut d) = (a0, b0, c0, d0);
        for i in 0..64 {
            let (f, g) = match i {
                0..=15 => ((b & c) | ((!b) & d), i),
                16..=31 => ((d & b) | ((!d) & c), (5 * i + 1) % 16),
                32..=47 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | (!d)), (7 * i) % 16),
            };
            let temp = d;
            d = c;
            c = b;
            let sum = a.wrapping_add(f).wrapping_add(K[i]).wrapping_add(m[g]);
            b = b.wrapping_add(sum.rotate_left(S[i]));
            a = temp;
        }
        a0 = a0.wrapping_add(a);
        b0 = b0.wrapping_add(b);
        c0 = c0.wrapping_add(c);
        d0 = d0.wrapping_add(d);
    }

    let mut digest = [0u8; 16];
    digest[0..4].copy_from_slice(&a0.to_le_bytes());
    digest[4..8].copy_from_slice(&b0.to_le_bytes());
    digest[8..12].copy_from_slice(&c0.to_le_bytes());
    digest[12..16].copy_from_slice(&d0.to_le_bytes());
    let mut hex = String::with_capacity(32);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(hex, "{byte:02X}");
    }
    hex
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// Eigen/Bambu row-major 4×4 (`transform3d_from_string`).
fn matrix_string(m: Mat4) -> String {
    let a = m.to_cols_array();
    format!(
        "{} {} {} {} {} {} {} {} {} {} {} {} {} {} {} {}",
        a[0],
        a[4],
        a[8],
        a[12],
        a[1],
        a[5],
        a[9],
        a[13],
        a[2],
        a[6],
        a[10],
        a[14],
        a[3],
        a[7],
        a[11],
        a[15]
    )
}

/// Parse the 16-number row-major matrix used in `metadata key="matrix"`.
pub fn parse_matrix(s: &str) -> Mat4 {
    let nums: Vec<f32> = s
        .split_whitespace()
        .filter_map(|t| t.parse().ok())
        .collect();
    if nums.len() != 16 {
        return Mat4::IDENTITY;
    }
    Mat4::from_cols(
        glam::Vec4::new(nums[0], nums[4], nums[8], nums[12]),
        glam::Vec4::new(nums[1], nums[5], nums[9], nums[13]),
        glam::Vec4::new(nums[2], nums[6], nums[10], nums[14]),
        glam::Vec4::new(nums[3], nums[7], nums[11], nums[15]),
    )
}

struct ParsedSettings {
    names: BTreeMap<u32, String>,
    /// C++ object-level process keys (`wall_loops`, `sparse_infill_density`, …).
    object_config: BTreeMap<u32, BTreeMap<String, String>>,
    parts: BTreeMap<u32, Vec<PartRec>>,
    plates: Vec<PlateRec>,
}

fn parse(xml: &str) -> Result<ParsedSettings, IoError> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);
    let mut buf = Vec::new();
    let mut ctx = Ctx::Root;
    let mut names = BTreeMap::new();
    let mut object_config: BTreeMap<u32, BTreeMap<String, String>> = BTreeMap::new();
    let mut parts: BTreeMap<u32, Vec<PartRec>> = BTreeMap::new();
    let mut plates = Vec::new();
    let mut plate = PlateRec::default();
    let mut inst = InstanceRec::default();
    let mut part = PartRec::default();
    let mut object_id = 0u32;

    loop {
        match reader.read_event_into(&mut buf)? {
            Event::Start(e) => {
                let local = e.local_name();
                match local.as_ref() {
                    b"object" => {
                        object_id = attr_u32(&e, b"id");
                        ctx = Ctx::Object;
                    }
                    b"part" | b"volume" => {
                        part = PartRec {
                            id: attr_u32(&e, b"id"),
                            subtype: VolumeType::from_subtype(
                                attr(&e, b"subtype").as_deref().unwrap_or(""),
                            ),
                            ..PartRec::default()
                        };
                        ctx = Ctx::Part;
                    }
                    b"plate" => {
                        plate = PlateRec::default();
                        ctx = Ctx::Plate;
                    }
                    b"model_instance" => {
                        inst = InstanceRec::default();
                        ctx = Ctx::Instance;
                    }
                    b"assemble" | b"assemble_item" | b"filament" | b"mixed_filament"
                    | b"nozzle" | b"ams" => {
                        ctx = Ctx::Skip;
                    }
                    b"metadata" => {
                        apply_metadata(
                            ctx,
                            &e,
                            MetaSink {
                                object_id,
                                names: &mut names,
                                object_config: &mut object_config,
                                plate: &mut plate,
                                inst: &mut inst,
                                part: &mut part,
                            },
                        );
                    }
                    _ => {}
                }
            }
            Event::Empty(e) => {
                let local = e.local_name();
                if local.as_ref() == b"metadata" {
                    apply_metadata(
                        ctx,
                        &e,
                        MetaSink {
                            object_id,
                            names: &mut names,
                            object_config: &mut object_config,
                            plate: &mut plate,
                            inst: &mut inst,
                            part: &mut part,
                        },
                    );
                }
            }
            Event::End(e) => {
                let local = e.local_name();
                match local.as_ref() {
                    b"object" => {
                        ctx = Ctx::Root;
                    }
                    b"part" | b"volume" => {
                        parts
                            .entry(object_id)
                            .or_default()
                            .push(std::mem::take(&mut part));
                        ctx = Ctx::Object;
                    }
                    b"assemble" | b"assemble_item" | b"filament" | b"mixed_filament"
                    | b"nozzle" | b"ams" => {
                        ctx = Ctx::Root;
                    }
                    b"plate" => {
                        if plate.index <= 0 {
                            plate.index = (plates.len() as i32) + 1;
                        }
                        plates.push(std::mem::take(&mut plate));
                        ctx = Ctx::Root;
                    }
                    b"model_instance" => {
                        plate.instances.push((inst.object_id, inst.instance_id));
                        ctx = Ctx::Plate;
                    }
                    _ => {}
                }
            }
            Event::Eof => break,
            _ => {}
        }
        buf.clear();
    }

    plates.sort_by_key(|p| p.index);
    Ok(ParsedSettings {
        names,
        object_config,
        parts,
        plates,
    })
}

struct MetaSink<'a> {
    object_id: u32,
    names: &'a mut BTreeMap<u32, String>,
    object_config: &'a mut BTreeMap<u32, BTreeMap<String, String>>,
    plate: &'a mut PlateRec,
    inst: &'a mut InstanceRec,
    part: &'a mut PartRec,
}

fn apply_metadata(ctx: Ctx, e: &quick_xml::events::BytesStart<'_>, sink: MetaSink<'_>) {
    match ctx {
        Ctx::Object => apply_object_meta(sink.object_id, e, sink.names, sink.object_config),
        Ctx::Part => apply_part_meta(sink.part, e),
        Ctx::Plate => apply_plate_meta(sink.plate, e),
        Ctx::Instance => apply_instance_meta(sink.inst, e),
        Ctx::Root | Ctx::Skip => {}
    }
}

fn apply_object_meta(
    object_id: u32,
    e: &quick_xml::events::BytesStart<'_>,
    names: &mut BTreeMap<u32, String>,
    object_config: &mut BTreeMap<u32, BTreeMap<String, String>>,
) {
    let Some(key) = attr(e, b"key") else {
        return;
    };
    let Some(value) = attr(e, b"value") else {
        return;
    };
    if key == "name" {
        names.insert(object_id, value);
        return;
    }
    object_config
        .entry(object_id)
        .or_default()
        .insert(key, value);
}

fn apply_part_meta(part: &mut PartRec, e: &quick_xml::events::BytesStart<'_>) {
    let Some(key) = attr(e, b"key") else {
        return;
    };
    let Some(value) = attr(e, b"value") else {
        return;
    };
    match key.as_str() {
        "name" => part.name = value,
        "matrix" => part.matrix = parse_matrix(&value),
        "volume_type" | "part_type" => part.subtype = VolumeType::from_subtype(&value),
        "mesh_shared" | "source_file" | "source_object_id" | "source_volume_id"
        | "source_offset_x" | "source_offset_y" | "source_offset_z" | "source_in_inches"
        | "source_in_meters" => {}
        _ => {
            part.config.insert(key, value);
        }
    }
}

fn apply_plate_meta(plate: &mut PlateRec, e: &quick_xml::events::BytesStart<'_>) {
    let Some(key) = attr(e, b"key") else {
        return;
    };
    let Some(value) = attr(e, b"value") else {
        return;
    };
    match key.as_str() {
        "plater_id" => {
            if let Ok(n) = value.parse() {
                plate.index = n;
            }
        }
        "plater_name" => plate.name = value,
        "locked" => {
            plate.locked = value.eq_ignore_ascii_case("true") || value == "1";
        }
        _ => {}
    }
}

fn apply_instance_meta(inst: &mut InstanceRec, e: &quick_xml::events::BytesStart<'_>) {
    let Some(key) = attr(e, b"key") else {
        return;
    };
    let Some(value) = attr(e, b"value") else {
        return;
    };
    match key.as_str() {
        "object_id" => {
            if let Ok(n) = value.parse() {
                inst.object_id = n;
            }
        }
        "instance_id" => {
            if let Ok(n) = value.parse() {
                inst.instance_id = n;
            }
        }
        _ => {}
    }
}

fn attr(e: &quick_xml::events::BytesStart<'_>, key: &[u8]) -> Option<String> {
    e.try_get_attribute(key)
        .ok()
        .flatten()
        .and_then(|a| String::from_utf8(a.value.into_owned()).ok())
}

fn attr_u32(e: &quick_xml::events::BytesStart<'_>, key: &[u8]) -> u32 {
    attr(e, key).and_then(|s| s.parse().ok()).unwrap_or(0)
}
