//! `PrintObjectStep::Ironing`: low-flow recross of top / solid shells.

use elysian_config::{IroningPattern, IroningType, SliceSettings};
use elysian_geom::offset_polygons;
use rayon::prelude::*;

use crate::infill;
use crate::Layer;

pub fn apply(layers: &mut [Layer], settings: &SliceSettings) {
    if layers.is_empty() || settings.ironing_type == IroningType::NoIroning {
        return;
    }

    let n = layers.len();
    let inset = if settings.ironing_inset_mm <= 0.0 {
        0.5 * settings.nozzle_diameter_mm
    } else {
        settings.ironing_inset_mm
    };
    let spacing = settings.ironing_spacing_mm.max(0.02);

    layers.par_iter_mut().enumerate().for_each(|(i, layer)| {
        let area = ironing_area(settings.ironing_type, i, n, layer);
        if area.is_empty() {
            return;
        }
        let inset_area = offset_polygons(&area, -inset);
        if inset_area.is_empty() {
            return;
        }
        layer.ironing = match settings.ironing_pattern {
            IroningPattern::Concentric => infill::concentric(
                &inset_area,
                spacing,
                settings.nozzle_diameter_mm * elysian_config::LOOP_CLIPPING_OVER_NOZZLE,
            ),
            IroningPattern::Rectilinear => infill::rectilinear_connected(
                &inset_area,
                spacing,
                i,
                settings.ironing_angle_deg(),
            ),
        };
    });
}

fn ironing_area(
    kind: IroningType,
    i: usize,
    n: usize,
    layer: &Layer,
) -> Vec<elysian_geom::Polygon> {
    match kind {
        IroningType::NoIroning => Vec::new(),
        IroningType::TopSurfaces => layer.top_region.clone(),
        IroningType::TopmostOnly if i + 1 == n => {
            if layer.top_region.is_empty() {
                layer.infill_region.clone()
            } else {
                layer.top_region.clone()
            }
        }
        IroningType::TopmostOnly => Vec::new(),
        IroningType::AllSolid => {
            if layer.infill.is_empty() {
                layer.infill_region.clone()
            } else {
                layer.top_region.clone()
            }
        }
    }
}
