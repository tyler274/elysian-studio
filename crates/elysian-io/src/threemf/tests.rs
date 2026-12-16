use std::io::{Cursor, Read, Write};

use elysian_geom::TriangleMesh;
use elysian_model::{Model, ModelObject, ModelVolume, PartPlate, TrianglePaint};
use glam::Vec3;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

use super::{
    load_3mf_bytes, load_3mf_bytes_with_progress, write_3mf_bytes, write_model_3mf_bytes, CORE_NS,
    MODEL_PATH, MODEL_SETTINGS_PATH, PROJECT_SETTINGS_PATH,
};

fn cube_xml(unit: &str, extra_item_transform: &str) -> String {
    let item = if extra_item_transform.is_empty() {
        r#"<item objectid="1"/>"#.into()
    } else {
        format!(r#"<item objectid="1" transform="{extra_item_transform}"/>"#)
    };
    format!(
        r#"<?xml version="1.0"?>
<model unit="{unit}" xmlns="{CORE_NS}">
  <resources>
<object id="1" name="cube" type="model">
  <mesh>
    <vertices>
      <vertex x="0" y="0" z="0"/>
      <vertex x="20" y="0" z="0"/>
      <vertex x="20" y="20" z="0"/>
      <vertex x="0" y="20" z="0"/>
      <vertex x="0" y="0" z="20"/>
      <vertex x="20" y="0" z="20"/>
      <vertex x="20" y="20" z="20"/>
      <vertex x="0" y="20" z="20"/>
    </vertices>
    <triangles>
      <triangle v1="0" v2="1" v3="2"/>
      <triangle v1="0" v2="2" v3="3"/>
      <triangle v1="4" v2="6" v3="5"/>
      <triangle v1="4" v2="7" v3="6"/>
      <triangle v1="0" v2="4" v3="5"/>
      <triangle v1="0" v2="5" v3="1"/>
      <triangle v1="2" v2="6" v3="7"/>
      <triangle v1="2" v2="7" v3="3"/>
      <triangle v1="0" v2="3" v3="7"/>
      <triangle v1="0" v2="7" v3="4"/>
      <triangle v1="1" v2="5" v3="6"/>
      <triangle v1="1" v2="6" v3="2"/>
    </triangles>
  </mesh>
</object>
  </resources>
  <build>{item}</build>
</model>"#
    )
}

fn pack_xml(xml: &str) -> Vec<u8> {
    let mut cursor = Cursor::new(Vec::new());
    {
        let mut zip = ZipWriter::new(&mut cursor);
        let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
        zip.start_file(MODEL_PATH, opts).unwrap();
        zip.write_all(xml.as_bytes()).unwrap();
        zip.finish().unwrap();
    }
    cursor.into_inner()
}

#[test]
fn loads_cube_mesh() {
    let model = load_3mf_bytes(&pack_xml(&cube_xml("millimeter", ""))).unwrap();
    let mesh = model.merged_mesh().unwrap();
    assert_eq!(mesh.indices.len(), 12);
    let aabb = mesh.aabb().unwrap();
    assert!((aabb.size() - Vec3::splat(20.0)).length() < 1e-4);
}

#[test]
fn microns_convert_to_mm() {
    let xml = cube_xml("micron", "")
        .replace("x=\"20\"", "x=\"20000\"")
        .replace("y=\"20\"", "y=\"20000\"")
        .replace("z=\"20\"", "z=\"20000\"");
    let model = load_3mf_bytes(&pack_xml(&xml)).unwrap();
    let aabb = model.merged_mesh().unwrap().aabb().unwrap();
    assert!((aabb.size() - Vec3::splat(20.0)).length() < 1e-3);
}

#[test]
fn build_item_translation() {
    // Identity 3×3 plus translation (10, 0, 0).
    let xf = "1 0 0 0 1 0 0 0 1 10 0 0";
    let model = load_3mf_bytes(&pack_xml(&cube_xml("millimeter", xf))).unwrap();
    let aabb = model.merged_mesh().unwrap().aabb().unwrap();
    assert!((aabb.min.x - 10.0).abs() < 1e-4, "min.x={}", aabb.min.x);
    assert!((aabb.max.x - 30.0).abs() < 1e-4, "max.x={}", aabb.max.x);
}

#[test]
fn component_assembly() {
    let xml = format!(
        r#"<?xml version="1.0"?>
<model unit="millimeter" xmlns="{CORE_NS}">
  <resources>
<object id="1" name="part" type="model">
  <mesh>
    <vertices>
      <vertex x="0" y="0" z="0"/>
      <vertex x="1" y="0" z="0"/>
      <vertex x="0" y="1" z="0"/>
    </vertices>
    <triangles>
      <triangle v1="0" v2="1" v3="2"/>
    </triangles>
  </mesh>
</object>
<object id="2" name="asm" type="model">
  <components>
    <component objectid="1" transform="1 0 0 0 1 0 0 0 1 5 0 0"/>
  </components>
</object>
  </resources>
  <build>
<item objectid="2"/>
  </build>
</model>"#
    );
    let model = load_3mf_bytes(&pack_xml(&xml)).unwrap();
    let mesh = model.merged_mesh().unwrap();
    assert_eq!(mesh.indices.len(), 1);
    let xs: Vec<f32> = mesh.vertices.iter().map(|v| v.x).collect();
    assert!(xs.iter().any(|x| (*x - 5.0).abs() < 1e-4));
    assert!(xs.iter().any(|x| (*x - 6.0).abs() < 1e-4));
}

#[test]
fn production_ppath_loads_nested_model() {
    let child = format!(
        r#"<?xml version="1.0"?>
<model unit="millimeter" xmlns="{CORE_NS}">
  <resources>
{}
  </resources>
  <build></build>
</model>"#,
        cube_mesh_xml(1, "part", 10.0, Vec3::ZERO),
    );
    let parent = format!(
        r#"<?xml version="1.0"?>
<model unit="millimeter" xmlns="{CORE_NS}" xmlns:p="http://schemas.microsoft.com/3dmanufacturing/production/2015/06">
  <resources>
<object id="9" name="asm" type="model">
  <components>
    <component p:path="/3D/Objects/object_2.model" objectid="1" transform="1 0 0 0 1 0 0 0 1 5 0 0"/>
  </components>
</object>
  </resources>
  <build>
<item objectid="9"/>
  </build>
</model>"#
    );
    let bytes = pack_files(&[(MODEL_PATH, &parent), ("3D/Objects/object_2.model", &child)]);
    let model = load_3mf_bytes(&bytes).unwrap();
    assert_eq!(model.objects.len(), 1);
    assert_eq!(model.objects[0].volumes.len(), 1);
    let mesh = model.merged_mesh().unwrap();
    assert_eq!(mesh.indices.len(), 12);
    let aabb = mesh.aabb().unwrap();
    assert!((aabb.min.x - 5.0).abs() < 1e-3, "min.x={}", aabb.min.x);
    assert!((aabb.max.x - 15.0).abs() < 1e-3, "max.x={}", aabb.max.x);
}

#[test]
fn write_roundtrip_matches_cube() {
    let src = TriangleMesh::cube(20.0);
    let bytes = write_3mf_bytes("cube", &src).unwrap();
    {
        let mut zip = ZipArchive::new(Cursor::new(bytes.as_slice())).unwrap();
        assert!(
            zip.by_name(MODEL_SETTINGS_PATH).is_ok(),
            "writers emit Metadata/model_settings.config"
        );
    }
    let loaded = load_3mf_bytes(&bytes).unwrap();
    let mesh = loaded.merged_mesh().unwrap();
    assert_eq!(mesh.indices.len(), src.indices.len());
    assert_eq!(mesh.vertices.len(), src.vertices.len());
    let a = src.aabb().unwrap().size();
    let b = mesh.aabb().unwrap().size();
    assert!((a - b).length() < 1e-4);
    assert_eq!(loaded.objects[0].name, "cube");
    assert_eq!(loaded.plates.len(), 1);
    assert_eq!(loaded.plates[0].name, "Plate 1");
    assert!(loaded.settings.is_none());
}

fn pack_files(files: &[(&str, &str)]) -> Vec<u8> {
    let mut cursor = Cursor::new(Vec::new());
    {
        let mut zip = ZipWriter::new(&mut cursor);
        let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
        for (name, body) in files {
            zip.start_file(*name, opts).unwrap();
            zip.write_all(body.as_bytes()).unwrap();
        }
        zip.finish().unwrap();
    }
    cursor.into_inner()
}

fn two_cubes_xml() -> String {
    format!(
        r#"<?xml version="1.0"?>
<model unit="millimeter" xmlns="{CORE_NS}">
  <resources>
<object id="1" name="left" type="model">
  <mesh>
    <vertices>
      <vertex x="0" y="0" z="0"/>
      <vertex x="10" y="0" z="0"/>
      <vertex x="10" y="10" z="0"/>
      <vertex x="0" y="10" z="0"/>
      <vertex x="0" y="0" z="10"/>
      <vertex x="10" y="0" z="10"/>
      <vertex x="10" y="10" z="10"/>
      <vertex x="0" y="10" z="10"/>
    </vertices>
    <triangles>
      <triangle v1="0" v2="1" v3="2"/>
      <triangle v1="0" v2="2" v3="3"/>
      <triangle v1="4" v2="6" v3="5"/>
      <triangle v1="4" v2="7" v3="6"/>
      <triangle v1="0" v2="4" v3="5"/>
      <triangle v1="0" v2="5" v3="1"/>
      <triangle v1="2" v2="6" v3="7"/>
      <triangle v1="2" v2="7" v3="3"/>
      <triangle v1="0" v2="3" v3="7"/>
      <triangle v1="0" v2="7" v3="4"/>
      <triangle v1="1" v2="5" v3="6"/>
      <triangle v1="1" v2="6" v3="2"/>
    </triangles>
  </mesh>
</object>
<object id="2" name="right" type="model">
  <mesh>
    <vertices>
      <vertex x="0" y="0" z="0"/>
      <vertex x="10" y="0" z="0"/>
      <vertex x="10" y="10" z="0"/>
      <vertex x="0" y="10" z="0"/>
      <vertex x="0" y="0" z="10"/>
      <vertex x="10" y="0" z="10"/>
      <vertex x="10" y="10" z="10"/>
      <vertex x="0" y="10" z="10"/>
    </vertices>
    <triangles>
      <triangle v1="0" v2="1" v3="2"/>
      <triangle v1="0" v2="2" v3="3"/>
      <triangle v1="4" v2="6" v3="5"/>
      <triangle v1="4" v2="7" v3="6"/>
      <triangle v1="0" v2="4" v3="5"/>
      <triangle v1="0" v2="5" v3="1"/>
      <triangle v1="2" v2="6" v3="7"/>
      <triangle v1="2" v2="7" v3="3"/>
      <triangle v1="0" v2="3" v3="7"/>
      <triangle v1="0" v2="7" v3="4"/>
      <triangle v1="1" v2="5" v3="6"/>
      <triangle v1="1" v2="6" v3="2"/>
    </triangles>
  </mesh>
</object>
  </resources>
  <build>
<item objectid="1"/>
<item objectid="2" transform="1 0 0 0 1 0 0 0 1 80 0 0"/>
  </build>
</model>"#
    )
}

fn two_plate_settings() -> &'static str {
    r#"<?xml version="1.0" encoding="UTF-8"?>
<config>
  <object id="1">
<metadata key="name" value="Left cube"/>
  </object>
  <object id="2">
<metadata key="name" value="Right cube"/>
  </object>
  <plate>
<metadata key="plater_id" value="1"/>
<metadata key="plater_name" value="Plate A"/>
<metadata key="locked" value="false"/>
<model_instance>
  <metadata key="object_id" value="1"/>
  <metadata key="instance_id" value="0"/>
</model_instance>
  </plate>
  <plate>
<metadata key="plater_id" value="2"/>
<metadata key="plater_name" value="Plate B"/>
<metadata key="locked" value="true"/>
<model_instance>
  <metadata key="object_id" value="2"/>
  <metadata key="instance_id" value="0"/>
</model_instance>
  </plate>
</config>"#
}

#[test]
fn model_settings_names_and_plates() {
    let bytes = pack_files(&[
        (MODEL_PATH, &two_cubes_xml()),
        (MODEL_SETTINGS_PATH, two_plate_settings()),
    ]);
    let model = load_3mf_bytes(&bytes).unwrap();
    assert_eq!(model.objects.len(), 2);
    assert_eq!(model.objects[0].name, "Left cube");
    assert_eq!(model.objects[1].name, "Right cube");
    assert_eq!(model.plates.len(), 2);
    assert_eq!(model.plates[0].name, "Plate A");
    assert_eq!(model.plates[1].name, "Plate B");
    assert!(!model.plates[0].locked);
    assert!(model.plates[1].locked);
    assert_eq!(model.plates[0].object_indices, vec![0]);
    assert_eq!(model.plates[1].object_indices, vec![1]);

    let a = model.mesh_for_plate(0).unwrap().aabb().unwrap();
    let b = model.mesh_for_plate(1).unwrap().aabb().unwrap();
    assert!(
        a.max.x < 15.0,
        "plate 1 should be the untranslated cube, max.x={}",
        a.max.x
    );
    assert!(
        b.min.x > 75.0,
        "plate 2 should be the cube shifted 80 mm, min.x={}",
        b.min.x
    );
    let all = model.merged_mesh().unwrap().aabb().unwrap();
    assert!(all.max.x > 85.0);
}

#[test]
fn core_3mf_without_settings_keeps_one_plate() {
    let model = load_3mf_bytes(&pack_xml(&two_cubes_xml())).unwrap();
    assert_eq!(model.plates.len(), 1);
    assert_eq!(model.plates[0].object_indices, vec![0, 1]);
    assert_eq!(model.objects[0].name, "left");
    assert_eq!(model.objects[1].name, "right");
}

#[test]
fn write_model_roundtrips_plates() {
    let mut right = TriangleMesh::cube(10.0);
    right.translate(Vec3::new(80.0, 0.0, 0.0));
    let mut left_obj = ModelObject::new("Left cube", TriangleMesh::cube(10.0));
    left_obj.object_id = 7;
    left_obj.instance_id = 3;
    let mut right_obj = ModelObject::new("Right cube", right);
    right_obj.object_id = 8;
    right_obj.instance_id = 1;
    let model = Model {
        objects: vec![left_obj, right_obj],
        plates: vec![
            PartPlate {
                name: "Plate A".into(),
                object_indices: vec![0],
                locked: false,
            },
            PartPlate {
                name: "Plate B".into(),
                object_indices: vec![1],
                locked: true,
            },
        ],
        settings: None,
    };
    let bytes = write_model_3mf_bytes(&model).unwrap();
    let loaded = load_3mf_bytes(&bytes).unwrap();
    assert_eq!(loaded.objects.len(), 2);
    assert_eq!(loaded.objects[0].name, "Left cube");
    assert_eq!(loaded.objects[1].name, "Right cube");
    assert_eq!(loaded.plates.len(), 2);
    assert_eq!(loaded.plates[0].name, "Plate A");
    assert_eq!(loaded.plates[1].name, "Plate B");
    assert!(!loaded.plates[0].locked);
    assert!(loaded.plates[1].locked);
    assert_eq!(loaded.plates[0].object_indices, vec![0]);
    assert_eq!(loaded.plates[1].object_indices, vec![1]);
    let a = loaded.mesh_for_plate(0).unwrap().aabb().unwrap();
    let b = loaded.mesh_for_plate(1).unwrap().aabb().unwrap();
    assert!(a.max.x < 15.0, "max.x={}", a.max.x);
    assert!(b.min.x > 75.0, "min.x={}", b.min.x);
}

#[test]
fn project_settings_load_from_zip() {
    let json = r#"{
        "name": "project_settings",
        "from": "project",
        "layer_height": "0.28",
        "sparse_infill_density": "15%",
        "wall_loops": "3",
        "enable_support": "1"
    }"#;
    let bytes = pack_files(&[
        (MODEL_PATH, &cube_xml("millimeter", "")),
        (PROJECT_SETTINGS_PATH, json),
    ]);
    let model = load_3mf_bytes(&bytes).unwrap();
    let s = model.settings.expect("project settings");
    assert!((s.layer_height_mm - 0.28).abs() < 1e-9);
    assert!((s.infill_density - 0.15).abs() < 1e-9);
    assert_eq!(s.wall_loops, 3);
    assert!(s.enable_support);
}

#[test]
fn write_model_roundtrips_project_settings() {
    let mut model = Model::from_mesh("cube", TriangleMesh::cube(20.0));
    let settings = elysian_config::SliceSettings {
        layer_height_mm: 0.16,
        infill_pattern: elysian_config::InfillPattern::Grid,
        wall_generator: elysian_config::WallGenerator::Arachne,
        ..Default::default()
    };
    model.settings = Some(settings.clone());
    let bytes = write_model_3mf_bytes(&model).unwrap();
    {
        let mut zip = ZipArchive::new(Cursor::new(bytes.as_slice())).unwrap();
        assert!(zip.by_name(PROJECT_SETTINGS_PATH).is_ok());
    }
    let loaded = load_3mf_bytes(&bytes).unwrap();
    let s = loaded.settings.expect("project settings");
    assert!((s.layer_height_mm - 0.16).abs() < 1e-9);
    assert_eq!(s.infill_pattern, elysian_config::InfillPattern::Grid);
    assert_eq!(s.wall_generator, elysian_config::WallGenerator::Arachne);
}

fn cube_mesh_xml(id: u32, name: &str, size: f32, origin: Vec3) -> String {
    let o = origin;
    let s = size;
    let v = |x, y, z| format!(r#"          <vertex x="{x}" y="{y}" z="{z}"/>"#);
    format!(
        r#"    <object id="{id}" name="{name}" type="model">
  <mesh>
    <vertices>
{v0}
{v1}
{v2}
{v3}
{v4}
{v5}
{v6}
{v7}
    </vertices>
    <triangles>
      <triangle v1="0" v2="1" v3="2"/>
      <triangle v1="0" v2="2" v3="3"/>
      <triangle v1="4" v2="6" v3="5"/>
      <triangle v1="4" v2="7" v3="6"/>
      <triangle v1="0" v2="4" v3="5"/>
      <triangle v1="0" v2="5" v3="1"/>
      <triangle v1="2" v2="6" v3="7"/>
      <triangle v1="2" v2="7" v3="3"/>
      <triangle v1="0" v2="3" v3="7"/>
      <triangle v1="0" v2="7" v3="4"/>
      <triangle v1="1" v2="5" v3="6"/>
      <triangle v1="1" v2="6" v3="2"/>
    </triangles>
  </mesh>
</object>"#,
        v0 = v(o.x, o.y, o.z),
        v1 = v(o.x + s, o.y, o.z),
        v2 = v(o.x + s, o.y + s, o.z),
        v3 = v(o.x, o.y + s, o.z),
        v4 = v(o.x, o.y, o.z + s),
        v5 = v(o.x + s, o.y, o.z + s),
        v6 = v(o.x + s, o.y + s, o.z + s),
        v7 = v(o.x, o.y + s, o.z + s),
    )
}

fn negative_part_3mf() -> Vec<u8> {
    let xml = format!(
        r#"<?xml version="1.0"?>
<model unit="millimeter" xmlns="{CORE_NS}">
  <resources>
{}
{}
<object id="3" name="cut cube" type="model">
  <components>
    <component objectid="1" transform="1 0 0 0 1 0 0 0 1 0 0 0"/>
    <component objectid="2" transform="1 0 0 0 1 0 0 0 1 0 0 0"/>
  </components>
</object>
  </resources>
  <build>
<item objectid="3"/>
  </build>
</model>"#,
        cube_mesh_xml(1, "body", 20.0, Vec3::ZERO),
        cube_mesh_xml(2, "cutter", 10.0, Vec3::new(5.0, 5.0, 5.0)),
    );
    let settings = r#"<?xml version="1.0" encoding="UTF-8"?>
<config>
  <object id="3">
<metadata key="name" value="cut cube"/>
<part id="1" subtype="normal_part">
  <metadata key="name" value="body"/>
</part>
<part id="2" subtype="negative_part">
  <metadata key="name" value="cutter"/>
</part>
  </object>
</config>"#;
    pack_files(&[(MODEL_PATH, &xml), (MODEL_SETTINGS_PATH, settings)])
}

#[test]
fn volume_matrix_translates_part() {
    let settings = r#"<?xml version="1.0" encoding="UTF-8"?>
<config>
  <object id="1">
<part id="1" subtype="normal_part">
  <metadata key="matrix" value="1 0 0 10 0 1 0 0 0 0 1 0 0 0 0 1"/>
</part>
  </object>
</config>"#;
    let bytes = pack_files(&[
        (MODEL_PATH, &cube_xml("millimeter", "")),
        (MODEL_SETTINGS_PATH, settings),
    ]);
    let model = load_3mf_bytes(&bytes).unwrap();
    let aabb = model.merged_mesh().unwrap().aabb().unwrap();
    assert!((aabb.min.x - 10.0).abs() < 1e-3, "min.x={}", aabb.min.x);
    assert!((aabb.max.x - 30.0).abs() < 1e-3, "max.x={}", aabb.max.x);
    assert_eq!(
        model.objects[0].volumes[0].volume_type,
        elysian_model::VolumeType::ModelPart
    );
}

#[test]
fn negative_part_is_omitted_from_merged_mesh() {
    let model = load_3mf_bytes(&negative_part_3mf()).unwrap();
    assert_eq!(model.objects.len(), 1);
    assert_eq!(model.objects[0].volumes.len(), 2);
    assert_eq!(
        model.objects[0].volumes[0].volume_type,
        elysian_model::VolumeType::ModelPart
    );
    assert_eq!(
        model.objects[0].volumes[1].volume_type,
        elysian_model::VolumeType::Negative
    );
    let aabb = model.merged_mesh().unwrap().aabb().unwrap();
    assert!((aabb.size() - Vec3::splat(20.0)).length() < 1e-3);
    assert!(model.objects[0].volumes[1].mesh.aabb().unwrap().size().x < 11.0);
}

#[test]
fn write_model_roundtrips_negative_part() {
    let mut body = ModelVolume::model_part("body", TriangleMesh::cube(20.0), 1);
    body.volume_type = elysian_model::VolumeType::ModelPart;
    let mut cutter = TriangleMesh::cube(10.0);
    cutter.translate(Vec3::new(5.0, 5.0, 5.0));
    let mut hole = ModelVolume::model_part("cutter", cutter, 2);
    hole.volume_type = elysian_model::VolumeType::Negative;
    let mut obj = ModelObject::new("cut cube", TriangleMesh::default());
    obj.volumes = vec![body, hole];
    obj.rebuild_printable_mesh();
    let model = Model {
        objects: vec![obj],
        plates: vec![PartPlate {
            name: "Plate 1".into(),
            object_indices: vec![0],
            locked: false,
        }],
        settings: None,
    };
    let bytes = write_model_3mf_bytes(&model).unwrap();
    {
        let mut zip = ZipArchive::new(Cursor::new(bytes.as_slice())).unwrap();
        let mut file = zip.by_name(MODEL_SETTINGS_PATH).unwrap();
        let mut xml = String::new();
        file.read_to_string(&mut xml).unwrap();
        assert!(xml.contains("subtype=\"negative_part\""), "{xml}");
        assert!(xml.contains("subtype=\"normal_part\""), "{xml}");
    }
    let loaded = load_3mf_bytes(&bytes).unwrap();
    assert_eq!(loaded.objects[0].volumes.len(), 2);
    let types: Vec<_> = loaded.objects[0]
        .volumes
        .iter()
        .map(|v| v.volume_type)
        .collect();
    assert!(types.contains(&elysian_model::VolumeType::ModelPart));
    assert!(types.contains(&elysian_model::VolumeType::Negative));
    let aabb = loaded.merged_mesh().unwrap().aabb().unwrap();
    assert!((aabb.size() - Vec3::splat(20.0)).length() < 1e-3);
}

#[test]
fn support_modifier_parts_load_from_settings() {
    let xml = format!(
        r#"<?xml version="1.0"?>
<model unit="millimeter" xmlns="{CORE_NS}">
  <resources>
{}
{}
<object id="3" name="painted" type="model">
  <components>
    <component objectid="1" transform="1 0 0 0 1 0 0 0 1 0 0 0"/>
    <component objectid="2" transform="1 0 0 0 1 0 0 0 1 0 0 0"/>
  </components>
</object>
  </resources>
  <build>
<item objectid="3"/>
  </build>
</model>"#,
        cube_mesh_xml(1, "body", 20.0, Vec3::ZERO),
        cube_mesh_xml(2, "paint", 10.0, Vec3::new(5.0, 5.0, 5.0)),
    );
    let settings = r#"<?xml version="1.0" encoding="UTF-8"?>
<config>
  <object id="3">
<part id="1" subtype="normal_part">
  <metadata key="name" value="body"/>
</part>
<part id="2" subtype="support_enforcer">
  <metadata key="name" value="paint"/>
</part>
  </object>
</config>"#;
    let model = load_3mf_bytes(&pack_files(&[
        (MODEL_PATH, &xml),
        (MODEL_SETTINGS_PATH, settings),
    ]))
    .unwrap();
    assert_eq!(model.objects[0].volumes.len(), 2);
    assert_eq!(
        model.objects[0].volumes[1].volume_type,
        elysian_model::VolumeType::SupportEnforcer
    );
    let aabb = model.merged_mesh().unwrap().aabb().unwrap();
    assert!((aabb.size() - Vec3::splat(20.0)).length() < 1e-3);
}

#[test]
fn paint_supports_load_and_roundtrip() {
    let mut xml = cube_xml("millimeter", "");
    xml = xml.replacen(
        r#"<triangle v1="0" v2="1" v3="2"/>"#,
        r#"<triangle v1="0" v2="1" v3="2" paint_supports="4"/>"#,
        1,
    );
    let model = load_3mf_bytes(&pack_xml(&xml)).unwrap();
    assert_eq!(
        model.objects[0].volumes[0].triangle_support[0],
        TrianglePaint::Enforcer
    );
    let bytes = write_model_3mf_bytes(&model).unwrap();
    {
        let mut zip = ZipArchive::new(Cursor::new(bytes.as_slice())).unwrap();
        let mut file = zip.by_name(MODEL_PATH).unwrap();
        let mut body = String::new();
        file.read_to_string(&mut body).unwrap();
        assert!(body.contains("paint_supports=\"4\""), "{body}");
    }
    let loaded = load_3mf_bytes(&bytes).unwrap();
    assert!(loaded.objects[0].volumes[0]
        .triangle_support
        .contains(&TrianglePaint::Enforcer));
}

#[test]
fn paint_seam_fuzzy_color_roundtrip() {
    let mut xml = cube_xml("millimeter", "");
    xml = xml.replacen(
        r#"<triangle v1="0" v2="1" v3="2"/>"#,
        r#"<triangle v1="0" v2="1" v3="2" paint_seam="4" paint_fuzzy_skin="8" paint_color="1"/>"#,
        1,
    );
    let model = load_3mf_bytes(&pack_xml(&xml)).unwrap();
    let vol = &model.objects[0].volumes[0];
    assert_eq!(vol.triangle_seam[0], TrianglePaint::Enforcer);
    assert_eq!(vol.triangle_fuzzy_skin[0], TrianglePaint::Blocker);
    assert_eq!(vol.triangle_color[0], "1");
    let bytes = write_model_3mf_bytes(&model).unwrap();
    {
        let mut zip = ZipArchive::new(Cursor::new(bytes.as_slice())).unwrap();
        let mut file = zip.by_name(MODEL_PATH).unwrap();
        let mut body = String::new();
        file.read_to_string(&mut body).unwrap();
        assert!(body.contains("paint_seam=\"4\""), "{body}");
        assert!(body.contains("paint_fuzzy_skin=\"8\""), "{body}");
        assert!(body.contains("paint_color=\"1\""), "{body}");
    }
    let loaded = load_3mf_bytes(&bytes).unwrap();
    let vol = &loaded.objects[0].volumes[0];
    assert!(vol.triangle_seam.contains(&TrianglePaint::Enforcer));
    assert!(vol.triangle_fuzzy_skin.contains(&TrianglePaint::Blocker));
    assert!(vol.triangle_color.iter().any(|s| s == "1"));
}

#[test]
fn parameter_modifier_config_load_and_roundtrip() {
    let xml = format!(
        r#"<?xml version="1.0"?>
<model unit="millimeter" xmlns="{CORE_NS}">
  <resources>
{}
{}
<object id="3" name="modded" type="model">
  <components>
    <component objectid="1" transform="1 0 0 0 1 0 0 0 1 0 0 0"/>
    <component objectid="2" transform="1 0 0 0 1 0 0 0 1 0 0 0"/>
  </components>
</object>
  </resources>
  <build>
<item objectid="3"/>
  </build>
</model>"#,
        cube_mesh_xml(1, "body", 20.0, Vec3::ZERO),
        cube_mesh_xml(2, "dense", 10.0, Vec3::new(5.0, 5.0, 5.0)),
    );
    let settings = r#"<?xml version="1.0" encoding="UTF-8"?>
<config>
  <object id="3">
<part id="1" subtype="normal_part">
  <metadata key="name" value="body"/>
</part>
<part id="2" subtype="modifier_part">
  <metadata key="name" value="dense"/>
  <metadata key="sparse_infill_density" value="100%"/>
  <metadata key="wall_loops" value="6"/>
</part>
  </object>
</config>"#;
    let model = load_3mf_bytes(&pack_files(&[
        (MODEL_PATH, &xml),
        (MODEL_SETTINGS_PATH, settings),
    ]))
    .unwrap();
    assert_eq!(model.objects[0].volumes.len(), 2);
    let vol = &model.objects[0].volumes[1];
    assert_eq!(vol.volume_type, elysian_model::VolumeType::Modifier);
    assert_eq!(
        vol.config.get("sparse_infill_density").map(String::as_str),
        Some("100%")
    );
    assert_eq!(vol.config.get("wall_loops").map(String::as_str), Some("6"));
    let bytes = write_model_3mf_bytes(&model).unwrap();
    {
        let mut zip = ZipArchive::new(Cursor::new(bytes.as_slice())).unwrap();
        let mut file = zip.by_name(MODEL_SETTINGS_PATH).unwrap();
        let mut body = String::new();
        file.read_to_string(&mut body).unwrap();
        assert!(body.contains("subtype=\"modifier_part\""), "{body}");
        assert!(body.contains("sparse_infill_density"), "{body}");
        assert!(body.contains("wall_loops"), "{body}");
    }
    let loaded = load_3mf_bytes(&bytes).unwrap();
    assert_eq!(
        loaded.objects[0].volumes[1].volume_type,
        elysian_model::VolumeType::Modifier
    );
    assert_eq!(
        loaded.objects[0].volumes[1]
            .config
            .get("sparse_infill_density")
            .map(String::as_str),
        Some("100%")
    );
}

#[test]
fn object_process_keys_apply_to_volumes() {
    let xml = format!(
        r#"<?xml version="1.0"?>
<model unit="millimeter" xmlns="{CORE_NS}">
  <resources>
{}
  </resources>
  <build>
<item objectid="1"/>
  </build>
</model>"#,
        cube_mesh_xml(1, "body", 20.0, Vec3::ZERO),
    );
    let settings = r#"<?xml version="1.0" encoding="UTF-8"?>
<config>
  <object id="1">
    <metadata key="name" value="chassis"/>
    <metadata key="wall_loops" value="2"/>
    <metadata key="sparse_infill_density" value="100%"/>
    <metadata key="enable_support" value="0"/>
    <part id="1" subtype="normal_part">
      <metadata key="name" value="body"/>
    </part>
  </object>
</config>"#;
    let model = load_3mf_bytes(&pack_files(&[
        (MODEL_PATH, &xml),
        (MODEL_SETTINGS_PATH, settings),
    ]))
    .unwrap();
    assert_eq!(model.objects[0].name, "chassis");
    let vol = &model.objects[0].volumes[0];
    assert_eq!(vol.config.get("wall_loops").map(String::as_str), Some("2"));
    assert_eq!(
        vol.config.get("sparse_infill_density").map(String::as_str),
        Some("100%")
    );
    assert_eq!(
        vol.config.get("enable_support").map(String::as_str),
        Some("0")
    );
}

/// 1×1 RGB PNG used as a 3MF plate thumbnail.
const TINY_PNG: &[u8] = &[
    0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00, 0x00, 0x90, 0x77, 0x53,
    0xDE, 0x00, 0x00, 0x00, 0x0C, 0x49, 0x44, 0x41, 0x54, 0x08, 0xD7, 0x63, 0xF8, 0xCF, 0xC0, 0x00,
    0x00, 0x03, 0x01, 0x01, 0x00, 0x18, 0xDD, 0x8D, 0xB0, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E,
    0x44, 0xAE, 0x42, 0x60, 0x82,
];

#[test]
fn thumbnail_from_plate_png_without_geometry() {
    let model = Model::from_mesh("cube", TriangleMesh::cube(20.0));
    let bytes = super::write_model_3mf_bytes_with_thumbnail(&model, Some(TINY_PNG)).unwrap();
    let thumb = super::read_3mf_thumbnail_bytes(&bytes)
        .unwrap()
        .expect("plate_1.png");
    assert_eq!(thumb, TINY_PNG);
    let loaded = load_3mf_bytes(&bytes).unwrap();
    assert_eq!(loaded.objects[0].volumes[0].mesh.indices.len(), 12);
}

#[test]
fn support_paint_blocker_roundtrip_stays_blocker() {
    let mut xml = cube_xml("millimeter", "");
    xml = xml.replacen(
        r#"<triangle v1="0" v2="1" v3="2"/>"#,
        r#"<triangle v1="0" v2="1" v3="2" paint_supports="8"/>"#,
        1,
    );
    let model = load_3mf_bytes(&pack_xml(&xml)).unwrap();
    assert_eq!(
        model.objects[0].volumes[0].triangle_support[0],
        TrianglePaint::Blocker
    );
}

#[test]
fn load_progress_enumerates_zip_parse_flatten_settings() {
    let mut stages = Vec::new();
    let model = load_3mf_bytes_with_progress(&pack_xml(&cube_xml("millimeter", "")), |stage| {
        stages.push(stage);
    })
    .unwrap();
    assert_eq!(model.merged_mesh().unwrap().indices.len(), 12);
    assert!(
        stages
            .iter()
            .any(|s| matches!(s, super::LoadStage::OpenArchive)),
        "stages: {stages:?}"
    );
    assert!(
        stages
            .iter()
            .any(|s| matches!(s, super::LoadStage::ParseRoot)),
        "stages: {stages:?}"
    );
    assert!(
        stages
            .iter()
            .any(|s| matches!(s, super::LoadStage::Flatten)),
        "stages: {stages:?}"
    );
    assert!(
        stages
            .iter()
            .any(|s| matches!(s, super::LoadStage::Settings)),
        "stages: {stages:?}"
    );
    let fractions: Vec<f32> = stages.iter().map(|s| s.fraction()).collect();
    assert!(fractions.windows(2).all(|w| w[1] + 1e-6 >= w[0]));
}

#[test]
fn md5_matches_rfc1321_known_answer_vectors() {
    assert_eq!(
        super::gcode_md5_hex(b""),
        "D41D8CD98F00B204E9800998ECF8427E"
    );
    assert_eq!(
        super::gcode_md5_hex(b"abc"),
        "900150983CD24FB0D6963F7D28E17F72"
    );
    assert_eq!(
        super::gcode_md5_hex(b"message digest"),
        "F96B697D7CB7938D525A2F31AAF161D0"
    );
}

#[test]
fn write_sliced_3mf_packs_multi_plate_metadata_and_md5() {
    let mut model = Model::from_mesh("CubeA", TriangleMesh::cube(10.0));
    model.plates.push(elysian_model::PartPlate {
        name: "Plate 2".into(),
        object_indices: vec![],
        locked: false,
    });
    let settings = elysian_config::SliceSettings::bbl_0_20();
    let plate1 = super::SlicedPlateInfo {
        plate_index: 1,
        printer_model_id: "O1C2".into(),
        nozzle_diameters: vec![0.4, 0.4],
        prediction_s: 1234,
        weight_g: 12.34,
        filament_maps: vec![1, 2],
        objects: vec![super::SliceObjectInfo {
            identify_id: 1,
            name: "CubeA".into(),
            skipped: false,
        }],
        filaments: vec![super::SliceFilamentInfo {
            id: 1,
            tray_info_idx: "GFA00".into(),
            filament_type: "PLA".into(),
            color: "#FFFFFF".into(),
            used_m: 4.12,
            used_g: 12.34,
            nozzle_diameter: 0.4,
        }],
        gcode: "; plate 1\nG1 X10 Y10 E1\n".into(),
        thumbnail_png: Some(vec![0x89, b'P', b'N', b'G']),
        ..Default::default()
    };
    let plate2 = super::SlicedPlateInfo {
        plate_index: 2,
        printer_model_id: "O1C2".into(),
        prediction_s: 600,
        weight_g: 5.5,
        gcode: "; plate 2\nG1 X20 Y20 E2\n".into(),
        ..Default::default()
    };
    let bytes = super::write_sliced_3mf_bytes(
        Some(&model),
        Some(&settings),
        &[plate1.clone(), plate2.clone()],
    )
    .unwrap();
    let mut zip = zip::ZipArchive::new(std::io::Cursor::new(bytes)).unwrap();

    let mut read_entry = |name: &str| {
        let mut s = String::new();
        zip.by_name(name).unwrap().read_to_string(&mut s).unwrap();
        s
    };

    let slice_info = read_entry("Metadata/slice_info.config");
    assert!(slice_info.contains("<metadata key=\"printer_model_id\" value=\"O1C2\"/>"));
    assert!(slice_info.contains("<metadata key=\"prediction\" value=\"1234\"/>"));
    assert!(slice_info.contains("<metadata key=\"prediction\" value=\"600\"/>"));
    assert!(slice_info.contains("tray_info_idx=\"GFA00\""));
    assert!(slice_info.contains("name=\"CubeA\""));

    let p1_gcode = read_entry("Metadata/plate_1.gcode");
    assert_eq!(p1_gcode, plate1.gcode);
    let p1_md5 = read_entry("Metadata/plate_1.gcode.md5");
    assert_eq!(p1_md5, super::gcode_md5_hex(plate1.gcode.as_bytes()));

    let p2_gcode = read_entry("Metadata/plate_2.gcode");
    assert_eq!(p2_gcode, plate2.gcode);
    let p2_md5 = read_entry("Metadata/plate_2.gcode.md5");
    assert_eq!(p2_md5, super::gcode_md5_hex(plate2.gcode.as_bytes()));

    let model_settings = read_entry("Metadata/model_settings.config");
    assert!(model_settings.contains("Metadata/plate_1.gcode"));
    assert!(model_settings.contains("Metadata/plate_1.png"));
    assert!(model_settings.contains("Metadata/plate_2.gcode"));

    let proj = read_entry("Metadata/project_settings.config");
    assert!(proj.contains("layer_height"));

    let mut png = Vec::new();
    zip.by_name("Metadata/plate_1.png")
        .unwrap()
        .read_to_end(&mut png)
        .unwrap();
    assert_eq!(png, vec![0x89, b'P', b'N', b'G']);

    // Also exercise file-writing wrapper cleanly.
    let tmp = std::env::temp_dir().join(format!(
        "elysian-io-sliced-test-{}.gcode.3mf",
        std::process::id()
    ));
    super::write_sliced_3mf(&tmp, Some(&model), Some(&settings), &[plate1]).unwrap();
    assert!(tmp.is_file());
    let _ = std::fs::remove_file(&tmp);
}

#[test]
fn lossless_project_3mf_round_trips_transforms_meta_filaments_settings_and_thumbnail() {
    let mut model = Model::from_mesh("widget", TriangleMesh::cube(20.0));
    model.objects[0].instances[0] = elysian_model::Instance {
        offset: Vec3::new(35.0, 22.5, 4.0),
        rotation_deg: Vec3::new(10.0, -20.0, 45.0),
        scale: Vec3::new(1.2, 0.9, 1.5),
    };
    model.objects[0].volumes[0].triangle_color =
        vec![crate::encode_bambu_paint_color(3); model.objects[0].volumes[0].mesh.indices.len()];
    let settings = elysian_config::SliceSettings {
        layer_height_mm: 0.16,
        wall_loops: 4,
        ..Default::default()
    };
    model.settings = Some(settings);

    let meta = super::ProjectMeta3mf {
        title: "Elysian Test Bracket".into(),
        author: "Alex & Co.".into(),
        description: "Functional mount <v2>".into(),
        license: "CC BY-SA 4.0".into(),
        notes: "Print with PETG @ 250C".into(),
    };
    let slots = vec![
        super::ProjectFilamentSlot {
            id: 1,
            name: "Bambu PLA Matte".into(),
            material: "PLA".into(),
            color: "#FF6A13".into(),
            ams_unit: Some(0),
            ams_slot: Some(0),
            nozzle_temp_c: Some(220.0),
            bed_temp_c: Some(55.0),
            flow_ratio: Some(0.98),
        },
        super::ProjectFilamentSlot {
            id: 2,
            name: "Bambu PETG HF".into(),
            material: "PETG".into(),
            color: "#1E88E5".into(),
            ams_unit: Some(0),
            ams_slot: Some(1),
            nozzle_temp_c: Some(245.0),
            bed_temp_c: Some(70.0),
            flow_ratio: Some(0.95),
        },
    ];
    let fake_png = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];

    let bytes = super::write_project_3mf_bytes(&model, &meta, &slots, Some(&fake_png)).unwrap();

    // Verify `<item transform="..."/>` was written non-destructively in 3dmodel.model.
    let mut zip = ZipArchive::new(Cursor::new(&bytes)).unwrap();
    let mut xml = String::new();
    zip.by_name(MODEL_PATH)
        .unwrap()
        .read_to_string(&mut xml)
        .unwrap();
    assert!(
        xml.contains("<item objectid=\"1\" transform=\""),
        "non-identity instance must serialize as <item transform=...>"
    );

    let loaded = super::load_project_3mf_bytes(&bytes).unwrap();
    assert_eq!(loaded.meta, meta);
    assert_eq!(loaded.filament_slots, slots);
    assert_eq!(loaded.thumbnail_png.as_deref(), Some(fake_png.as_slice()));

    let loaded_settings = loaded.model.settings.as_ref().expect("project_settings");
    assert!((loaded_settings.layer_height_mm - 0.16).abs() < 1e-6);
    assert_eq!(loaded_settings.wall_loops, 4);

    // Instance transform must survive non-destructively (not reset to 0°/100%!).
    let orig_inst = model.objects[0].instances[0];
    let back_inst = loaded.model.objects[0].instances[0];
    assert!((back_inst.offset - orig_inst.offset).length() < 1e-3);
    assert!((back_inst.rotation_deg - orig_inst.rotation_deg).length() < 1e-2);
    assert!((back_inst.scale - orig_inst.scale).length() < 1e-3);

    // Local mesh vertices stay at unscaled 20mm cube dimensions.
    let local_aabb = loaded.model.objects[0].mesh.aabb().unwrap();
    assert!((local_aabb.size() - Vec3::splat(20.0)).length() < 1e-3);

    // Paint color survives in Bambu bit-packed hex ("0C" -> slot 3).
    assert_eq!(loaded.model.objects[0].volumes[0].triangle_color[0], "0C");
    assert_eq!(
        crate::decode_bambu_paint_color(&loaded.model.objects[0].volumes[0].triangle_color[0]),
        Some(3)
    );
}

#[test]
fn obj_loader_handles_quads_ngons_vt_vn_and_negative_indices() {
    let obj = r#"
# Test Wavefront OBJ
o box_part
v 0 0 0
v 10 0 0
v 10 10 0
v 0 10 0
v 0 0 10
v 10 0 10
v 10 10 10
v 0 10 10
vt 0 0
vn 0 0 1
f 1/1/1 2/1/1 3/1/1 4/1/1
f 5//1 6//1 7//1 8//1
f -8 -7 -3 -4
o cap_ngon
v 20 0 0
v 25 0 0
v 27 4 0
v 23 8 0
v 19 4 0
f 9 10 11 12 13
"#;
    let mesh = crate::load_obj_str(obj).unwrap();
    // 3 quads (6 tris) + 1 pentagon (3 tris) = 9 triangles.
    assert_eq!(mesh.indices.len(), 9);
    let aabb = mesh.aabb().unwrap();
    assert!((aabb.min.x - 0.0).abs() < 1e-4);
    assert!((aabb.max.x - 27.0).abs() < 1e-4);

    let tmp = std::env::temp_dir().join(format!("elysian-io-test-{}.obj", std::process::id()));
    std::fs::write(&tmp, obj).unwrap();
    let model = crate::load_model(&tmp).unwrap();
    let _ = std::fs::remove_file(&tmp);
    assert_eq!(model.objects.len(), 2);
    assert_eq!(model.objects[0].name, "box_part");
    assert_eq!(model.objects[1].name, "cap_ngon");
}

#[test]
fn svg_loader_extrudes_rect_circle_and_concave_path() {
    let svg = r#"<svg xmlns="http://www.w3.org/2000/svg" width="100" height="100">
  <rect x="0" y="0" width="20" height="10"/>
  <circle cx="40" cy="10" r="8"/>
  <path d="M 60 0 L 80 0 L 80 5 L 65 5 L 65 20 L 60 20 Z"/>
</svg>"#;
    let mesh = crate::load_svg_str(svg, 3.5).unwrap();
    assert!(mesh.indices.len() > 80);
    assert!(
        elysian_model::is_mesh_manifold(&mesh),
        "extruded SVG prisms must be closed manifold"
    );
    assert!(elysian_model::mesh_signed_volume(&mesh) > 500.0);
    let aabb = mesh.aabb().unwrap();
    assert!((aabb.min.z - 0.0).abs() < 1e-4);
    assert!((aabb.max.z - 3.5).abs() < 1e-4);

    let tmp = std::env::temp_dir().join(format!("elysian-io-test-{}.svg", std::process::id()));
    std::fs::write(&tmp, svg).unwrap();
    let model = crate::load_model(&tmp).unwrap();
    let _ = std::fs::remove_file(&tmp);
    assert_eq!(model.objects.len(), 1);
    assert!(
        (model.objects[0].mesh.aabb().unwrap().size().z - crate::DEFAULT_SVG_EXTRUDE_MM).abs()
            < 1e-4
    );
}

#[test]
fn layer_heights_profile_txt_loads_and_roundtrips() {
    let xml = cube_xml("millimeter", "");
    let profile_txt =
        "object_id=1|0.000000;0.200000;2.000000;0.240000;6.000000;0.180000;10.000000;0.120000\n";
    let bytes = pack_files(&[
        (MODEL_PATH, &xml),
        ("Metadata/layer_heights_profile.txt", profile_txt),
    ]);
    let model = load_3mf_bytes(&bytes).unwrap();
    let prof = model.objects[0]
        .layer_height_profile()
        .expect("Metadata/layer_heights_profile.txt must attach to object 0");
    assert_eq!(prof.knots.len(), 4);
    assert!((prof.knots[0].z_mm - 0.0).abs() < 1e-6);
    assert!((prof.knots[0].height_mm - 0.20).abs() < 1e-6);
    assert!((prof.knots[3].z_mm - 10.0).abs() < 1e-6);
    assert!((prof.knots[3].height_mm - 0.12).abs() < 1e-6);

    // Saving back to 3MF must emit canonical Metadata/layer_heights_profile.txt as well.
    let saved = write_model_3mf_bytes(&model).unwrap();
    {
        let mut zip = ZipArchive::new(Cursor::new(saved.as_slice())).unwrap();
        let mut file = zip.by_name("Metadata/layer_heights_profile.txt").unwrap();
        let mut body = String::new();
        file.read_to_string(&mut body).unwrap();
        assert!(body.contains("object_id=1|"), "{body}");
        assert!(body.contains("10.000000;0.120000"), "{body}");
    }
    let reloaded = load_3mf_bytes(&saved).unwrap();
    let reloaded_prof = reloaded.objects[0]
        .layer_height_profile()
        .expect("reloaded layer_height_profile");
    assert_eq!(reloaded_prof.knots.len(), 4);
    assert!((reloaded_prof.knots[3].height_mm - 0.12).abs() < 1e-6);
}
