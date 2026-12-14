//! `PrintObjectStep::Ironing`: low-flow recross of top / solid shells.
//!
//! Honors both project-level and per-object / per-volume `region_settings`
//! ironing overrides (`ironing_type`, `ironing_spacing`, `ironing_inset`,
//! `ironing_pattern`, `ironing_direction`).

use elysian_config::{IroningPattern, IroningType, SliceSettings};
use elysian_geom::{offset_polygons, Polygon, Polyline};
use rayon::prelude::*;

use crate::infill;
use crate::Layer;

pub fn apply(layers: &mut [Layer], settings: &SliceSettings) {
    if layers.is_empty() {
        return;
    }

    let any_region_ironing = layers.iter().any(|layer| {
        layer
            .region_settings
            .iter()
            .any(|cfg| cfg.ironing_type != IroningType::NoIroning)
    });
    if settings.ironing_type == IroningType::NoIroning && !any_region_ironing {
        return;
    }

    let n = layers.len();
    let max_regions = layers
        .iter()
        .map(|layer| layer.region_settings.len())
        .max()
        .unwrap_or(0);
    // Track each region's highest populated layer so per-object `TopmostOnly`
    // irons that object's top surface even when a taller object shares the plate.
    let mut region_last_layer = vec![0usize; max_regions];
    for (i, layer) in layers.iter().enumerate() {
        for (r, last_slot) in region_last_layer
            .iter_mut()
            .enumerate()
            .take(layer.region_settings.len())
        {
            let has_geom = layer
                .region_infill
                .get(r)
                .is_some_and(|polys| !polys.is_empty())
                || layer
                    .region_fills
                    .get(r)
                    .is_some_and(|rf| !rf.top_region.is_empty());
            if has_geom {
                *last_slot = i;
            }
        }
    }

    layers.par_iter_mut().enumerate().for_each(|(i, layer)| {
        let per_region = !layer.region_settings.is_empty()
            && layer.region_fills.len() == layer.region_settings.len();
        if per_region {
            let mut combined = Vec::new();
            for r in 0..layer.region_settings.len() {
                let cfg = &layer.region_settings[r];
                if cfg.ironing_type == IroningType::NoIroning {
                    layer.region_fills[r].ironing.clear();
                    continue;
                }
                let is_topmost = i == region_last_layer.get(r).copied().unwrap_or(n - 1);
                let top_region = &layer.region_fills[r].top_region;
                let infill_region = layer.region_infill.get(r).map_or(&[][..], Vec::as_slice);
                let has_sparse = layer.region_fills[r].has_sparse();
                let area = ironing_area_for(
                    cfg.ironing_type,
                    is_topmost,
                    top_region,
                    infill_region,
                    has_sparse,
                );
                let paths = generate_ironing_paths(&area, cfg, i);
                combined.extend(paths.iter().cloned());
                layer.region_fills[r].ironing = paths;
            }
            layer.ironing = combined;
        } else if settings.ironing_type != IroningType::NoIroning {
            let area = ironing_area_for(
                settings.ironing_type,
                i + 1 == n,
                &layer.top_region,
                &layer.infill_region,
                !layer.infill.is_empty(),
            );
            layer.ironing = generate_ironing_paths(&area, settings, i);
        }
    });
}

fn generate_ironing_paths(
    area: &[Polygon],
    settings: &SliceSettings,
    layer_idx: usize,
) -> Vec<Polyline> {
    if area.is_empty() {
        return Vec::new();
    }
    let inset = if settings.ironing_inset_mm <= 0.0 {
        0.5 * settings.nozzle_diameter_mm
    } else {
        settings.ironing_inset_mm
    };
    let spacing = settings.ironing_spacing_mm.max(0.02);
    let inset_area = offset_polygons(area, -inset);
    if inset_area.is_empty() {
        return Vec::new();
    }
    match settings.ironing_pattern {
        IroningPattern::Concentric => infill::concentric(
            &inset_area,
            spacing,
            settings.nozzle_diameter_mm * elysian_config::LOOP_CLIPPING_OVER_NOZZLE,
        ),
        IroningPattern::Rectilinear => infill::rectilinear_connected(
            &inset_area,
            spacing,
            layer_idx,
            settings.ironing_angle_deg(),
        ),
    }
}

fn ironing_area_for(
    kind: IroningType,
    is_topmost: bool,
    top_region: &[Polygon],
    infill_region: &[Polygon],
    has_sparse: bool,
) -> Vec<Polygon> {
    match kind {
        IroningType::NoIroning => Vec::new(),
        IroningType::TopSurfaces => top_region.to_vec(),
        IroningType::TopmostOnly if is_topmost => {
            if top_region.is_empty() {
                infill_region.to_vec()
            } else {
                top_region.to_vec()
            }
        }
        IroningType::TopmostOnly => Vec::new(),
        IroningType::AllSolid => {
            if !has_sparse {
                infill_region.to_vec()
            } else {
                top_region.to_vec()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use elysian_config::{IroningType, SliceSettings};
    use elysian_geom::TriangleMesh;
    use elysian_model::ModelVolume;
    use glam::Vec3;

    use crate::slice_volumes;

    #[test]
    fn per_volume_ironing_override_applies_when_project_is_no_ironing() {
        let mut part_a = ModelVolume::model_part("ironed", TriangleMesh::cube(20.0), 1);
        part_a.config.insert("ironing_type".into(), "top".into());
        part_a.config.insert("ironing_spacing".into(), "0.1".into());
        part_a.config.insert("ironing_flow".into(), "15%".into());

        let mut mesh_b = TriangleMesh::cube(20.0);
        mesh_b.translate(Vec3::new(35.0, 0.0, 0.0));
        let part_b = ModelVolume::model_part("plain", mesh_b, 2);

        let settings = SliceSettings {
            ironing_type: IroningType::NoIroning,
            ..SliceSettings::default()
        };
        let sliced = slice_volumes(&[part_a, part_b], &settings).unwrap();
        let top = sliced.layers.last().expect("top layer");
        assert!(
            !top.ironing.is_empty(),
            "per-volume ironing_type=top must produce ironing paths even when project is no ironing"
        );
        // Verify all ironing points belong to part_a (X <= 22 mm), not part_b (X >= 35 mm).
        for path in &top.ironing {
            for pt in path {
                let x_mm = elysian_geom::unscale(pt.x);
                assert!(
                    x_mm < 25.0,
                    "plain sibling part_b must not be ironed, got x={x_mm:.2}"
                );
            }
        }
    }
}
