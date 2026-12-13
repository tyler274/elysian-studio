//! Skirt and outer brim (`PrintStep::SkirtBrim`).

use elysian_config::SliceSettings;
use elysian_geom::{difference_polygons, offset_polygons, Polygon, Polyline};

use crate::clip::subtract_polylines;

/// Closed concentric loops, innermost at `start_mm`, `loops` rings at `spacing_mm`.
/// Returned outermost-first (print order).
pub fn concentric_loops(
    contours: &[Polygon],
    start_mm: f64,
    loops: u32,
    spacing_mm: f64,
) -> Vec<Polyline> {
    if contours.is_empty() || loops == 0 || spacing_mm <= 0.0 {
        return Vec::new();
    }
    let mut out = Vec::new();
    for i in 0..loops {
        let offset = start_mm + spacing_mm * (i as f64 + 0.5);
        let rings = offset_polygons(contours, offset);
        out.extend(rings.into_iter().filter(|r| r.len() >= 3));
    }
    out.reverse();
    out
}

#[allow(dead_code)]
pub fn brim(contours: &[Polygon], settings: &SliceSettings) -> Vec<Polyline> {
    if !settings.has_outer_brim() {
        return Vec::new();
    }
    let w = settings.line_width_for(elysian_config::FlowRole::ExternalPerimeter, true);
    let loops = (settings.brim_width_mm / w).round().max(1.0) as u32;
    concentric_loops(contours, settings.brim_object_gap_mm.max(0.0), loops, w)
}

/// C++ `Brim.cpp` `configBrimWidthByVolumeGroups`: evaluate whether an object
/// needs an automatic brim based on its first-layer footprint second moment,
/// height, and print speed. Stable parts (e.g. a 20 mm PLA cube or flat chassis)
/// return `0.0` (no brim), while tall/narrow parts get an automatic brim width.
pub fn auto_brim_width_mm(
    contours: &[Polygon],
    object_height_mm: f64,
    settings: &SliceSettings,
) -> f64 {
    if contours.is_empty() || !object_height_mm.is_finite() || object_height_mm <= 0.0 {
        return 0.0;
    }
    let mut min_x = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    let mut total_area = 0.0_f64;
    for poly in contours {
        if poly.len() < 3 {
            continue;
        }
        let mut area2 = 0.0_f64;
        for i in 0..poly.len() {
            let (x0, y0) = poly[i].to_mm();
            let (x1, y1) = poly[(i + 1) % poly.len()].to_mm();
            min_x = min_x.min(x0);
            max_x = max_x.max(x0);
            min_y = min_y.min(y0);
            max_y = max_y.max(y0);
            area2 += x0 * y1 - x1 * y0;
        }
        total_area += area2 * 0.5;
    }
    if !min_x.is_finite() || !min_y.is_finite() {
        return 0.0;
    }
    let bbox_x = (max_x - min_x).max(0.0);
    let bbox_y = (max_y - min_y).max(0.0);
    if bbox_x <= 1e-6 || bbox_y <= 1e-6 {
        return 0.0;
    }
    let area = total_area.abs().max(1e-3);
    // Approximate second moments about centroidal axes scaled by actual fill fraction
    // relative to the bounding box (exact for rectangles, conservative for shells/holes).
    let fill_ratio = (area / (bbox_x * bbox_y)).clamp(0.05, 1.0);
    let i_xx = (bbox_x * bbox_y.powi(3) / 12.0) * fill_ratio;
    let i_yy = (bbox_y * bbox_x.powi(3) / 12.0) * fill_ratio;
    let thermal_len = bbox_x.hypot(bbox_y);

    let max_speed = settings
        .print_speed_mm_s
        .max(settings.inner_wall_speed_mm_s)
        .max(settings.infill_speed_mm_s)
        .clamp(30.0, 500.0);
    // Adhesion multiplier: high-warp engineering filaments need more brim.
    let adhesion = match settings.filament_type.to_ascii_uppercase().as_str() {
        "ABS" | "ASA" | "PC" | "PA" | "PA-CF" | "PA6-CF" => 1.5,
        _ => 1.0,
    };

    let height = object_height_mm;
    let height_to_area = (height / i_xx * bbox_y).max(height / i_yy * bbox_x) * height / 1920.0;
    let mut width = (adhesion * (height_to_area * max_speed))
        .min(18.0)
        .min(1.5 * thermal_len);
    // C++ Brim.cpp:800: small brims (< 5 mm and < 1.5 * diagonal) are omitted.
    if width < 5.0 && width < 1.5 * thermal_len {
        width = 0.0;
    }
    if width > 18.0 {
        width = 18.0;
    }
    width
}

/// Generate outer brim for a sliced object, respecting `BrimType::AutoBrim`
/// stability heuristics (`Brim.cpp`) vs explicit `OuterOnly` / `OuterAndInner`.
pub fn brim_for_object(
    contours: &[Polygon],
    object_height_mm: f64,
    settings: &SliceSettings,
) -> (Vec<Polyline>, f64) {
    if !settings.has_outer_brim() {
        return (Vec::new(), 0.0);
    }
    let width_mm = match settings.brim_type {
        elysian_config::BrimType::AutoBrim => {
            auto_brim_width_mm(contours, object_height_mm, settings)
        }
        elysian_config::BrimType::OuterOnly
        | elysian_config::BrimType::OuterAndInner
        | elysian_config::BrimType::BrimEars => settings.brim_width_mm,
        elysian_config::BrimType::NoBrim | elysian_config::BrimType::InnerOnly => 0.0,
    };
    if width_mm <= 1e-6 {
        return (Vec::new(), 0.0);
    }
    let w = settings.line_width_for(elysian_config::FlowRole::ExternalPerimeter, true);
    let loops = (width_mm / w).round().max(1.0) as u32;
    let paths = concentric_loops(contours, settings.brim_object_gap_mm.max(0.0), loops, w);
    (paths, width_mm)
}

pub fn skirt(footprint: &[Polygon], settings: &SliceSettings) -> Vec<Polyline> {
    if !settings.has_skirt() {
        return Vec::new();
    }
    let brim_outer = if settings.draft_shield != elysian_config::DraftShield::Disabled {
        0.0
    } else if settings.has_outer_brim() {
        settings.brim_object_gap_mm.max(0.0) + settings.brim_width_mm
    } else {
        0.0
    };
    let start = brim_outer + settings.skirt_distance_mm;
    concentric_loops(
        footprint,
        start,
        settings.skirt_loops,
        settings.line_width_for(elysian_config::FlowRole::ExternalPerimeter, true),
    )
}

fn skirt_spacing_mm(settings: &SliceSettings) -> f64 {
    settings.line_width_for(elysian_config::FlowRole::ExternalPerimeter, true)
}

/// Skirt extrusion band: outermost loop grown by half spacing minus innermost
/// shrunk by half spacing (C++ `Brim.cpp` `skirt_outers` / `skirt_inners`).
fn skirt_annulus(skirt: &[Polyline], spacing_mm: f64) -> Vec<Polygon> {
    if skirt.is_empty() || spacing_mm <= 0.0 {
        return Vec::new();
    }
    let half = spacing_mm / 2.0;
    let inners = offset_polygons(std::slice::from_ref(skirt.last().unwrap()), -half);
    let outers = offset_polygons(std::slice::from_ref(&skirt[0]), half);
    difference_polygons(&outers, &inners)
}

/// C++ `make_brim`: when draft shield is on and `skirt_distance < brim_width`,
/// difference brim loops against the skirt annulus so the shield can print.
pub fn trim_brim_for_draft_shield(
    brim: Vec<Polyline>,
    skirt: &[Polyline],
    settings: &SliceSettings,
) -> Vec<Polyline> {
    if brim.is_empty()
        || skirt.is_empty()
        || settings.draft_shield == elysian_config::DraftShield::Disabled
        || settings.skirt_distance_mm >= settings.brim_width_mm
    {
        return brim;
    }
    let annulus = skirt_annulus(skirt, skirt_spacing_mm(settings));
    if annulus.is_empty() {
        return brim;
    }
    subtract_polylines(&brim, &annulus)
}

#[cfg(test)]
mod tests {
    use super::*;
    use elysian_config::SliceSettings;
    use elysian_geom::Point;

    fn square(size_mm: f64) -> Polygon {
        vec![
            Point::from_mm(0.0, 0.0),
            Point::from_mm(size_mm, 0.0),
            Point::from_mm(size_mm, size_mm),
            Point::from_mm(0.0, size_mm),
        ]
    }

    fn min_x(path: &Polyline) -> f64 {
        path.iter()
            .map(|p| p.to_mm().0)
            .fold(f64::INFINITY, f64::min)
    }

    #[test]
    fn brim_object_gap_offsets_innermost_loop() {
        let contour = square(20.0);
        let mut settings = SliceSettings {
            line_width_mm: 0.42,
            brim_width_mm: 1.26,
            ..SliceSettings::default()
        };
        let flush = brim(std::slice::from_ref(&contour), &settings);
        assert_eq!(flush.len(), 3);
        settings.brim_object_gap_mm = 0.5;
        let gapped = brim(std::slice::from_ref(&contour), &settings);
        assert_eq!(gapped.len(), 3);
        let flush_inner = min_x(flush.last().unwrap());
        let gapped_inner = min_x(gapped.last().unwrap());
        assert!(
            (gapped_inner - (flush_inner - 0.5)).abs() < 0.05,
            "innermost brim should move out by the gap: flush={flush_inner} gapped={gapped_inner}"
        );
        settings.brim_type = elysian_config::BrimType::NoBrim;
        assert!(brim(&[contour], &settings).is_empty());
    }

    #[test]
    fn skirt_clears_gapped_brim() {
        let contour = square(20.0);
        let settings = SliceSettings {
            line_width_mm: 0.42,
            brim_width_mm: 1.26,
            brim_object_gap_mm: 0.5,
            skirt_loops: 1,
            skirt_distance_mm: 2.0,
            ..SliceSettings::default()
        };
        let brim_paths = brim(std::slice::from_ref(&contour), &settings);
        let skirt_paths = skirt(&[contour], &settings);
        let brim_outer = brim_paths.iter().map(min_x).fold(f64::INFINITY, f64::min);
        let skirt_inner = min_x(skirt_paths.last().unwrap());
        assert!(
            skirt_inner < brim_outer - 1.5,
            "skirt should sit outside the gapped brim: brim_outer={brim_outer} skirt_inner={skirt_inner}"
        );
    }

    #[test]
    fn skirt_height_zero_emits_no_loops() {
        let contour = square(20.0);
        let settings = SliceSettings {
            skirt_loops: 2,
            skirt_height: 0,
            ..SliceSettings::default()
        };
        assert!(skirt(&[contour], &settings).is_empty());
    }

    #[test]
    fn draft_shield_limited_height_zero_still_emits() {
        let contour = square(20.0);
        let settings = SliceSettings {
            skirt_loops: 2,
            skirt_height: 0,
            draft_shield: elysian_config::DraftShield::Limited,
            ..SliceSettings::default()
        };
        assert_eq!(skirt(&[contour], &settings).len(), 2);
    }

    #[test]
    fn draft_shield_ignores_brim_when_placing_skirt() {
        let contour = square(20.0);
        let mut settings = SliceSettings {
            line_width_mm: 0.42,
            brim_width_mm: 5.0,
            brim_object_gap_mm: 0.5,
            skirt_loops: 1,
            skirt_distance_mm: 2.0,
            ..SliceSettings::default()
        };
        let with_brim = skirt(std::slice::from_ref(&contour), &settings);
        settings.draft_shield = elysian_config::DraftShield::Enabled;
        let shielded = skirt(&[contour], &settings);
        let brim_clearance = min_x(with_brim.last().unwrap());
        let shield_inner = min_x(shielded.last().unwrap());
        assert!(
            shield_inner > brim_clearance + 3.0,
            "draft shield sits skirt_distance from the object, not outside brim: shield={shield_inner} brim_clearance={brim_clearance}"
        );
    }

    fn path_length_mm(paths: &[Polyline]) -> f64 {
        paths
            .iter()
            .map(|path| {
                path.windows(2)
                    .map(|w| {
                        let (ax, ay) = w[0].to_mm();
                        let (bx, by) = w[1].to_mm();
                        ((bx - ax).hypot(by - ay)).abs()
                    })
                    .sum::<f64>()
            })
            .sum()
    }

    fn shield_brim_settings() -> (Polygon, SliceSettings) {
        let settings = SliceSettings {
            line_width_mm: 0.5,
            initial_layer_line_width_mm: 0.0,
            brim_width_mm: 5.0,
            brim_object_gap_mm: 0.0,
            skirt_loops: 1,
            skirt_height: 1,
            skirt_distance_mm: 2.0,
            draft_shield: elysian_config::DraftShield::Enabled,
            ..SliceSettings::default()
        };
        (square(20.0), settings)
    }

    #[test]
    fn draft_shield_drops_brim_rings_that_overlap_skirt() {
        let (contour, settings) = shield_brim_settings();
        let raw = brim(std::slice::from_ref(&contour), &settings);
        let skirt_paths = skirt(&[contour], &settings);
        let trimmed = trim_brim_for_draft_shield(raw.clone(), &skirt_paths, &settings);
        let annulus = skirt_annulus(&skirt_paths, skirt_spacing_mm(&settings));
        assert!(!annulus.is_empty());
        assert!(
            path_length_mm(&trimmed) < path_length_mm(&raw) * 0.95,
            "trimmed={} raw={}",
            path_length_mm(&trimmed),
            path_length_mm(&raw)
        );
        assert!(!trimmed.is_empty());
        let leftover_in_annulus = crate::clip::clip_polylines(&trimmed, &annulus);
        assert!(
            leftover_in_annulus.is_empty(),
            "brim should not occupy the skirt band, leftover={}",
            leftover_in_annulus.len()
        );
    }

    #[test]
    fn draft_shield_keeps_brim_when_skirt_clears_it() {
        let (contour, mut settings) = shield_brim_settings();
        settings.brim_width_mm = 1.0;
        let raw = brim(std::slice::from_ref(&contour), &settings);
        let skirt_paths = skirt(&[contour], &settings);
        let trimmed = trim_brim_for_draft_shield(raw.clone(), &skirt_paths, &settings);
        assert_eq!(trimmed.len(), raw.len());
        assert!((path_length_mm(&trimmed) - path_length_mm(&raw)).abs() < 1e-9);
    }

    #[test]
    fn no_draft_shield_leaves_brim_intact() {
        let (contour, mut settings) = shield_brim_settings();
        settings.draft_shield = elysian_config::DraftShield::Disabled;
        let raw = brim(std::slice::from_ref(&contour), &settings);
        let skirt_paths = skirt(&[contour], &settings);
        let trimmed = trim_brim_for_draft_shield(raw.clone(), &skirt_paths, &settings);
        assert_eq!(trimmed.len(), raw.len());
    }
}
