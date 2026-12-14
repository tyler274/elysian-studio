//! Prime tower (`PrintStep::WipeTower`).
//!
//! C++ `WipeTower` purges into a `prime_tower_width` square at `wipe_tower_x/y`
//! on tool changes. Sparse hatch plus rib walls; layer 0 adds brim.
//! Interface layers, framework spacing, and flat ironing follow the H2C knobs.
//! [`SliceSettings::wipe_tower_skips_sparse_layers`] skips fill on layers with
//! no toolchange, matching `wipe_tower_no_sparse_layers`.

use elysian_config::{FlowRole, SliceSettings, LOOP_CLIPPING_OVER_NOZZLE};
use elysian_geom::{clip_end, offset_polygons, Point, Polygon};
use rayon::prelude::*;

use crate::infill;
use crate::skirt_brim;
use crate::{Layer, SliceResult};

/// Per-object filament/support configuration for [`support_material_on_wipe_tower`].
#[derive(Debug, Clone, Default)]
pub struct SupportWipeTowerObject {
    /// 1-based body filament IDs used by this object (e.g. `[1]` or `[1, 2]`).
    pub object_filaments_1based: Vec<i32>,
    pub enable_support: bool,
    /// 1-based support base filament (`0` = same as model body / default).
    pub support_filament: i32,
    /// 1-based support interface filament (`0` = same as model body / default).
    pub support_interface_filament: i32,
}

/// Bambu Studio `Print::support_material_on_wipe_tower()` (`Print.cpp:3359`).
///
/// Returns `true` iff a wipe tower is active, at least one object has support
/// enabled, and that object's explicit `support_filament` or
/// `support_interface_filament` (1-based, `> 0`) differs from the object's body
/// filament(s):
/// - PLA model + Support-PLA interface → `true`
/// - TPU model + PLA support → `true`
/// - PLA / PETG cross-support interfaces → `true`
/// - Default support filament (`0`) → `false`
/// - Support filament same as model body → `false`
pub fn support_material_on_wipe_tower(
    settings: &SliceSettings,
    objects: &[SupportWipeTowerObject],
) -> bool {
    if !settings.has_wipe_tower() {
        return false;
    }
    let has_any_support = settings.enable_support || objects.iter().any(|o| o.enable_support);
    if !has_any_support {
        return false;
    }
    for obj in objects {
        if !obj.enable_support {
            continue;
        }
        let differs = |fil_1based: i32| -> bool {
            if fil_1based <= 0 {
                return false;
            }
            !obj.object_filaments_1based.contains(&fil_1based)
        };
        if differs(obj.support_filament) || differs(obj.support_interface_filament) {
            return true;
        }
    }
    false
}

/// Convenience check against a single sliced object using `SliceSettings`.
pub fn support_material_on_wipe_tower_for_slice(
    settings: &SliceSettings,
    sliced: &SliceResult,
) -> bool {
    if !settings.has_wipe_tower() || !settings.enable_support {
        return false;
    }
    let mut body = std::collections::BTreeSet::new();
    for layer in &sliced.layers {
        if layer.region_settings.len() > 1 {
            for cfg in &layer.region_settings {
                body.insert(cfg.wall_filament.max(1));
            }
        } else if !layer.outer_walls.is_empty()
            || !layer.inner_walls.is_empty()
            || !layer.infill.is_empty()
            || !layer.solid_infill.is_empty()
        {
            body.insert(settings.wall_filament.max(1));
        }
    }
    if body.is_empty() {
        body.insert(settings.wall_filament.max(1));
    }
    let obj = SupportWipeTowerObject {
        object_filaments_1based: body.into_iter().collect(),
        enable_support: settings.enable_support,
        support_filament: settings.support_filament,
        support_interface_filament: settings.support_interface_filament,
    };
    support_material_on_wipe_tower(settings, &[obj])
}

pub fn apply(layers: &mut [Layer], settings: &SliceSettings) {
    if !settings.has_wipe_tower() || layers.is_empty() {
        return;
    }
    if settings.prime_tower_width_mm <= 1e-6 {
        return;
    }
    let square = tower_square(settings);
    if square.first().map(|p| p.len()).unwrap_or(0) < 3 {
        return;
    }
    let line = settings
        .line_width_for(FlowRole::SparseInfill, false)
        .max(0.2);
    let inner = offset_polygons(&square, -line * 0.5);
    let fill = if inner.is_empty() {
        square.clone()
    } else {
        inner
    };
    // C++ `WipeTower`: sparse stabilization shell on non-toolchange layers (~4–5mm
    // hatch) and a focused prime strip sized by `filament_prime_volume` (mm³) on
    // toolchange layers — instead of triple-stacking dense 35×35mm grids.
    let mut sparse_spacing = (line * 9.0).max(3.6);
    if settings.prime_tower_enable_framework {
        sparse_spacing *= 1.5;
    }
    let flush_scale = (settings.max_flush_volume_mm3() / 800.0).max(1.0).sqrt();
    let prime_scale = if settings.filament_prime_volume > 1e-6 {
        (settings.filament_prime_volume / 45.0)
            .clamp(0.5, 4.0)
            .sqrt()
    } else {
        1.0
    };
    sparse_spacing = (sparse_spacing / (flush_scale * prime_scale)).max(line);

    let clip = settings.nozzle_diameter_mm * LOOP_CLIPPING_OVER_NOZZLE;
    let brim_w = settings.prime_tower_brim_width_mm.max(0.0);
    let brim_loops = if brim_w > 1e-9 {
        (brim_w / line).round().max(1.0) as u32
    } else {
        0
    };
    let skip_sparse = settings.wipe_tower_skips_sparse_layers();
    let n = layers.len();
    let interface = settings.enable_tower_interface_features;
    // Detect which layers actually trigger a toolchange (either intra-layer multi-tool
    // or a cross-layer filament transition); stop building the prime tower after the
    // final toolchange layer (matching C++ `WipeTower::finish_layer`). When a plate
    // uses only one filament (zero toolchanges), skip the prime tower entirely unless
    // Smooth timelapse (`timelapse_type == 1`) requires a parking tower.
    let tc_flags = layer_toolchange_flags(layers, settings);
    let last_tc_layer = tc_flags.iter().rposition(|&f| f);
    if last_tc_layer.is_none() && settings.timelapse_type != 1 {
        for layer in layers.iter_mut() {
            layer.prime_tower.clear();
        }
        return;
    }

    let x0 = settings.wipe_tower_x_mm;
    let y0 = settings.wipe_tower_y_mm;
    let tower_w = settings.prime_tower_width_mm;
    let prime_vol = if settings.filament_prime_volume > 1e-6 {
        settings.filament_prime_volume
    } else {
        45.0
    };

    layers.par_iter_mut().enumerate().for_each(|(i, layer)| {
        let is_tc = tc_flags[i];
        if let Some(last_tc) = last_tc_layer {
            if i > last_tc {
                layer.prime_tower = Vec::new();
                return;
            }
        }
        if skip_sparse && i > 0 && !is_tc {
            layer.prime_tower = Vec::new();
            return;
        }
        let dense = interface && (i < 2 || i + 2 >= n);
        let mut paths = Vec::new();
        let rib_loops = if interface { 2u32 } else { 1 };
        for k in 0..rib_loops {
            let rings = offset_polygons(&square, -line * (0.5 + f64::from(k)));
            for mut ring in rings {
                if let (Some(&first), Some(&last)) = (ring.first(), ring.last()) {
                    if first != last {
                        ring.push(first);
                    }
                }
                let clipped = clip_end(&ring, clip);
                if clipped.len() >= 2 {
                    paths.push(clipped);
                }
            }
        }
        if dense {
            paths.extend(infill::rectilinear_connected(&fill, line, i, 0.0));
        } else if is_tc {
            // Prime only the strip depth needed for `filament_prime_volume` (mm³),
            // plus sparse stabilization for the remainder of the tower footprint.
            let layer_h = layer.height_mm.max(0.05);
            let prime_depth = (prime_vol / (tower_w.max(1.0) * layer_h))
                .clamp(line * 2.0, (tower_w - line).max(line * 2.0));
            let prime_strip = vec![vec![
                Point::from_mm(x0 + line * 0.5, y0 + line * 0.5),
                Point::from_mm(x0 + tower_w - line * 0.5, y0 + line * 0.5),
                Point::from_mm(x0 + tower_w - line * 0.5, y0 + prime_depth),
                Point::from_mm(x0 + line * 0.5, y0 + prime_depth),
            ]];
            paths.extend(infill::rectilinear_connected(&prime_strip, line, i, 0.0));
            if prime_depth + sparse_spacing < tower_w - line {
                let rest = vec![vec![
                    Point::from_mm(x0 + line * 0.5, y0 + prime_depth + line * 0.5),
                    Point::from_mm(x0 + tower_w - line * 0.5, y0 + prime_depth + line * 0.5),
                    Point::from_mm(x0 + tower_w - line * 0.5, y0 + tower_w - line * 0.5),
                    Point::from_mm(x0 + line * 0.5, y0 + tower_w - line * 0.5),
                ]];
                paths.extend(infill::rectilinear_connected(&rest, sparse_spacing, i, 0.0));
            }
        } else {
            paths.extend(infill::rectilinear_connected(&fill, sparse_spacing, i, 0.0));
        }
        if i == 0 && brim_loops > 0 {
            paths.extend(skirt_brim::concentric_loops(&square, 0.0, brim_loops, line));
        }
        if settings.prime_tower_flat_ironing && i + 1 == n {
            paths.extend(infill::concentric(
                &fill,
                (line * 0.4).max(0.08),
                settings.nozzle_diameter_mm * LOOP_CLIPPING_OVER_NOZZLE,
            ));
        }
        layer.prime_tower = paths;
    });
}

fn layer_toolchange_flags(layers: &[Layer], settings: &SliceSettings) -> Vec<bool> {
    let mut flags = vec![false; layers.len()];
    let mut prev_tools: Option<Vec<i32>> = None;
    for (i, layer) in layers.iter().enumerate() {
        let tools = layer_used_filaments(layer, settings);
        if tools.len() > 1 {
            flags[i] = true;
        } else if let (Some(prev), Some(&cur)) = (prev_tools.as_deref(), tools.first()) {
            if !prev.is_empty() && !prev.contains(&cur) {
                flags[i] = true;
            }
        }
        if !tools.is_empty() {
            prev_tools = Some(tools);
        }
    }
    flags
}

fn layer_used_filaments(layer: &Layer, settings: &SliceSettings) -> Vec<i32> {
    use std::collections::BTreeSet;
    let mut ids = BTreeSet::new();
    if layer.region_settings.len() > 1
        && layer.region_outer_walls.len() == layer.region_settings.len()
    {
        for (i, cfg) in layer.region_settings.iter().enumerate() {
            let used = layer
                .region_outer_walls
                .get(i)
                .is_some_and(|p| !p.is_empty())
                || layer
                    .region_inner_walls
                    .get(i)
                    .is_some_and(|p| !p.is_empty())
                || layer
                    .region_gap_infill
                    .get(i)
                    .is_some_and(|p| !p.is_empty());
            if used {
                ids.insert(cfg.wall_filament.max(1));
            }
        }
    } else if !layer.outer_walls.is_empty()
        || !layer.inner_walls.is_empty()
        || !layer.gap_infill.is_empty()
    {
        ids.insert(settings.wall_filament.max(1));
    }
    if layer.region_fills.len() > 1 && layer.region_fills.len() == layer.region_settings.len() {
        for (i, cfg) in layer.region_settings.iter().enumerate() {
            let fills = &layer.region_fills[i];
            if fills.has_sparse() {
                ids.insert(cfg.sparse_infill_filament.max(1));
            }
            if fills.has_solid() {
                ids.insert(cfg.solid_infill_filament.max(1));
            }
        }
    } else {
        if !layer.infill.is_empty() || !layer.combined_infill.is_empty() {
            ids.insert(settings.sparse_infill_filament.max(1));
        }
        if !layer.solid_infill.is_empty()
            || !layer.floating_vertical_shell.is_empty()
            || !layer.top_surface.is_empty()
            || !layer.bottom_surface.is_empty()
            || !layer.bridge.is_empty()
        {
            ids.insert(settings.solid_infill_filament.max(1));
        }
    }
    if !layer.support.is_empty() && settings.support_filament > 0 {
        ids.insert(settings.support_filament);
    }
    if !layer.support_interface.is_empty() && settings.support_interface_filament > 0 {
        ids.insert(settings.support_interface_filament);
    }
    ids.into_iter().collect()
}

fn tower_square(settings: &SliceSettings) -> Vec<Polygon> {
    let x = settings.wipe_tower_x_mm;
    let y = settings.wipe_tower_y_mm;
    let w = settings.prime_tower_width_mm;
    vec![vec![
        Point::from_mm(x, y),
        Point::from_mm(x + w, y),
        Point::from_mm(x + w, y + w),
        Point::from_mm(x, y + w),
    ]]
}

#[cfg(test)]
mod tests {
    use super::*;
    use elysian_config::SliceSettings;

    #[test]
    fn square_sits_at_wipe_tower_origin() {
        let settings = SliceSettings {
            wipe_tower_x_mm: 15.0,
            wipe_tower_y_mm: 194.264,
            prime_tower_width_mm: 35.0,
            ..SliceSettings::default()
        };
        let poly = &tower_square(&settings)[0];
        assert_eq!(poly[0], Point::from_mm(15.0, 194.264));
        assert_eq!(poly[2], Point::from_mm(50.0, 229.264));
    }

    fn dummy_layers(n: usize) -> Vec<Layer> {
        let seg = vec![Point::from_mm(0.0, 0.0), Point::from_mm(10.0, 0.0)];
        (0..n)
            .map(|i| Layer {
                z_mm: 0.2 * i as f64 + 0.1,
                index: i,
                height_mm: 0.2,
                print_z_mm: 0.2 * (i as f64 + 1.0),
                contours: Vec::new(),
                outer_walls: vec![seg.clone()],
                inner_walls: Vec::new(),
                gap_infill: Vec::new(),
                infill_region: Vec::new(),
                infill: vec![seg.clone()],
                combined_infill: Vec::new(),
                combined_infill_height_mm: 0.0,
                solid_infill: Vec::new(),
                floating_vertical_shell: Vec::new(),
                floating_areas: Vec::new(),
                top_surface: Vec::new(),
                bottom_surface: Vec::new(),
                bridge: Vec::new(),
                support: Vec::new(),
                support_interface: Vec::new(),
                support_region: Vec::new(),
                skirt: Vec::new(),
                brim: Vec::new(),
                ironing: Vec::new(),
                support_ironing: Vec::new(),
                prime_tower: Vec::new(),
                top_region: Vec::new(),
                support_enforcer: Vec::new(),
                support_blocker: Vec::new(),
                region_infill: Vec::new(),
                region_settings: Vec::new(),
                region_outer_walls: Vec::new(),
                region_inner_walls: Vec::new(),
                region_gap_infill: Vec::new(),
                region_fills: Vec::new(),
                lift_overhangs: Vec::new(),
            })
            .collect()
    }

    #[test]
    fn single_filament_plate_in_multifilament_project_skips_prime_tower() {
        let settings = SliceSettings {
            enable_prime_tower: true,
            filament_count: 3,
            wall_filament: 1,
            sparse_infill_filament: 1,
            solid_infill_filament: 1,
            prime_tower_width_mm: 35.0,
            ..SliceSettings::default()
        };
        let mut layers = dummy_layers(5);
        apply(&mut layers, &settings);
        assert!(
            layers.iter().all(|l| l.prime_tower.is_empty()),
            "single-filament plate inside multi-filament project must skip prime tower"
        );
    }

    #[test]
    fn interface_ribs_and_ironing_add_paths() {
        let mut settings = SliceSettings {
            enable_prime_tower: true,
            filament_count: 2,
            wall_filament: 1,
            sparse_infill_filament: 2,
            prime_tower_width_mm: 35.0,
            enable_tower_interface_features: false,
            prime_tower_flat_ironing: false,
            ..SliceSettings::default()
        };
        let mut off = dummy_layers(5);
        apply(&mut off, &settings);
        let sparse = off[2].prime_tower.len();
        settings.enable_tower_interface_features = true;
        settings.prime_tower_flat_ironing = true;
        settings.prime_tower_enable_framework = true;
        let mut on = dummy_layers(5);
        apply(&mut on, &settings);
        assert!(
            on[0].prime_tower.len() > sparse,
            "interface ribs should add a second wall: sparse={sparse} interface={}",
            on[0].prime_tower.len()
        );
        assert!(
            on[4].prime_tower.len() > on[2].prime_tower.len(),
            "flat ironing should densify the last layer"
        );
    }

    #[test]
    fn flush_matrix_densifies_sparse_hatch() {
        let mut settings = SliceSettings {
            enable_prime_tower: true,
            filament_count: 2,
            wall_filament: 1,
            sparse_infill_filament: 2,
            prime_tower_width_mm: 35.0,
            ..SliceSettings::default()
        };
        let mut sparse = dummy_layers(3);
        // Only layer 2 triggers a toolchange; layer 1 uses sparse stabilization hatch.
        sparse[0].infill.clear();
        sparse[1].infill.clear();
        apply(&mut sparse, &settings);
        settings.flush_volumes_mm3 = vec![0.0, 3200.0, 3200.0, 0.0];
        let mut dense = dummy_layers(3);
        dense[0].infill.clear();
        dense[1].infill.clear();
        apply(&mut dense, &settings);
        assert!(
            dense[1].prime_tower.iter().map(|p| p.len()).sum::<usize>()
                >= sparse[1].prime_tower.iter().map(|p| p.len()).sum::<usize>(),
            "larger flush volume should pack more tower hatch"
        );
    }
}
