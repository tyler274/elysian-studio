//! Gyroid sparse infill (Slic3r `FillGyroid`, simplified wave generator).

use elysian_geom::{unscale, Point, Polygon, Polyline};

use super::{bbox, clip_to_region};

const DENSITY_ADJUST: f64 = 2.44;

pub fn fill(region: &[Polygon], spacing_mm: f64, density: f64, z_mm: f64) -> Vec<Polyline> {
    let Some((min, max)) = bbox(region) else {
        return Vec::new();
    };
    let density_adj = (density * DENSITY_ADJUST).max(0.05);
    let period = spacing_mm / density_adj;
    if period <= 1e-4 {
        return Vec::new();
    }

    let min_x = unscale(min.x);
    let min_y = unscale(min.y);
    let width = unscale(max.x - min.x);
    let height = unscale(max.y - min.y);
    let z = z_mm / period;
    let z_sin = z.sin();
    let z_cos = z.cos();
    let vertical = z_sin.abs() <= z_cos.abs();

    let mut waves = Vec::new();
    let (w, h) = if vertical {
        (height, width)
    } else {
        (width, height)
    };
    let mut y0 = if vertical { -std::f64::consts::PI } else { 0.0 };
    let upper = if vertical { w } else { h };
    let mut flip = !vertical;
    while y0 < upper {
        waves.push(make_wave(
            w, h, y0, period, z_sin, z_cos, vertical, flip, min_x, min_y,
        ));
        y0 += std::f64::consts::PI;
        flip = !flip;
    }
    clip_to_region(waves, region)
}

fn wave_y(x: f64, z_sin: f64, z_cos: f64, vertical: bool, flip: bool) -> f64 {
    if vertical {
        let phase = if z_cos < 0.0 {
            std::f64::consts::PI
        } else {
            0.0
        } + std::f64::consts::PI;
        let a = (x + phase).sin();
        let b = -z_cos;
        let res = z_sin * (x + phase + if flip { std::f64::consts::PI } else { 0.0 }).cos();
        let r = (a * a + b * b).sqrt().max(1e-9);
        a.atan2(r) + (res / r).clamp(-1.0, 1.0).asin() + std::f64::consts::PI
    } else {
        let phase = if z_sin < 0.0 {
            std::f64::consts::PI
        } else {
            0.0
        };
        let a = (x + phase).cos();
        let b = -z_sin;
        let res = z_cos * (x + phase + if flip { 0.0 } else { std::f64::consts::PI }).sin();
        let r = (a * a + b * b).sqrt().max(1e-9);
        (a / r).clamp(-1.0, 1.0).asin()
            + (res / r).clamp(-1.0, 1.0).asin()
            + 0.5 * std::f64::consts::PI
    }
}

#[allow(clippy::too_many_arguments)]
fn make_wave(
    width: f64,
    height: f64,
    offset: f64,
    period: f64,
    z_sin: f64,
    z_cos: f64,
    vertical: bool,
    flip: bool,
    origin_x: f64,
    origin_y: f64,
) -> Polyline {
    let mut pts = Vec::new();
    let dx = period * 0.25;
    let mut x = 0.0;
    while x <= width {
        let mut y = wave_y(x / period, z_sin, z_cos, vertical, flip) * period + offset;
        y = y.clamp(0.0, height);
        let (px, py) = if vertical { (y, x) } else { (x, y) };
        pts.push(Point::from_mm(origin_x + px, origin_y + py));
        x += dx;
    }
    pts
}

#[cfg(test)]
mod tests {
    use super::*;

    fn square(size: f64) -> Polygon {
        vec![
            Point::from_mm(0.0, 0.0),
            Point::from_mm(size, 0.0),
            Point::from_mm(size, size),
            Point::from_mm(0.0, size),
        ]
    }

    #[test]
    fn empty_region_and_zero_spacing_return_empty() {
        assert!(fill(&[], 2.0, 0.15, 1.0).is_empty());
        assert!(fill(&[square(20.0)], 0.0, 0.15, 1.0).is_empty());
    }

    #[test]
    fn waves_stay_inside_region_across_vertical_and_horizontal_z() {
        let reg = vec![square(25.0)];
        for &z in &[0.2, 1.5, 3.0, 4.7] {
            let paths = fill(&reg, 2.5, 0.2, z);
            assert!(!paths.is_empty(), "expected gyroid waves at z={z}");
            for path in &paths {
                assert!(path.len() >= 2);
                for p in path {
                    let (x, y) = p.to_mm();
                    assert!(
                        (-0.05..=25.05).contains(&x) && (-0.05..=25.05).contains(&y),
                        "point ({x}, {y}) escaped 25x25 region at z={z}"
                    );
                }
            }
        }
    }

    #[test]
    fn higher_density_emits_more_total_wave_length() {
        let reg = vec![square(30.0)];
        let total_len = |paths: &[Polyline]| -> f64 {
            paths
                .iter()
                .map(|p| {
                    p.windows(2)
                        .map(|w| {
                            let (x0, y0) = w[0].to_mm();
                            let (x1, y1) = w[1].to_mm();
                            (x1 - x0).hypot(y1 - y0)
                        })
                        .sum::<f64>()
                })
                .sum()
        };
        let low = total_len(&fill(&reg, 2.5, 0.10, 0.6));
        let high = total_len(&fill(&reg, 2.5, 0.35, 0.6));
        assert!(
            high > low * 1.5,
            "higher gyroid density should increase path length: low={low} high={high}"
        );
    }
}
