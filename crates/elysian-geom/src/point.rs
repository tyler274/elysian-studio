//! Integer 2D points in scaled millimeters.

use std::ops::{Add, Sub};

/// Scale from millimeters to integer clipper units (Slic3r `SCALING_FACTOR`).
pub const SCALING_FACTOR: i64 = 1_000_000;
pub const SCALING_FACTOR_F64: f64 = 1_000_000.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Point {
    pub x: i64,
    pub y: i64,
}

impl Point {
    pub const fn new(x: i64, y: i64) -> Self {
        Self { x, y }
    }

    pub fn from_mm(x: f64, y: f64) -> Self {
        Self {
            x: scale(x),
            y: scale(y),
        }
    }

    pub fn to_mm(self) -> (f64, f64) {
        (unscale(self.x), unscale(self.y))
    }

    pub fn distance_mm(self, other: Self) -> f64 {
        let dx = unscale(self.x - other.x);
        let dy = unscale(self.y - other.y);
        (dx * dx + dy * dy).sqrt()
    }
}

/// C++ `Polyline::clip_end`: drop `max_len_mm` from the tail.
pub fn clip_end(path: &[Point], max_len_mm: f64) -> Vec<Point> {
    let mut pts = path.to_vec();
    let mut remaining = max_len_mm * SCALING_FACTOR_F64;
    while remaining > 0.0 {
        let Some(last) = pts.pop() else {
            break;
        };
        let Some(prev) = pts.last() else {
            break;
        };
        let (lx, ly) = (last.x as f64, last.y as f64);
        let (dx, dy) = (prev.x as f64 - lx, prev.y as f64 - ly);
        let length_squared = dx * dx + dy * dy;
        if length_squared > remaining * remaining {
            let t = remaining / length_squared.sqrt();
            // Match Slic3r's coord_t cast: truncate the scaled coordinates.
            pts.push(Point::new((lx + dx * t) as i64, (ly + dy * t) as i64));
            break;
        }
        remaining -= length_squared.sqrt();
    }
    pts
}

impl Add for Point {
    type Output = Self;
    fn add(self, rhs: Self) -> Self {
        Self::new(self.x + rhs.x, self.y + rhs.y)
    }
}

impl Sub for Point {
    type Output = Self;
    fn sub(self, rhs: Self) -> Self {
        Self::new(self.x - rhs.x, self.y - rhs.y)
    }
}

pub fn scale(mm: f64) -> i64 {
    (mm * SCALING_FACTOR_F64).round() as i64
}

pub fn unscale(v: i64) -> f64 {
    v as f64 / SCALING_FACTOR_F64
}

/// Closed or open ring of scaled points. Callers treat the last→first edge as
/// closed for polygons.
pub type Polygon = Vec<Point>;
pub type Polyline = Vec<Point>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clip_end_applies_tiny_positive_distances() {
        let path = [Point::new(0, 0), Point::new(1000, 0)];
        for units in [1, 50, 100] {
            assert_eq!(
                clip_end(&path, unscale(units)),
                [path[0], Point::new(1000 - units, 0)]
            );
        }
    }

    #[test]
    fn clip_end_overclip_removes_final_point_but_exact_length_keeps_it() {
        let path = [
            Point::new(0, 0),
            Point::new(3000, 4000),
            Point::new(6000, 8000),
        ];
        assert_eq!(clip_end(&path, unscale(5000)), path[..2]);
        assert_eq!(clip_end(&path, unscale(10000)), path[..1]);
        assert!(clip_end(&path, unscale(10001)).is_empty());
    }

    #[test]
    fn clip_end_positive_distance_removes_singleton() {
        assert!(clip_end(&[Point::new(7, 9)], unscale(1)).is_empty());
        assert!(clip_end(&[], unscale(1)).is_empty());
    }

    #[test]
    fn clip_end_nonpositive_distance_preserves_points() {
        let path = [Point::new(0, 0), Point::new(0, 0), Point::new(3, 4)];
        for distance in [0.0, -1.0] {
            assert_eq!(clip_end(&path, distance), path);
            assert_eq!(clip_end(&path[..1], distance), path[..1]);
        }
    }

    #[test]
    fn clip_end_repeated_points_stop_only_when_distance_is_consumed() {
        let a = Point::new(0, 0);
        let b = Point::new(3, 4);
        let path = [a, a, b, b];
        assert_eq!(clip_end(&path, unscale(5)), [a, a]);
        assert!(clip_end(&path, unscale(6)).is_empty());
        assert!(clip_end(&[a, a, a], unscale(1)).is_empty());
        assert_eq!(clip_end(&path, unscale(1)), [a, a, Point::new(2, 3)]);
    }

    #[test]
    fn clip_end_interpolation_truncates_toward_zero_in_scaled_coordinates() {
        // C++ casts the interpolated scaled vector to coord_t, rather than rounding.
        for sign in [-1, 1] {
            let path = [Point::new(0, 0), Point::new(sign * 3000, sign * 4000)];
            assert_eq!(
                clip_end(&path, unscale(502)),
                [path[0], Point::new(sign * 2698, sign * 3598)]
            );
            let path = [Point::new(0, 0), Point::new(sign * 1000, 0)];
            assert_eq!(
                clip_end(&path, 0.25 / SCALING_FACTOR_F64),
                [path[0], Point::new(sign * 999, 0)]
            );
        }
    }

    #[test]
    fn clip_end_shortens_closed_square() {
        let path = vec![
            Point::from_mm(0.0, 0.0),
            Point::from_mm(10.0, 0.0),
            Point::from_mm(10.0, 10.0),
            Point::from_mm(0.0, 10.0),
            Point::from_mm(0.0, 0.0),
        ];
        let clipped = clip_end(&path, 0.06);
        assert_eq!(clipped.len(), 5);
        let (x, y) = clipped.last().unwrap().to_mm();
        assert!(x.abs() < 1e-6, "{x}");
        assert!((y - 0.06).abs() < 1e-6, "{y}");
    }
}
