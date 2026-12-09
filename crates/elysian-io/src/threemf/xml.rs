//! Shared 3MF XML helpers (attributes, units, 4×3 transforms).

use std::borrow::Cow;

use glam::{Mat4, Vec4};

pub(crate) const CORE_NS: &str = "http://schemas.microsoft.com/3dmanufacturing/core/2015/02";

/// 3MF 4×3 matrix (12 numbers) into a column-major [`Mat4`], matching C++
/// `get_transform_from_3mf_specs_string`.
pub(super) fn parse_transform(s: &str) -> Mat4 {
    let nums: Vec<f32> = s
        .split_whitespace()
        .filter_map(|t| t.parse().ok())
        .collect();
    if nums.len() != 12 {
        return Mat4::IDENTITY;
    }
    Mat4::from_cols(
        Vec4::new(nums[0], nums[1], nums[2], 0.0),
        Vec4::new(nums[3], nums[4], nums[5], 0.0),
        Vec4::new(nums[6], nums[7], nums[8], 0.0),
        Vec4::new(nums[9], nums[10], nums[11], 1.0),
    )
}

/// Format a column-major [`Mat4`] as a 3MF 4×3 (12-number) `transform` string.
pub(super) fn format_transform(m: Mat4) -> String {
    let c0 = m.x_axis;
    let c1 = m.y_axis;
    let c2 = m.z_axis;
    let c3 = m.w_axis;
    format!(
        "{} {} {} {} {} {} {} {} {} {} {} {}",
        c0.x, c0.y, c0.z, c1.x, c1.y, c1.z, c2.x, c2.y, c2.z, c3.x, c3.y, c3.z
    )
}

pub(super) fn unit_factor(unit: &str) -> f32 {
    match unit {
        "micron" => 0.001,
        "centimeter" => 10.0,
        "inch" => 25.4,
        "foot" => 304.8,
        "meter" => 1000.0,
        _ => 1.0,
    }
}

pub(super) fn attr_raw<'a>(
    e: &'a quick_xml::events::BytesStart<'a>,
    key: &[u8],
) -> Option<Cow<'a, [u8]>> {
    e.try_get_attribute(key).ok().flatten().map(|a| a.value)
}

pub(super) fn attr<'a>(e: &'a quick_xml::events::BytesStart<'a>, key: &[u8]) -> Option<String> {
    attr_raw(e, key).and_then(|v| String::from_utf8(v.into_owned()).ok())
}

/// Match `p:path` or an unprefixed `path` on production-extension components.
pub(super) fn attr_path(e: &quick_xml::events::BytesStart<'_>) -> Option<String> {
    attr(e, b"p:path").or_else(|| attr(e, b"path")).or_else(|| {
        e.attributes().flatten().find_map(|a| {
            let key = a.key.as_ref();
            let local = key.rsplit(|&b| b == b':').next().unwrap_or(key);
            if local == b"path" {
                String::from_utf8(a.value.into_owned()).ok()
            } else {
                None
            }
        })
    })
}

pub(super) fn normalize_model_path(path: &str) -> String {
    path.replace('\\', "/").trim_start_matches('/').to_string()
}

pub(super) fn attr_f32(e: &quick_xml::events::BytesStart<'_>, key: &[u8]) -> f32 {
    attr_raw(e, key)
        .and_then(|v| std::str::from_utf8(v.as_ref()).ok()?.parse().ok())
        .unwrap_or(0.0)
}

pub(super) fn attr_u32(e: &quick_xml::events::BytesStart<'_>, key: &[u8]) -> u32 {
    attr_raw(e, key)
        .and_then(|v| std::str::from_utf8(v.as_ref()).ok()?.parse().ok())
        .unwrap_or(0)
}

pub(super) fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}
