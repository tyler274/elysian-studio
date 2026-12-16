//! Parametric geometric & G-code calibration model builders.
//!
//! Each builder produces a real, manifold, bed-ready [`Model`] driven by user
//! parameters alongside per-Z-band custom G-code metadata (or per-object
//! `ModelVolume::config` overrides for multi-coupon flow-rate tests).

use elysian_geom::TriangleMesh;
use glam::Vec3;

use crate::{Instance, Model, ModelObject, ModelVolume, PartPlate};

/// One Z-height calibration band carrying its human label, numeric parameter,
/// and exact G-code command to inject at `z_start_mm`.
#[derive(Debug, Clone, PartialEq)]
pub struct CalibrationZBand {
    pub z_start_mm: f32,
    pub z_end_mm: f32,
    pub label: String,
    pub gcode: String,
    pub value: f64,
}

/// Complete parametric calibration build: geometry + metadata + ready-to-inject
/// Bambu `layer_change_gcode` expression.
#[derive(Debug, Clone)]
pub struct CalibrationBuild {
    pub model: Model,
    pub title: String,
    pub summary: String,
    pub z_bands: Vec<CalibrationZBand>,
    pub layer_change_gcode: String,
}

/// Pressure Advance / Flow Dynamics calibration (`M900 K{k}`).
///
/// Builds a stepped chevron test tower/plate with one horizontal 1.6 mm Z-band
/// per K step (plus a 0.6 mm base plinth) and sharp 90° corners where corner
/// bulging / under-extrusion is clearly visible, paired with per-band `M900 K`
/// G-code overrides.
pub fn build_pa_calibration(start_k: f32, end_k: f32, step_k: f32) -> CalibrationBuild {
    let start = start_k.clamp(0.0, 1.0);
    let end = end_k.clamp(0.0, 1.0);
    let step = step_k.abs().clamp(0.001, 0.25);
    let values = numeric_steps(start, end, step, 24);

    let mut mesh = TriangleMesh::default();
    let base_h = 0.6_f32;
    let band_h = 1.6_f32;

    // Adhesion base plate under the chevron wall.
    append_box(
        &mut mesh,
        Vec3::new(0.0, 0.0, 0.0),
        Vec3::new(64.0, 26.0, base_h),
    );

    let mut z_bands = Vec::with_capacity(values.len());
    for (idx, &k) in values.iter().enumerate() {
        let z0 = base_h + idx as f32 * band_h;
        let z1 = z0 + band_h;
        // Raised chevron V-wall: left straight leg -> sharp 90° apex -> right leg.
        // Alternate slight lip offset every 5th band as a visual ruler tick.
        let wall_t = if idx % 5 == 0 { 2.4 } else { 1.8 };
        // Left arm (x: 4..32, y: 4..4+wall_t)
        append_box(
            &mut mesh,
            Vec3::new(4.0, 4.0, z0),
            Vec3::new(32.0, 4.0 + wall_t, z1),
        );
        // Sharp 90° vertical turn arm (x: 32-wall_t..32, y: 4..20)
        append_box(
            &mut mesh,
            Vec3::new(32.0 - wall_t, 4.0, z0),
            Vec3::new(32.0, 20.0, z1),
        );
        // Right return arm (x: 32-wall_t..60, y: 20-wall_t..20)
        append_box(
            &mut mesh,
            Vec3::new(32.0 - wall_t, 20.0 - wall_t, z0),
            Vec3::new(60.0, 20.0, z1),
        );
        // Ruler tick lug on the left edge every 2nd band for reading K height.
        if idx % 2 == 0 {
            append_box(
                &mut mesh,
                Vec3::new(1.5, 4.0, z0),
                Vec3::new(4.0, 4.0 + wall_t, z1),
            );
        }

        z_bands.push(CalibrationZBand {
            z_start_mm: z0,
            z_end_mm: z1,
            label: format!("K = {k:.3}"),
            gcode: format!("M900 K{k:.3}"),
            value: f64::from(k),
        });
    }

    let layer_change_gcode = format_layer_change_gcode(&z_bands);
    let mut model = Model::from_mesh("PA Calibration Chevron", mesh);
    if let Some(vol) = model
        .objects
        .first_mut()
        .and_then(|o| o.volumes.first_mut())
    {
        vol.config
            .insert("calibration_type".into(), "pressure_advance".into());
        vol.config
            .insert("calibration_start".into(), format!("{start:.4}"));
        vol.config
            .insert("calibration_end".into(), format!("{end:.4}"));
        vol.config
            .insert("calibration_step".into(), format!("{step:.4}"));
    }

    CalibrationBuild {
        model,
        title: "Flow Dynamics (PA) Calibration".into(),
        summary: format!(
            "{} K bands from {:.3} to {:.3} (step {:.3}, M900 K)",
            z_bands.len(),
            start,
            end,
            step
        ),
        z_bands,
        layer_change_gcode,
    }
}

/// Flow Rate calibration multi-coupon plate with per-object `flow_ratio`
/// overrides stored directly on each object's `ModelVolume::config`.
///
/// - `pass == 1`: 9 coupons from `-20%` to `+20%` in `5%` steps (3×3 grid).
/// - `pass == 2` (or other): 10 coupons from `-9%` to `0%` in `1%` steps (2×5 grid).
pub fn build_flow_rate_coupons(pass: u8, base_flow: f32) -> CalibrationBuild {
    let base = base_flow.clamp(0.5, 1.5);
    let (deltas_pct, cols): (Vec<i32>, usize) = if pass <= 1 {
        (vec![-20, -15, -10, -5, 0, 5, 10, 15, 20], 3)
    } else {
        (vec![-9, -8, -7, -6, -5, -4, -3, -2, -1, 0], 5)
    };

    let coupon_w = 24.0_f32;
    let coupon_d = 18.0_f32;
    let coupon_h = 3.2_f32;
    let gap = 6.0_f32;

    let mut objects = Vec::with_capacity(deltas_pct.len());
    let mut z_bands = Vec::with_capacity(deltas_pct.len());

    for (i, &pct) in deltas_pct.iter().enumerate() {
        let col = i % cols;
        let row = i / cols;
        let flow = (base * (1.0 + pct as f32 / 100.0)).clamp(0.5, 1.5);
        let sign = if pct > 0 { "+" } else { "" };
        let label = format!("Flow {sign}{pct}% ({flow:.3})");

        let mut coupon = TriangleMesh::default();
        // Main flat top-surface inspection coupon.
        append_box(
            &mut coupon,
            Vec3::new(0.0, 0.0, 0.0),
            Vec3::new(coupon_w, coupon_d, coupon_h),
        );
        // Raised index bars along the front edge encoding the coupon index (1..N).
        let ticks = (i % 5) + 1;
        for t in 0..ticks {
            let tx = 2.5 + t as f32 * 3.2;
            append_box(
                &mut coupon,
                Vec3::new(tx, 1.5, coupon_h),
                Vec3::new(tx + 1.8, 4.5, coupon_h + 0.8),
            );
        }
        // Second row indicator bar for coupons >= 5.
        if i >= 5 {
            append_box(
                &mut coupon,
                Vec3::new(2.5, 5.5, coupon_h),
                Vec3::new(coupon_w - 2.5, 7.0, coupon_h + 0.8),
            );
        }

        let mut vol = ModelVolume::model_part(label.clone(), coupon.clone(), (i + 1) as u32);
        vol.config.insert("flow_ratio".into(), format!("{flow:.4}"));
        vol.config
            .insert("filament_flow_ratio".into(), format!("{flow:.4}"));
        vol.config.insert("top_shell_layers".into(), "5".into());

        let offset = Vec3::new(
            col as f32 * (coupon_w + gap),
            row as f32 * (coupon_d + gap),
            0.0,
        );
        let obj = ModelObject {
            name: label.clone(),
            mesh: coupon,
            volumes: vec![vol],
            instances: vec![Instance {
                offset,
                rotation_deg: Vec3::ZERO,
                scale: Vec3::ONE,
            }],
            object_id: (i + 1) as u32,
            instance_id: 0,
        };
        objects.push(obj);

        z_bands.push(CalibrationZBand {
            z_start_mm: 0.0,
            z_end_mm: coupon_h,
            label,
            gcode: format!("; coupon {} flow_ratio={flow:.4}", i + 1),
            value: f64::from(flow),
        });
    }

    let n = objects.len();
    let model = Model {
        objects,
        plates: vec![PartPlate {
            name: "Plate 1".into(),
            object_indices: (0..n).collect(),
            locked: false,
        }],
        settings: None,
    };

    CalibrationBuild {
        model,
        title: format!("Flow Rate Calibration — Pass {}", pass.clamp(1, 2)),
        summary: format!(
            "{n} flow coupons around base {base:.3} with per-object flow_ratio overrides"
        ),
        z_bands,
        layer_change_gcode: String::new(),
    }
}

/// Max Volumetric Speed calibration tower (`start_mm3` -> `end_mm3` in `step_mm3`
/// steps).
///
/// Builds a stepped elongated tower with crisp visual step ridges at each 2.0 mm
/// height band and per-Z-band speed-factor (`M220 S{pct}`) metadata.
pub fn build_max_volumetric_tower(start_mm3: f32, end_mm3: f32, step_mm3: f32) -> CalibrationBuild {
    let start = start_mm3.clamp(1.0, 60.0);
    let end = end_mm3.clamp(1.0, 60.0);
    let step = step_mm3.abs().clamp(0.25, 10.0);
    let values = numeric_steps(start, end, step, 30);

    let mut mesh = TriangleMesh::default();
    let base_h = 1.0_f32;
    let band_h = 2.0_f32;
    let width = 46.0_f32;
    let depth = 16.0_f32;
    let wall = 2.0_f32;

    // Base plinth.
    append_box(
        &mut mesh,
        Vec3::new(0.0, 0.0, 0.0),
        Vec3::new(width, depth, base_h),
    );

    let mut z_bands = Vec::with_capacity(values.len());
    for (idx, &mm3) in values.iter().enumerate() {
        let z0 = base_h + idx as f32 * band_h;
        let z1 = z0 + band_h;
        // Hollow perimeter walls (front, back, left, right) so volumetric flow
        // stays continuous on long straight runs.
        append_box(
            &mut mesh,
            Vec3::new(2.0, 2.0, z0),
            Vec3::new(width - 2.0, 2.0 + wall, z1),
        );
        append_box(
            &mut mesh,
            Vec3::new(2.0, depth - 2.0 - wall, z0),
            Vec3::new(width - 2.0, depth - 2.0, z1),
        );
        append_box(
            &mut mesh,
            Vec3::new(2.0, 2.0 + wall, z0),
            Vec3::new(2.0 + wall, depth - 2.0 - wall, z1),
        );
        append_box(
            &mut mesh,
            Vec3::new(width - 2.0 - wall, 2.0 + wall, z0),
            Vec3::new(width - 2.0, depth - 2.0 - wall, z1),
        );
        // Step index notch along the front wall every band; wider every 5th band.
        let tick_w = if idx % 5 == 0 { 4.0 } else { 2.0 };
        append_box(
            &mut mesh,
            Vec3::new(2.0, 0.8, z0),
            Vec3::new(2.0 + tick_w, 2.0, z0 + 0.8),
        );

        let speed_pct = ((mm3 / start.max(0.5)) * 100.0).round().clamp(50.0, 500.0) as i32;
        z_bands.push(CalibrationZBand {
            z_start_mm: z0,
            z_end_mm: z1,
            label: format!("{mm3:.1} mm³/s"),
            gcode: format!("M220 S{speed_pct} ; volumetric_target={mm3:.2}mm3/s"),
            value: f64::from(mm3),
        });
    }

    let layer_change_gcode = format_layer_change_gcode(&z_bands);
    let mut model = Model::from_mesh("Max Volumetric Speed Tower", mesh);
    if let Some(vol) = model
        .objects
        .first_mut()
        .and_then(|o| o.volumes.first_mut())
    {
        vol.config
            .insert("calibration_type".into(), "max_volumetric_speed".into());
        vol.config
            .insert("filament_max_volumetric_speed".into(), format!("{end:.2}"));
    }

    CalibrationBuild {
        model,
        title: "Max Volumetric Speed Tower".into(),
        summary: format!(
            "{} speed bands from {:.1} to {:.1} mm³/s (step {:.1})",
            z_bands.len(),
            start,
            end,
            step
        ),
        z_bands,
        layer_change_gcode,
    }
}

/// Temperature Tower with stacked bridged + overhang + cooling-spire blocks and
/// per-Z-band `M104 S{temp}` G-code table.
pub fn build_temp_tower(start_c: i32, end_c: i32, step_c: i32) -> CalibrationBuild {
    let start = start_c.clamp(150, 340);
    let end = end_c.clamp(150, 340);
    let step = step_c.abs().clamp(1, 50);

    let mut temps = Vec::new();
    let mut cur = start;
    if start >= end {
        while cur >= end && temps.len() < 16 {
            temps.push(cur);
            cur -= step;
        }
    } else {
        while cur <= end && temps.len() < 16 {
            temps.push(cur);
            cur += step;
        }
    }
    if temps.is_empty() {
        temps.push(start);
    }

    let mut mesh = TriangleMesh::default();
    let base_h = 1.4_f32;
    let tier_h = 10.0_f32;
    let bridge_h = 2.0_f32;
    let total_w = 40.0_f32;
    let depth = 12.0_f32;

    // Base plinth.
    append_box(
        &mut mesh,
        Vec3::new(0.0, 0.0, 0.0),
        Vec3::new(total_w + 6.0, depth + 2.0, base_h),
    );

    let mut z_bands = Vec::with_capacity(temps.len());
    for (idx, &temp) in temps.iter().enumerate() {
        let z0 = base_h + idx as f32 * tier_h;
        let z_bridge = z0 + (tier_h - bridge_h);
        let z1 = z0 + tier_h;

        // Left tower pillar (x: 2..11)
        append_box(
            &mut mesh,
            Vec3::new(2.0, 1.0, z0),
            Vec3::new(11.0, 1.0 + depth, z_bridge),
        );
        // Right tower pillar (x: 29..38)
        append_box(
            &mut mesh,
            Vec3::new(29.0, 1.0, z0),
            Vec3::new(38.0, 1.0 + depth, z_bridge),
        );
        // Full-width top bridge spanning the 18 mm open central gap.
        append_box(
            &mut mesh,
            Vec3::new(2.0, 1.0, z_bridge),
            Vec3::new(38.0, 1.0 + depth, z1),
        );
        // Stepped 45° overhang wing protruding off the right pillar.
        for s in 0..4 {
            let sz0 = z0 + s as f32 * 2.0;
            let sz1 = (sz0 + 2.0).min(z1);
            let overhang_x = 38.0 + (s as f32 + 1.0) * 1.6;
            append_box(
                &mut mesh,
                Vec3::new(38.0, 2.5, sz0),
                Vec3::new(overhang_x, depth - 0.5, sz1),
            );
        }
        // Small stringing/cooling test spire standing inside the bridge opening.
        append_tapered_prism(
            &mut mesh,
            Vec3::new(20.0, 1.0 + depth * 0.5, z0),
            1.6,
            0.4,
            tier_h - bridge_h - 1.5,
        );

        z_bands.push(CalibrationZBand {
            z_start_mm: z0,
            z_end_mm: z1,
            label: format!("{temp} °C"),
            gcode: format!("M104 S{temp}"),
            value: f64::from(temp),
        });
    }

    let layer_change_gcode = format_layer_change_gcode(&z_bands);
    let mut model = Model::from_mesh("Temperature Tower", mesh);
    if let Some(vol) = model
        .objects
        .first_mut()
        .and_then(|o| o.volumes.first_mut())
    {
        vol.config
            .insert("calibration_type".into(), "temp_tower".into());
        vol.config
            .insert("nozzle_temperature".into(), format!("{start}"));
    }

    CalibrationBuild {
        model,
        title: "Temperature Tower".into(),
        summary: format!(
            "{} tiers from {} °C to {} °C (step {} °C, M104 S)",
            z_bands.len(),
            start,
            end,
            step
        ),
        z_bands,
        layer_change_gcode,
    }
}

/// Retraction Test twin cone/pillar towers with per-Z-band retraction metadata
/// (`M207 S{mm:.2}`).
pub fn build_retraction_towers(start_mm: f32, end_mm: f32, step_mm: f32) -> CalibrationBuild {
    let start = start_mm.clamp(0.0, 10.0);
    let end = end_mm.clamp(0.0, 10.0);
    let step = step_mm.abs().clamp(0.05, 2.0);
    let values = numeric_steps(start, end, step, 16);

    let mut mesh = TriangleMesh::default();
    let base_h = 1.6_f32;
    let band_h = 4.5_f32;

    // Connecting base pad (38 x 12 x 1.6 mm).
    append_box(
        &mut mesh,
        Vec3::new(0.0, 0.0, 0.0),
        Vec3::new(38.0, 12.0, base_h),
    );

    let left_center = Vec3::new(7.0, 6.0, 0.0);
    let right_center = Vec3::new(31.0, 6.0, 0.0);
    let n = values.len().max(1);

    let mut z_bands = Vec::with_capacity(values.len());
    for (idx, &ret) in values.iter().enumerate() {
        let z0 = base_h + idx as f32 * band_h;
        let z1 = z0 + band_h;
        // Gently taper radius from 4.0 mm at bottom to 1.8 mm at top, with crisp
        // step collar at each band transition so bands are visually identifiable.
        let t0 = idx as f32 / n as f32;
        let t1 = (idx + 1) as f32 / n as f32;
        let r0 = 4.0 - 2.0 * t0;
        let r1 = (4.0 - 2.0 * t1).max(1.5);
        for center in [left_center, right_center] {
            append_tapered_prism(&mut mesh, Vec3::new(center.x, center.y, z0), r0, r1, band_h);
            // Narrow indicator flange at start of each band.
            append_tapered_prism(
                &mut mesh,
                Vec3::new(center.x, center.y, z0),
                r0 + 0.5,
                r0 + 0.5,
                0.6,
            );
        }

        z_bands.push(CalibrationZBand {
            z_start_mm: z0,
            z_end_mm: z1,
            label: format!("{ret:.2} mm"),
            gcode: format!("M207 S{ret:.2} ; retraction_length={ret:.2}mm"),
            value: f64::from(ret),
        });
    }

    let layer_change_gcode = format_layer_change_gcode(&z_bands);
    let mut model = Model::from_mesh("Retraction Twin Towers", mesh);
    if let Some(vol) = model
        .objects
        .first_mut()
        .and_then(|o| o.volumes.first_mut())
    {
        vol.config
            .insert("calibration_type".into(), "retraction".into());
        vol.config
            .insert("retraction_length".into(), format!("{start:.2}"));
    }

    CalibrationBuild {
        model,
        title: "Retraction Twin Towers".into(),
        summary: format!(
            "{} bands from {:.2} to {:.2} mm (step {:.2} mm, M207 S)",
            z_bands.len(),
            start,
            end,
            step
        ),
        z_bands,
        layer_change_gcode,
    }
}

fn numeric_steps(start: f32, end: f32, step: f32, max_steps: usize) -> Vec<f32> {
    let mut out = Vec::new();
    let eps = step * 1e-3;
    if start <= end {
        let mut cur = start;
        while cur <= end + eps && out.len() < max_steps {
            out.push(cur);
            cur += step;
        }
    } else {
        let mut cur = start;
        while cur >= end - eps && out.len() < max_steps {
            out.push(cur);
            cur -= step;
        }
    }
    if out.is_empty() {
        out.push(start);
    }
    out
}

fn format_layer_change_gcode(bands: &[CalibrationZBand]) -> String {
    if bands.is_empty() {
        return String::new();
    }
    let mut out = String::new();
    for (i, band) in bands.iter().enumerate() {
        let cond = if i == 0 {
            format!(
                "{{if layer_z >= {:.2} && layer_z < {:.2}}}",
                band.z_start_mm, band.z_end_mm
            )
        } else if i + 1 == bands.len() {
            format!("{{elsif layer_z >= {:.2}}}", band.z_start_mm)
        } else {
            format!(
                "{{elsif layer_z >= {:.2} && layer_z < {:.2}}}",
                band.z_start_mm, band.z_end_mm
            )
        };
        out.push_str(&cond);
        out.push('\n');
        out.push_str(&band.gcode);
        out.push('\n');
    }
    out.push_str("{endif}\n");
    out
}

/// Append a closed, outward-wound axis-aligned box `[min..max]`.
fn append_box(mesh: &mut TriangleMesh, min: Vec3, max: Vec3) {
    if max.x <= min.x || max.y <= min.y || max.z <= min.z {
        return;
    }
    let base = mesh.vertices.len() as u32;
    let [x0, y0, z0] = [min.x, min.y, min.z];
    let [x1, y1, z1] = [max.x, max.y, max.z];
    mesh.vertices.extend_from_slice(&[
        Vec3::new(x0, y0, z0), // 0
        Vec3::new(x1, y0, z0), // 1
        Vec3::new(x1, y1, z0), // 2
        Vec3::new(x0, y1, z0), // 3
        Vec3::new(x0, y0, z1), // 4
        Vec3::new(x1, y0, z1), // 5
        Vec3::new(x1, y1, z1), // 6
        Vec3::new(x0, y1, z1), // 7
    ]);
    let tris: [[u32; 3]; 12] = [
        // Bottom (-Z)
        [0, 2, 1],
        [0, 3, 2],
        // Top (+Z)
        [4, 5, 6],
        [4, 6, 7],
        // Front (-Y)
        [0, 1, 5],
        [0, 5, 4],
        // Back (+Y)
        [2, 3, 7],
        [2, 7, 6],
        // Left (-X)
        [0, 4, 7],
        [0, 7, 3],
        // Right (+X)
        [1, 2, 6],
        [1, 6, 5],
    ];
    for t in tris {
        mesh.indices.push([base + t[0], base + t[1], base + t[2]]);
    }
}

/// Append a closed, outward-wound tapered octagonal frustum / cylinder.
fn append_tapered_prism(
    mesh: &mut TriangleMesh,
    base_center: Vec3,
    r_bottom: f32,
    r_top: f32,
    height: f32,
) {
    const SEGS: usize = 12;
    if height <= 1e-4 || r_bottom <= 1e-4 || r_top <= 1e-4 {
        return;
    }
    let start = mesh.vertices.len() as u32;
    let z0 = base_center.z;
    let z1 = base_center.z + height;
    // Bottom ring: start..start+SEGS
    for i in 0..SEGS {
        let a = i as f32 / SEGS as f32 * std::f32::consts::TAU;
        mesh.vertices.push(Vec3::new(
            base_center.x + r_bottom * a.cos(),
            base_center.y + r_bottom * a.sin(),
            z0,
        ));
    }
    // Top ring: start+SEGS..start+2*SEGS
    for i in 0..SEGS {
        let a = i as f32 / SEGS as f32 * std::f32::consts::TAU;
        mesh.vertices.push(Vec3::new(
            base_center.x + r_top * a.cos(),
            base_center.y + r_top * a.sin(),
            z1,
        ));
    }
    let bot_c = start + (2 * SEGS) as u32;
    let top_c = bot_c + 1;
    mesh.vertices
        .push(Vec3::new(base_center.x, base_center.y, z0));
    mesh.vertices
        .push(Vec3::new(base_center.x, base_center.y, z1));

    for i in 0..SEGS {
        let next = (i + 1) % SEGS;
        let b0 = start + i as u32;
        let b1 = start + next as u32;
        let t0 = start + SEGS as u32 + i as u32;
        let t1 = start + SEGS as u32 + next as u32;
        // Side quad (outward CCW)
        mesh.indices.push([b0, b1, t1]);
        mesh.indices.push([b0, t1, t0]);
        // Bottom cap (-Z)
        mesh.indices.push([bot_c, b1, b0]);
        // Top cap (+Z)
        mesh.indices.push([top_c, t0, t1]);
    }
}
