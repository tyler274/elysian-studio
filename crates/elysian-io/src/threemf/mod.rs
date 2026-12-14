//! Core 3MF mesh import (`3D/3dmodel.model`) plus Bambu plates and parts.
//!
//! Geometry, units, build-item transforms, and component assemblies
//! (`p:path` into `3D/Objects/*.model`). When
//! `Metadata/model_settings.config` is present, object names, plates, part
//! subtype, and volume matrices are applied. `Metadata/project_settings.config`
//! carries process settings. Writers emit both files so plates, parts, and
//! settings round-trip. Triangle `paint_supports` / `paint_seam` /
//! `paint_fuzzy_skin` are applied; `paint_color` splits AMS regions at slice time.

mod flatten;
mod parse;
mod write;
mod xml;
mod zip;

#[cfg(test)]
mod tests;

use std::io::Cursor;
use std::path::Path;
use std::time::Instant;

use elysian_geom::TriangleMesh;
use elysian_model::Model;

use crate::IoError;

use self::write::{model_xml_from_model, model_xml_from_model_with_meta};

/// Project-level metadata serialized as `<metadata name="...">` inside
/// `3D/3dmodel.model`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProjectMeta3mf {
    pub title: String,
    pub author: String,
    pub description: String,
    pub license: String,
    pub notes: String,
}

/// Filament slot definition persisted inside a `.3mf` project archive.
#[derive(Debug, Clone, PartialEq)]
pub struct ProjectFilamentSlot {
    /// 1-based filament slot index.
    pub id: u8,
    pub name: String,
    pub material: String,
    /// Hex color string (`#RRGGBB` or `#RRGGBBAA`).
    pub color: String,
    pub ams_unit: Option<u8>,
    pub ams_slot: Option<u8>,
    pub nozzle_temp_c: Option<f64>,
    pub bed_temp_c: Option<f64>,
    pub flow_ratio: Option<f64>,
}

/// Complete lossless 3MF project bundle returned by [`load_project_3mf`].
#[derive(Debug, Clone)]
pub struct LoadedProject3mf {
    pub model: Model,
    pub meta: ProjectMeta3mf,
    pub filament_slots: Vec<ProjectFilamentSlot>,
    pub thumbnail_png: Option<Vec<u8>>,
}

#[cfg(test)]
pub(crate) use xml::CORE_NS;
#[cfg(test)]
pub(crate) use zip::{MODEL_PATH, MODEL_SETTINGS_PATH, PROJECT_SETTINGS_PATH};

#[allow(unused_imports)]
pub use crate::bbs::{
    gcode_md5_hex, write_slice_info_config, SliceFilamentInfo, SliceObjectInfo, SlicedPlateInfo,
};
pub use zip::{read_3mf_thumbnail, read_3mf_thumbnail_bytes, LoadStage, LoadTimings};

pub fn load_3mf(path: impl AsRef<Path>) -> Result<Model, IoError> {
    load_3mf_timed(path).map(|(model, _)| model)
}

/// Timed 3MF open used by `elysian-cli open-timing`. Opens the zip from a file
/// handle (no extra full-file copy).
pub fn load_3mf_timed(path: impl AsRef<Path>) -> Result<(Model, LoadTimings), IoError> {
    load_3mf_with_progress(path, |_| {})
}

/// Timed 3MF open with stage callbacks for a progress UI.
pub fn load_3mf_with_progress(
    path: impl AsRef<Path>,
    mut progress: impl FnMut(LoadStage),
) -> Result<(Model, LoadTimings), IoError> {
    progress(LoadStage::OpenArchive);
    let t = Instant::now();
    let file = std::fs::File::open(path.as_ref())?;
    let open_ms = t.elapsed().as_millis();
    zip::load_package_seek_progress(file, open_ms, progress)
}

pub fn load_3mf_bytes(bytes: &[u8]) -> Result<Model, IoError> {
    load_3mf_bytes_with_progress(bytes, |_| {})
}

pub fn load_3mf_bytes_with_progress(
    bytes: &[u8],
    mut progress: impl FnMut(LoadStage),
) -> Result<Model, IoError> {
    progress(LoadStage::OpenArchive);
    zip::load_package_seek_progress(Cursor::new(bytes), 0, progress).map(|(model, _)| model)
}

/// Pack a single mesh as a Bambu 3MF (geometry + one plate).
pub fn write_3mf_bytes(name: &str, mesh: &TriangleMesh) -> Result<Vec<u8>, IoError> {
    write_model_3mf_bytes(&Model::from_mesh(name, mesh.clone()))
}

pub fn write_3mf(path: impl AsRef<Path>, name: &str, mesh: &TriangleMesh) -> Result<(), IoError> {
    std::fs::write(path, write_3mf_bytes(name, mesh)?)?;
    Ok(())
}

pub fn load_project_3mf(path: impl AsRef<Path>) -> Result<LoadedProject3mf, IoError> {
    load_project_3mf_with_progress(path, |_| {}).map(|(proj, _)| proj)
}

pub fn load_project_3mf_with_progress(
    path: impl AsRef<Path>,
    mut progress: impl FnMut(LoadStage),
) -> Result<(LoadedProject3mf, LoadTimings), IoError> {
    progress(LoadStage::OpenArchive);
    let t = Instant::now();
    let file = std::fs::File::open(path.as_ref())?;
    let open_ms = t.elapsed().as_millis();
    zip::load_project_package_seek_progress(file, open_ms, progress)
}

pub fn load_project_3mf_bytes(bytes: &[u8]) -> Result<LoadedProject3mf, IoError> {
    zip::load_project_package_seek_progress(Cursor::new(bytes), 0, |_| {}).map(|(proj, _)| proj)
}

/// Pack a [`Model`] with `Metadata/model_settings.config`, `Metadata/project_settings.config`,
/// `3D/3dmodel.model` `<metadata>` (`ProjectMeta3mf` + `filament_slots`), non-destructive
/// `<item transform="..."/>` matrices, and optional `Metadata/plate_1.png` thumbnail.
pub fn write_project_3mf_bytes(
    model: &Model,
    meta: &ProjectMeta3mf,
    filament_slots: &[ProjectFilamentSlot],
    thumbnail_png: Option<&[u8]>,
) -> Result<Vec<u8>, IoError> {
    let exported = model_xml_from_model_with_meta(model, meta, filament_slots)?;
    let settings = crate::bbs::write(model, &exported.object_ids, &exported.volume_ids);
    let project = if let Some(slice) = &model.settings {
        Some(
            elysian_config::project_settings_json(slice)
                .map_err(|err| IoError::Message(err.to_string()))?,
        )
    } else {
        None
    };
    let layer_heights = zip::format_layer_heights_profile_txt(model);
    zip::write_package_with_thumbnail(
        &exported.xml,
        &settings,
        project.as_deref(),
        layer_heights.as_deref(),
        thumbnail_png,
    )
}

pub fn write_project_3mf(
    path: impl AsRef<Path>,
    model: &Model,
    meta: &ProjectMeta3mf,
    filament_slots: &[ProjectFilamentSlot],
    thumbnail_png: Option<&[u8]>,
) -> Result<(), IoError> {
    std::fs::write(
        path,
        write_project_3mf_bytes(model, meta, filament_slots, thumbnail_png)?,
    )?;
    Ok(())
}

/// Pack a [`Model`] with `Metadata/model_settings.config` so plates round-trip.
pub fn write_model_3mf_bytes(model: &Model) -> Result<Vec<u8>, IoError> {
    write_model_3mf_bytes_with_thumbnail(model, None)
}

pub fn write_model_3mf_bytes_with_thumbnail(
    model: &Model,
    thumbnail_png: Option<&[u8]>,
) -> Result<Vec<u8>, IoError> {
    write_project_3mf_bytes(model, &ProjectMeta3mf::default(), &[], thumbnail_png)
}

pub fn write_model_3mf(path: impl AsRef<Path>, model: &Model) -> Result<(), IoError> {
    std::fs::write(path, write_model_3mf_bytes(model)?)?;
    Ok(())
}

/// Pack a multi-plate sliced `.gcode.3mf` archive with full Bambu metadata:
/// `Metadata/slice_info.config`, `Metadata/plate_N.gcode`, `Metadata/plate_N.gcode.md5`,
/// `Metadata/project_settings.config`, `Metadata/model_settings.config`, and optional
/// `Metadata/plate_N.png` thumbnails.
#[allow(dead_code)]
pub fn write_sliced_3mf_bytes(
    model: Option<&Model>,
    settings: Option<&elysian_config::SliceSettings>,
    plates: &[SlicedPlateInfo],
) -> Result<Vec<u8>, IoError> {
    if plates.is_empty() {
        return Err(IoError::Message(
            "sliced 3MF requires at least one plate".into(),
        ));
    }
    let (model_xml, settings_xml) = if let Some(m) = model {
        let exported = model_xml_from_model(m)?;
        let ms = crate::bbs::write_with_sliced_plates(
            m,
            &exported.object_ids,
            &exported.volume_ids,
            plates,
        );
        (Some(exported.xml), Some(ms))
    } else {
        (None, None)
    };
    let effective_settings = settings.or_else(|| model.and_then(|m| m.settings.as_ref()));
    let project_json = match effective_settings {
        Some(s) => Some(
            elysian_config::project_settings_json(s)
                .map_err(|err| IoError::Message(err.to_string()))?,
        ),
        None => None,
    };
    let slice_info = write_slice_info_config(plates);
    zip::write_sliced_package(
        model_xml.as_deref(),
        settings_xml.as_deref(),
        project_json.as_deref(),
        &slice_info,
        plates,
    )
}

#[allow(dead_code)]
pub fn write_sliced_3mf(
    path: impl AsRef<Path>,
    model: Option<&Model>,
    settings: Option<&elysian_config::SliceSettings>,
    plates: &[SlicedPlateInfo],
) -> Result<(), IoError> {
    std::fs::write(path, write_sliced_3mf_bytes(model, settings, plates)?)?;
    Ok(())
}
