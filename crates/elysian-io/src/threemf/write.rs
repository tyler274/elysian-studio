//! [`Model`] → core 3MF `3dmodel.model` XML with non-destructive `<item transform>`
//! matrices and `<metadata>` project & filament-slot tags.

use elysian_geom::TriangleMesh;
use elysian_model::{Instance, Model, ModelVolume};
use glam::Vec3;

use super::xml::{format_transform, xml_escape, CORE_NS};
use super::{ProjectFilamentSlot, ProjectMeta3mf};
use crate::IoError;

pub(super) struct ModelXml {
    pub xml: String,
    pub object_ids: Vec<u32>,
    pub volume_ids: Vec<Vec<u32>>,
}

pub(super) fn model_xml_from_model(model: &Model) -> Result<ModelXml, IoError> {
    model_xml_from_model_with_meta(model, &ProjectMeta3mf::default(), &[])
}

pub(super) fn model_xml_from_model_with_meta(
    model: &Model,
    meta: &ProjectMeta3mf,
    filament_slots: &[ProjectFilamentSlot],
) -> Result<ModelXml, IoError> {
    let mut ids = vec![0u32; model.objects.len()];
    let mut volume_ids = vec![Vec::new(); model.objects.len()];
    let mut next = 1u32;
    let mut metadata_xml = String::new();
    let mut resources = String::new();
    let mut build = String::new();

    push_meta(&mut metadata_xml, "Application", "ElysianStudio");
    push_meta(&mut metadata_xml, "Title", &meta.title);
    push_meta(&mut metadata_xml, "Designer", &meta.author);
    push_meta(&mut metadata_xml, "Description", &meta.description);
    push_meta(&mut metadata_xml, "License", &meta.license);
    push_meta(&mut metadata_xml, "Notes", &meta.notes);

    if !filament_slots.is_empty() {
        push_meta(
            &mut metadata_xml,
            "ElysianFilamentCount",
            &filament_slots.len().to_string(),
        );
        for (i, slot) in filament_slots.iter().enumerate() {
            let k = i + 1;
            push_meta(
                &mut metadata_xml,
                &format!("ElysianFilament_{k}_Id"),
                &slot.id.max(1).to_string(),
            );
            push_meta(
                &mut metadata_xml,
                &format!("ElysianFilament_{k}_Name"),
                &slot.name,
            );
            push_meta(
                &mut metadata_xml,
                &format!("ElysianFilament_{k}_Material"),
                &slot.material,
            );
            push_meta(
                &mut metadata_xml,
                &format!("ElysianFilament_{k}_Color"),
                &slot.color,
            );
            if let Some(u) = slot.ams_unit {
                push_meta(
                    &mut metadata_xml,
                    &format!("ElysianFilament_{k}_AmsUnit"),
                    &u.to_string(),
                );
            }
            if let Some(s) = slot.ams_slot {
                push_meta(
                    &mut metadata_xml,
                    &format!("ElysianFilament_{k}_AmsSlot"),
                    &s.to_string(),
                );
            }
            if let Some(t) = slot.nozzle_temp_c {
                push_meta(
                    &mut metadata_xml,
                    &format!("ElysianFilament_{k}_NozzleTemp"),
                    &format!("{t}"),
                );
            }
            if let Some(t) = slot.bed_temp_c {
                push_meta(
                    &mut metadata_xml,
                    &format!("ElysianFilament_{k}_BedTemp"),
                    &format!("{t}"),
                );
            }
            if let Some(f) = slot.flow_ratio {
                push_meta(
                    &mut metadata_xml,
                    &format!("ElysianFilament_{k}_FlowRatio"),
                    &format!("{f}"),
                );
            }
        }
    }

    for (i, obj) in model.objects.iter().enumerate() {
        let vols = obj.volumes_or_mesh();
        if vols.iter().all(|v| v.mesh.indices.is_empty()) {
            continue;
        }
        let pivot = obj
            .printable_mesh()
            .aabb()
            .or_else(|| vols.first().and_then(|v| v.mesh.aabb()))
            .map(|a| (a.min + a.max) * 0.5)
            .unwrap_or(Vec3::ZERO);

        let build_obj_id = if vols.len() <= 1 {
            let vol = vols.first().expect("non-empty volumes");
            let id = next;
            next += 1;
            ids[i] = id;
            volume_ids[i] = vec![id];
            push_mesh_object(&mut resources, id, &vol.name, &vol.mesh, Some(vol));
            id
        } else {
            let mut child_ids = Vec::with_capacity(vols.len());
            for vol in &vols {
                if vol.mesh.indices.is_empty() {
                    child_ids.push(0);
                    continue;
                }
                let id = next;
                next += 1;
                child_ids.push(id);
                push_mesh_object(&mut resources, id, &vol.name, &vol.mesh, Some(vol));
            }
            let parent = next;
            next += 1;
            ids[i] = parent;
            volume_ids[i] = child_ids.clone();
            resources.push_str(&format!(
                "    <object id=\"{parent}\" type=\"model\" name=\"{}\">\n      <components>\n",
                xml_escape(&obj.name)
            ));
            for cid in child_ids {
                if cid != 0 {
                    resources.push_str(&format!(
                        "        <component objectid=\"{cid}\" transform=\"1 0 0 0 1 0 0 0 1 0 0 0\"/>\n"
                    ));
                }
            }
            resources.push_str("      </components>\n    </object>\n");
            parent
        };

        let instances: &[Instance] = if obj.instances.is_empty() {
            &[Instance::default()]
        } else {
            &obj.instances
        };
        for inst in instances {
            if inst.is_identity() {
                build.push_str(&format!("    <item objectid=\"{build_obj_id}\"/>\n"));
            } else {
                let xf = format_transform(inst.transform_matrix(pivot));
                build.push_str(&format!(
                    "    <item objectid=\"{build_obj_id}\" transform=\"{xf}\"/>\n"
                ));
            }
        }
    }
    if next == 1 {
        return Err(IoError::Message("model contains no triangles".into()));
    }
    let xml = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<model unit=\"millimeter\" xml:lang=\"en-US\" xmlns=\"{CORE_NS}\">\n{metadata_xml}  <resources>\n{resources}  </resources>\n  <build>\n{build}  </build>\n</model>\n"
    );
    Ok(ModelXml {
        xml,
        object_ids: ids,
        volume_ids,
    })
}

fn push_meta(out: &mut String, name: &str, value: &str) {
    if value.is_empty() {
        return;
    }
    out.push_str(&format!(
        "  <metadata name=\"{}\">{}</metadata>\n",
        xml_escape(name),
        xml_escape(value)
    ));
}

fn push_mesh_object(
    resources: &mut String,
    id: u32,
    name: &str,
    mesh: &TriangleMesh,
    vol: Option<&ModelVolume>,
) {
    resources.push_str(&format!(
        "    <object id=\"{id}\" type=\"model\" name=\"{}\">\n      <mesh>\n        <vertices>\n",
        xml_escape(name)
    ));
    for v in &mesh.vertices {
        resources.push_str(&format!(
            "          <vertex x=\"{}\" y=\"{}\" z=\"{}\"/>\n",
            v.x, v.y, v.z
        ));
    }
    resources.push_str("        </vertices>\n        <triangles>\n");
    for (i, idx) in mesh.indices.iter().enumerate() {
        resources.push_str(&format!(
            "          <triangle v1=\"{}\" v2=\"{}\" v3=\"{}\"",
            idx[0], idx[1], idx[2]
        ));
        if let Some(vol) = vol {
            push_paint_attr(
                resources,
                "paint_supports",
                vol.triangle_support.get(i).and_then(|p| p.as_hex()),
            );
            push_paint_attr(
                resources,
                "paint_seam",
                vol.triangle_seam.get(i).and_then(|p| p.as_hex()),
            );
            push_paint_attr(
                resources,
                "paint_fuzzy_skin",
                vol.triangle_fuzzy_skin.get(i).and_then(|p| p.as_hex()),
            );
            if let Some(hex) = vol.triangle_color.get(i).filter(|s| !s.is_empty()) {
                resources.push_str(&format!(" paint_color=\"{}\"", xml_escape(hex)));
            }
        }
        resources.push_str("/>\n");
    }
    resources.push_str("        </triangles>\n      </mesh>\n    </object>\n");
}

fn push_paint_attr(resources: &mut String, name: &str, hex: Option<&str>) {
    if let Some(hex) = hex {
        resources.push_str(&format!(" {name}=\"{hex}\""));
    }
}
