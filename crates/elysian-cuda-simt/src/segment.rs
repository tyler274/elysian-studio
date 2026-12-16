//! Triangle–plane segment math run by the SIMT kernel, one candidate per
//! thread. Mirrors `elysian_slicer::triangle_plane_segment` operation for
//! operation (f32 inputs widened to f64, AB/BC/CA hit order, snapped points,
//! consecutive dedup over every hit) so the result is bit-equal on device.
//! Plain Rust with no CUDA dependency, so host tests check it against the CPU
//! slicer without a GPU.

/// `[x0, y0, x1, y1, valid]`: the segment's snapped endpoints in scaled
/// integer units, and `1` when the triangle yields a segment (`0` otherwise,
/// with zeroed endpoints).
pub type Segment = [i64; 5];

const EPS: f64 = 1e-9;
const SCALE: f64 = 1_000_000.0;
const SNAP: i64 = 32;

pub fn triangle_plane_segment(a: [f32; 3], b: [f32; 3], c: [f32; 3], z: f32) -> Segment {
    let z = z as f64;
    let (a, b, c) = (widen(a), widen(b), widen(c));
    let mut hits = Hits::default();
    edge_hits(&mut hits, a, b, z);
    edge_hits(&mut hits, b, c, z);
    edge_hits(&mut hits, c, a, z);
    if hits.len >= 2 {
        [
            hits.first[0],
            hits.first[1],
            hits.second[0],
            hits.second[1],
            1,
        ]
    } else {
        [0; 5]
    }
}

/// The first two entries of the hit list after `Vec::dedup`, without the
/// list. Until a second entry exists every kept hit equals the first, so
/// the second entry is the first hit that differs from the first.
#[derive(Default)]
struct Hits {
    first: [i64; 2],
    second: [i64; 2],
    len: u32,
}

impl Hits {
    fn push(&mut self, p: [i64; 2]) {
        if self.len == 0 {
            self.first = p;
            self.len = 1;
        } else if self.len == 1 && (p[0] != self.first[0] || p[1] != self.first[1]) {
            self.second = p;
            self.len = 2;
        }
    }
}

fn widen(v: [f32; 3]) -> [f64; 3] {
    [v[0] as f64, v[1] as f64, v[2] as f64]
}

fn edge_hits(hits: &mut Hits, a: [f64; 3], b: [f64; 3], z: f64) {
    let da = a[2] - z;
    let db = b[2] - z;
    if da.abs() <= EPS && db.abs() <= EPS {
        hits.push(snap_point(a[0], a[1]));
        hits.push(snap_point(b[0], b[1]));
    } else if da.abs() <= EPS {
        hits.push(snap_point(a[0], a[1]));
    } else if db.abs() <= EPS {
        hits.push(snap_point(b[0], b[1]));
    } else if da * db < 0.0 {
        let [x, y] = lerp_xy(a, b, da, db);
        hits.push(snap_point(x, y));
    }
}

/// Where edge `ab` crosses the plane, given each end's height above it,
/// before snapping. Separate so tests can read the unsnapped bits: the snap
/// hides a fused multiply-add except within ~1e-9 of a grid boundary.
pub fn lerp_xy(a: [f64; 3], b: [f64; 3], da: f64, db: f64) -> [f64; 2] {
    let t = da / (da - db);
    [a[0] + (b[0] - a[0]) * t, a[1] + (b[1] - a[1]) * t]
}

/// [`lerp_xy`] bits for edge AB of triangle `abc` at `z`, or zeros when AB
/// does not strictly cross.
pub fn edge_ab_crossing_bits(a: [f32; 3], b: [f32; 3], z: f32) -> [u64; 2] {
    let (a, b, z) = (widen(a), widen(b), z as f64);
    let (da, db) = (a[2] - z, b[2] - z);
    if da * db < 0.0 {
        let [x, y] = lerp_xy(a, b, da, db);
        [x.to_bits(), y.to_bits()]
    } else {
        [0, 0]
    }
}

fn snap_point(x: f64, y: f64) -> [i64; 2] {
    [snap(round(x * SCALE)), snap(round(y * SCALE))]
}

/// `elysian_geom::scale` without the multiply: ties away from zero, and a
/// saturating cast (NaN to 0).
pub fn round(v: f64) -> i64 {
    v.round() as i64
}

/// The slicer's 32-unit weld grid.
fn snap(v: i64) -> i64 {
    let half = SNAP / 2;
    if v >= 0 {
        (v + half) / SNAP * SNAP
    } else {
        (v - half) / SNAP * SNAP
    }
}
