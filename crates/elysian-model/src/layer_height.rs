//! Per-object variable / adaptive layer height profile stored on [`ModelObject`].

use serde::{Deserialize, Serialize};

use crate::ModelObject;

/// Metadata key inside the primary [`crate::ModelVolume::config`] storing
/// serialized variable layer height knots (`z:h;z:h;...`).
pub const LAYER_HEIGHT_PROFILE_KEY: &str = "layer_height_profile";

/// One control knot on a per-object variable layer height profile (object-relative Z).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct LayerHeightKnot {
    pub z_mm: f64,
    pub height_mm: f64,
}

/// Per-object variable / adaptive layer height profile.
///
/// Mirrors `elysian_slicer::LayerHeightProfile` while keeping `elysian-model`
/// independent of `elysian-slicer` and preserving Undo/Redo and 3MF metadata.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LayerHeightProfile {
    pub knots: Vec<LayerHeightKnot>,
    /// Quality vs. speed bias (`0.0` = finest detail, `1.0` = fastest, `0.5` = balanced).
    pub adaptive_quality: f64,
    /// Gaussian smoothing radius in mm.
    pub smooth_radius_mm: f64,
}

impl Default for LayerHeightProfile {
    fn default() -> Self {
        Self {
            knots: Vec::new(),
            adaptive_quality: 0.5,
            smooth_radius_mm: 2.0,
        }
    }
}

impl LayerHeightProfile {
    pub fn uniform(height_mm: f64) -> Self {
        Self {
            knots: vec![LayerHeightKnot {
                z_mm: 0.0,
                height_mm,
            }],
            ..Self::default()
        }
    }

    pub fn from_knots(
        mut knots: Vec<LayerHeightKnot>,
        adaptive_quality: f64,
        smooth_radius_mm: f64,
    ) -> Self {
        knots.sort_by(|a, b| a.z_mm.total_cmp(&b.z_mm));
        Self {
            knots,
            adaptive_quality: adaptive_quality.clamp(0.0, 1.0),
            smooth_radius_mm: smooth_radius_mm.clamp(0.0, 20.0),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.knots.is_empty()
    }

    /// Piecewise-linear height sample at object-relative `z_mm`, clamped to `[min_h, max_h]`.
    pub fn height_at(&self, z_mm: f64, min_h: f64, max_h: f64, fallback: f64) -> f64 {
        let lo = min_h.max(0.01);
        let hi = max_h.max(lo);
        if self.knots.is_empty() {
            return fallback.clamp(lo, hi);
        }
        if self.knots.len() == 1 || z_mm <= self.knots[0].z_mm {
            return self.knots[0].height_mm.clamp(lo, hi);
        }
        let last = self.knots.last().expect("non-empty");
        if z_mm >= last.z_mm {
            return last.height_mm.clamp(lo, hi);
        }
        let idx = self.knots.partition_point(|k| k.z_mm < z_mm);
        let a = self.knots[idx.saturating_sub(1)];
        let b = self.knots[idx.min(self.knots.len() - 1)];
        let span = b.z_mm - a.z_mm;
        let h = if span <= 1e-9 {
            a.height_mm
        } else {
            let t = ((z_mm - a.z_mm) / span).clamp(0.0, 1.0);
            a.height_mm + (b.height_mm - a.height_mm) * t
        };
        h.clamp(lo, hi)
    }

    pub fn min_height(&self) -> Option<f64> {
        self.knots
            .iter()
            .map(|k| k.height_mm)
            .min_by(f64::total_cmp)
    }

    pub fn max_height(&self) -> Option<f64> {
        self.knots
            .iter()
            .map(|k| k.height_mm)
            .max_by(f64::total_cmp)
    }

    /// Compact human-readable range summary for UI display.
    pub fn summary_label(&self) -> String {
        match (self.min_height(), self.max_height()) {
            (Some(lo), Some(hi)) => format!(
                "{} knots ({:.2}–{:.2} mm)",
                self.knots.len(),
                lo,
                hi
            ),
            _ => "None".into(),
        }
    }

    /// Encode to compact metadata string: `q=<q>,r=<r>|z0:h0;z1:h1;...`.
    pub fn to_config_string(&self) -> String {
        let mut out = format!(
            "q={:.3},r={:.3}|",
            self.adaptive_quality, self.smooth_radius_mm
        );
        for (i, k) in self.knots.iter().enumerate() {
            if i > 0 {
                out.push(';');
            }
            out.push_str(&format!("{:.4}:{:.4}", k.z_mm, k.height_mm));
        }
        out
    }

    /// Parse metadata string produced by [`Self::to_config_string`].
    pub fn from_config_string(raw: &str) -> Option<Self> {
        let raw = raw.trim();
        if raw.is_empty() {
            return None;
        }
        let mut adaptive_quality = 0.5;
        let mut smooth_radius_mm = 2.0;
        let knots_part = if let Some((hdr, rest)) = raw.split_once('|') {
            for item in hdr.split(',') {
                if let Some(q) = item.strip_prefix("q=") {
                    if let Ok(v) = q.parse::<f64>() {
                        adaptive_quality = v.clamp(0.0, 1.0);
                    }
                } else if let Some(r) = item.strip_prefix("r=") {
                    if let Ok(v) = r.parse::<f64>() {
                        smooth_radius_mm = v.clamp(0.0, 20.0);
                    }
                }
            }
            rest
        } else {
            raw
        };
        let mut knots = Vec::new();
        for pair in knots_part.split(';') {
            let pair = pair.trim();
            if pair.is_empty() {
                continue;
            }
            let (z_str, h_str) = pair.split_once(':')?;
            let z_mm = z_str.trim().parse::<f64>().ok()?;
            let height_mm = h_str.trim().parse::<f64>().ok()?;
            if z_mm.is_finite() && height_mm.is_finite() && height_mm > 0.0 {
                knots.push(LayerHeightKnot { z_mm, height_mm });
            }
        }
        if knots.is_empty() {
            return None;
        }
        Some(Self::from_knots(knots, adaptive_quality, smooth_radius_mm))
    }
}

impl ModelObject {
    /// Return this object's stored variable layer height profile, if any.
    pub fn layer_height_profile(&self) -> Option<LayerHeightProfile> {
        let vol = self
            .volumes
            .iter()
            .find(|v| v.volume_type.is_model_part())
            .or_else(|| self.volumes.first())?;
        let raw = vol.config.get(LAYER_HEIGHT_PROFILE_KEY)?;
        LayerHeightProfile::from_config_string(raw)
    }

    /// Store or clear this object's variable layer height profile.
    pub fn set_layer_height_profile(&mut self, profile: Option<&LayerHeightProfile>) {
        if self.volumes.is_empty() {
            self.volumes = self.volumes_or_mesh();
        }
        let vol = match self
            .volumes
            .iter_mut()
            .find(|v| v.volume_type.is_model_part())
        {
            Some(v) => v,
            None => match self.volumes.first_mut() {
                Some(v) => v,
                None => return,
            },
        };
        match profile {
            Some(p) if !p.is_empty() => {
                vol.config
                    .insert(LAYER_HEIGHT_PROFILE_KEY.into(), p.to_config_string());
            }
            _ => {
                vol.config.remove(LAYER_HEIGHT_PROFILE_KEY);
            }
        }
    }
}
