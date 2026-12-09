//! Follow BBL `inherits` / `include` when loading system and user profiles.

use std::path::{Path, PathBuf};

use serde_json::Value;

use super::paths::{bbl_resources_dir, studio_system_bbl_dir};
use super::ConfigError;

pub(super) fn load_inherited(
    dir: &Path,
    path: &Path,
) -> Result<serde_json::Map<String, Value>, ConfigError> {
    let text = std::fs::read_to_string(path)?;
    let value: Value = serde_json::from_str(&text)?;
    let Value::Object(mut own) = value else {
        return Err(ConfigError::Message(format!(
            "{} is not a JSON object",
            path.display()
        )));
    };
    let kind_hint = own
        .get("type")
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| {
            dir.file_name()
                .and_then(|s| s.to_str())
                .map(str::to_string)
        });
    let includes = take_includes(&mut own);
    let mut out = if let Some(parent) = own.remove("inherits").and_then(|v| match v {
        Value::String(s) => Some(s),
        _ => None,
    }) {
        if let Some(parent_path) = resolve_related_profile(dir, kind_hint.as_deref(), &parent) {
            let parent_dir = parent_path.parent().unwrap_or(dir);
            load_inherited(parent_dir, &parent_path)?
        } else {
            serde_json::Map::new()
        }
    } else {
        serde_json::Map::new()
    };
    for name in includes {
        let Some(include_path) = resolve_related_profile(dir, kind_hint.as_deref(), &name) else {
            continue;
        };
        let include_dir = include_path.parent().unwrap_or(dir);
        let included = load_inherited(include_dir, &include_path)?;
        for (k, v) in included {
            if is_profile_metadata(&k) {
                continue;
            }
            out.insert(k, v);
        }
    }
    for (k, v) in own {
        out.insert(k, v);
    }
    Ok(out)
}

fn resolve_related_profile(dir: &Path, kind_hint: Option<&str>, name: &str) -> Option<PathBuf> {
    let filename = format!("{name}.json");
    let local = dir.join(&filename);
    if local.is_file() {
        return Some(local);
    }
    let kind = match kind_hint {
        Some("filament") | Some("process") | Some("machine") => kind_hint.unwrap(),
        _ => dir
            .file_name()
            .and_then(|s| s.to_str())
            .filter(|k| matches!(*k, "filament" | "process" | "machine"))?,
    };
    // If `dir` is `<studio>/user/<uid>/<kind>`, check sibling `<studio>/system/BBL/<kind>`.
    if let Some(studio_root) = dir.parent().and_then(Path::parent).and_then(Path::parent) {
        let sibling_sys = studio_root
            .join("system")
            .join("BBL")
            .join(kind)
            .join(&filename);
        if sibling_sys.is_file() {
            return Some(sibling_sys);
        }
    }
    // Check ~/.config/BambuStudio/system/BBL/<kind>.
    let studio_sys = studio_system_bbl_dir().join(kind).join(&filename);
    if studio_sys.is_file() {
        return Some(studio_sys);
    }
    // Fallback to bundled BambuStudio/resources/profiles/BBL/<kind>.
    if let Some(res) = bbl_resources_dir() {
        let bundled = res.join("profiles/BBL").join(kind).join(&filename);
        if bundled.is_file() {
            return Some(bundled);
        }
    }
    None
}

fn take_includes(map: &mut serde_json::Map<String, Value>) -> Vec<String> {
    match map.remove("include") {
        Some(Value::Array(items)) => items
            .into_iter()
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect(),
        Some(Value::String(s)) => vec![s],
        _ => Vec::new(),
    }
}

fn is_profile_metadata(key: &str) -> bool {
    matches!(
        key,
        "name"
            | "type"
            | "from"
            | "inherits"
            | "include"
            | "instantiation"
            | "setting_id"
            | "filament_id"
    )
}

/// Merge `inherits` and emit a JSON object the C++ CLI can `--load-settings`.
pub fn flatten_bbl_profile(path: impl AsRef<Path>) -> Result<Value, ConfigError> {
    let path = path.as_ref();
    let dir = path.parent().unwrap_or(Path::new("."));
    let mut map = load_inherited(dir, path)?;
    map.remove("inherits");
    if !map.contains_key("from") {
        map.insert("from".into(), Value::String("system".into()));
    }
    Ok(Value::Object(map))
}

pub fn write_flattened_bbl_profile(
    src: impl AsRef<Path>,
    dst: impl AsRef<Path>,
) -> Result<(), ConfigError> {
    let value = flatten_bbl_profile(src)?;
    std::fs::write(dst, serde_json::to_vec_pretty(&value)?)?;
    Ok(())
}
