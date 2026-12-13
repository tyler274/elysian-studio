//! Locate upstream `BambuStudio/resources` for oracle profiles.

use std::path::{Path, PathBuf};

use serde_json::Value;

use super::ConfigError;

pub fn bbl_resources_dir() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("BAMBU_STUDIO_RESOURCES") {
        let path = PathBuf::from(p);
        if path.is_dir() {
            return Some(path);
        }
    }
    if let Ok(dir) = std::env::var("BAMBU_STUDIO_DIR") {
        let base = PathBuf::from(dir);
        let res = base.join("resources");
        if res.is_dir() {
            return Some(res);
        }
        if base.join("profiles/BBL").is_dir() {
            return Some(base);
        }
    }
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let candidates = [
        manifest.join("../../../BambuStudio/resources"),
        manifest.join("../../BambuStudio/resources"),
        manifest.join("../BambuStudio/resources"),
        PathBuf::from("../BambuStudio/resources"),
    ];
    candidates.into_iter().find(|p| p.is_dir())
}

/// Upstream machine + process + filament used by the C++ CLI oracle.
#[derive(Debug, Clone)]
pub struct BblOraclePaths {
    pub process: PathBuf,
    pub machine: PathBuf,
    pub filament: PathBuf,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BblProfileKind {
    Process,
    Filament,
    Machine,
}

impl BblProfileKind {
    pub fn dir_name(self) -> &'static str {
        match self {
            Self::Process => "process",
            Self::Filament => "filament",
            Self::Machine => "machine",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BblProfileEntry {
    pub name: String,
    pub path: PathBuf,
}

/// JSON files under `profiles/BBL/{process,filament,machine}` (or `~/.config/BambuStudio/system/BBL`).
pub fn list_bbl_profiles(kind: BblProfileKind) -> Vec<BblProfileEntry> {
    let bbl_root = bbl_resources_dir()
        .map(|r| r.join("profiles/BBL"))
        .filter(|p| p.is_dir())
        .or_else(|| {
            let sys = studio_system_bbl_dir();
            sys.is_dir().then_some(sys)
        });
    let Some(root) = bbl_root else {
        return Vec::new();
    };
    let dir = root.join(kind.dir_name());
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut out: Vec<BblProfileEntry> = entries
        .flatten()
        .filter(|e| {
            e.path()
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
        })
        .map(|e| {
            let path = e.path();
            let name = path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("profile")
                .to_string();
            BblProfileEntry { name, path }
        })
        .collect();
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

/// C++ combo lists only `instantiation: true` (drops `fdm_filament_*.json` bases).
pub fn list_instantiated_bbl_profiles(kind: BblProfileKind) -> Vec<BblProfileEntry> {
    list_bbl_profiles(kind)
        .into_iter()
        .filter(|e| json_instantiation_enabled(&e.path))
        .collect()
}

pub fn json_instantiation_enabled(path: &Path) -> bool {
    let Ok(text) = std::fs::read_to_string(path) else {
        return false;
    };
    let Ok(value) = serde_json::from_str::<Value>(&text) else {
        return false;
    };
    match value.get("instantiation") {
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => s.eq_ignore_ascii_case("true"),
        _ => false,
    }
}

pub fn json_profile_string(path: &Path, key: &str) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    let value: Value = serde_json::from_str(&text).ok()?;
    match value.get(key)? {
        Value::String(s) => Some(s.clone()),
        Value::Array(items) => items.first().and_then(Value::as_str).map(str::to_string),
        _ => None,
    }
}

/// `filament_id` on the file or its immediate `inherits` parent.
pub fn profile_filament_id(path: &Path) -> String {
    if let Some(id) = json_profile_string(path, "filament_id") {
        if !id.is_empty() {
            return id;
        }
    }
    if let Some(parent) = json_profile_string(path, "inherits") {
        if let Some(dir) = path.parent() {
            if let Some(id) =
                json_profile_string(&dir.join(format!("{parent}.json")), "filament_id")
            {
                return id;
            }
        }
    }
    String::new()
}

/// Map AMS `tray_info_idx` / type to a system preset (C++ `PresetBundle::sync_ams_list`).
pub fn resolve_ams_filament(
    tray_info_idx: &str,
    filament_type: &str,
    profiles: &[BblProfileEntry],
) -> Option<BblProfileEntry> {
    let idx = tray_info_idx.trim();
    if !idx.is_empty() {
        if let Some(found) = profiles
            .iter()
            .find(|p| profile_filament_id(&p.path) == idx)
        {
            return Some(found.clone());
        }
    }
    let kind = filament_type.trim();
    if !kind.is_empty() {
        let generic = format!("Generic {kind}");
        if let Some(found) = profiles.iter().find(|p| p.name == generic) {
            return Some(found.clone());
        }
        if let Some(found) = profiles.iter().find(|p| p.name.starts_with(&generic)) {
            return Some(found.clone());
        }
    }
    None
}

/// JSON files in a user filament directory (rewrite or Studio).
pub fn list_filament_json_dir(dir: impl AsRef<Path>) -> Vec<BblProfileEntry> {
    let dir = dir.as_ref();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out: Vec<BblProfileEntry> = entries
        .flatten()
        .filter(|e| {
            e.path()
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
        })
        .map(|e| {
            let path = e.path();
            let name = path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("profile")
                .to_string();
            BblProfileEntry { name, path }
        })
        .collect();
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

pub fn save_user_filament(
    dir: impl AsRef<Path>,
    name: &str,
    value: &Value,
) -> Result<PathBuf, ConfigError> {
    let dir = dir.as_ref();
    std::fs::create_dir_all(dir)?;
    let path = dir.join(format!("{}.json", filament_file_stem(name)));
    std::fs::write(&path, serde_json::to_vec_pretty(value)?)?;
    Ok(path)
}

pub fn delete_user_filament(dir: impl AsRef<Path>, name: &str) -> Result<(), ConfigError> {
    let path = dir
        .as_ref()
        .join(format!("{}.json", filament_file_stem(name)));
    match std::fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err.into()),
    }
}

pub fn patch_filament_colour(path: impl AsRef<Path>, colour: &str) -> Result<(), ConfigError> {
    let path = path.as_ref();
    let text = std::fs::read_to_string(path)?;
    let mut value: Value = serde_json::from_str(&text)?;
    if let Value::Object(map) = &mut value {
        map.insert("filament_colour".into(), Value::String(colour.to_string()));
    }
    std::fs::write(path, serde_json::to_vec_pretty(&value)?)?;
    Ok(())
}

pub fn patch_user_filament_settings(
    path: impl AsRef<Path>,
    settings: &crate::SliceSettings,
) -> Result<(), ConfigError> {
    let path = path.as_ref();
    let text = std::fs::read_to_string(path)?;
    let mut value: Value = serde_json::from_str(&text)?;
    if let Value::Object(map) = &mut value {
        if !settings.filament_colour.is_empty() {
            map.insert(
                "filament_colour".into(),
                Value::String(settings.filament_colour.clone()),
            );
        }
        if !settings.filament_id.is_empty() {
            map.insert(
                "filament_id".into(),
                Value::String(settings.filament_id.clone()),
            );
        }
        if settings.filament_soluble {
            map.insert("filament_soluble".into(), Value::String("1".into()));
        }
        if settings.filament_is_support {
            map.insert("filament_is_support".into(), Value::String("1".into()));
        }
        if settings.enable_pressure_advance {
            map.insert("enable_pressure_advance".into(), Value::String("1".into()));
        }
        if settings.pressure_advance > 0.0 {
            map.insert(
                "pressure_advance".into(),
                Value::String(settings.pressure_advance.to_string()),
            );
        }
        if !settings.filament_notes.is_empty() {
            map.insert(
                "filament_notes".into(),
                Value::String(settings.filament_notes.clone()),
            );
        }
        if settings.filament_ramming_volumetric_speed >= 0.0 {
            map.insert(
                "filament_ramming_volumetric_speed".into(),
                Value::String(settings.filament_ramming_volumetric_speed.to_string()),
            );
        }
        if settings.filament_ramming_travel_time > 0.0 {
            map.insert(
                "filament_ramming_travel_time".into(),
                Value::String(settings.filament_ramming_travel_time.to_string()),
            );
        }
        if settings.filament_pre_cooling_temperature != 0 {
            map.insert(
                "filament_pre_cooling_temperature".into(),
                Value::String(settings.filament_pre_cooling_temperature.to_string()),
            );
        }
        map.insert(
            "nozzle_temperature".into(),
            Value::Array(vec![Value::String(settings.temperature_c.to_string())]),
        );
    }
    std::fs::write(path, serde_json::to_vec_pretty(&value)?)?;
    Ok(())
}

/// Read-only: C++ Studio `~/.config/BambuStudio/user/*/filament/`.
pub fn list_studio_user_filaments() -> Vec<BblProfileEntry> {
    let root = xdg_config_home().join("BambuStudio").join("user");
    let Ok(users) = std::fs::read_dir(&root) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for user in users.flatten() {
        let dir = user.path().join("filament");
        if dir.is_dir() {
            out.extend(list_filament_json_dir(&dir));
        }
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out.dedup_by(|a, b| a.name == b.name);
    out
}

/// Discovered Bambu Studio machine, process, and filament presets.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StudioPresetSet {
    pub machines: Vec<BblProfileEntry>,
    pub processes: Vec<BblProfileEntry>,
    pub filaments: Vec<BblProfileEntry>,
}

/// Discover Bambu Studio presets from `~/.config/BambuStudio/system/BBL`,
/// `~/.config/BambuStudio/user/*/{machine,process,filament}`, and fallback to
/// bundled `BambuStudio/resources/profiles/BBL`.
pub fn discover_studio_presets() -> StudioPresetSet {
    let studio_dir = xdg_config_home().join("BambuStudio");
    let mut set = discover_studio_presets_in(&studio_dir);
    merge_fallback_entries(
        &mut set.machines,
        list_instantiated_bbl_profiles(BblProfileKind::Machine),
    );
    merge_fallback_entries(
        &mut set.processes,
        list_instantiated_bbl_profiles(BblProfileKind::Process),
    );
    merge_fallback_entries(
        &mut set.filaments,
        list_instantiated_bbl_profiles(BblProfileKind::Filament),
    );
    set
}

/// Discover Bambu Studio presets rooted at a specific BambuStudio config dir
/// (containing `system/BBL/{machine,process,filament}` and `user/*/...`).
pub fn discover_studio_presets_in(studio_dir: &Path) -> StudioPresetSet {
    StudioPresetSet {
        machines: discover_studio_kind(studio_dir, BblProfileKind::Machine),
        processes: discover_studio_kind(studio_dir, BblProfileKind::Process),
        filaments: discover_studio_kind(studio_dir, BblProfileKind::Filament),
    }
}

fn discover_studio_kind(studio_dir: &Path, kind: BblProfileKind) -> Vec<BblProfileEntry> {
    let mut by_name: std::collections::BTreeMap<String, PathBuf> =
        std::collections::BTreeMap::new();

    // 1. System BBL presets (only `instantiation: true` concrete presets).
    let sys_dir = studio_dir.join("system").join("BBL").join(kind.dir_name());
    for entry in list_json_entries_with_names(&sys_dir) {
        if json_instantiation_enabled(&entry.path) {
            by_name.insert(entry.name, entry.path);
        }
    }

    // 2. User presets under `user/*/{machine,process,filament}` override system presets.
    // Bambu Studio user JSONs often omit `"instantiation"`, so include them unless
    // `"instantiation"` is explicitly set to false.
    let user_root = studio_dir.join("user");
    if let Ok(users) = std::fs::read_dir(&user_root) {
        let mut user_dirs: Vec<PathBuf> = users
            .flatten()
            .map(|e| e.path().join(kind.dir_name()))
            .filter(|p| p.is_dir())
            .collect();
        user_dirs.sort();
        for dir in user_dirs {
            for entry in list_json_entries_with_names(&dir) {
                if !json_instantiation_explicitly_false(&entry.path) {
                    by_name.insert(entry.name, entry.path);
                }
            }
        }
    }

    by_name
        .into_iter()
        .map(|(name, path)| BblProfileEntry { name, path })
        .collect()
}

fn merge_fallback_entries(target: &mut Vec<BblProfileEntry>, fallback: Vec<BblProfileEntry>) {
    if fallback.is_empty() {
        return;
    }
    let mut by_name: std::collections::BTreeMap<String, PathBuf> =
        fallback.into_iter().map(|e| (e.name, e.path)).collect();
    for e in target.drain(..) {
        by_name.insert(e.name, e.path);
    }
    target.extend(
        by_name
            .into_iter()
            .map(|(name, path)| BblProfileEntry { name, path }),
    );
}

fn list_json_entries_with_names(dir: &Path) -> Vec<BblProfileEntry> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out: Vec<BblProfileEntry> = entries
        .flatten()
        .filter(|e| {
            e.path()
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
        })
        .map(|e| {
            let path = e.path();
            let stem = path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("profile")
                .to_string();
            let name = json_profile_string(&path, "name")
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or(stem);
            BblProfileEntry { name, path }
        })
        .collect();
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

fn json_instantiation_explicitly_false(path: &Path) -> bool {
    let Ok(text) = std::fs::read_to_string(path) else {
        return true;
    };
    let Ok(value) = serde_json::from_str::<Value>(&text) else {
        return true;
    };
    match value.get("instantiation") {
        Some(Value::Bool(b)) => !*b,
        Some(Value::String(s)) => s.eq_ignore_ascii_case("false"),
        _ => false,
    }
}

/// Active presets, filament colors, recent projects, and theme from `BambuStudio.conf`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BambuStudioBootstrap {
    pub machine: Option<String>,
    pub process: Option<String>,
    pub filaments: Vec<String>,
    pub filament_colors: Vec<String>,
    pub recent_projects: Vec<PathBuf>,
    pub dark_mode: Option<bool>,
}

/// Read `~/.config/BambuStudio/BambuStudio.conf` if present and valid JSON.
pub fn read_bambu_studio_bootstrap() -> Option<BambuStudioBootstrap> {
    let path = xdg_config_home()
        .join("BambuStudio")
        .join("BambuStudio.conf");
    read_bambu_studio_bootstrap_from(&path)
}

/// Read a Bambu Studio `BambuStudio.conf` JSON file from an explicit path.
pub fn read_bambu_studio_bootstrap_from(conf_path: &Path) -> Option<BambuStudioBootstrap> {
    let text = std::fs::read_to_string(conf_path).ok()?;
    let value: Value = serde_json::from_str(&text).ok()?;
    let root = value.as_object()?;
    let mut out = BambuStudioBootstrap::default();

    if let Some(presets) = root.get("presets").and_then(Value::as_object) {
        out.machine = presets
            .get("machine")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        out.process = presets
            .get("process")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        if let Some(fils) = presets.get("filaments") {
            match fils {
                Value::Array(items) => {
                    out.filaments = items
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                        .collect();
                }
                Value::String(s) => {
                    let t = s.trim();
                    if !t.is_empty() {
                        out.filaments.push(t.to_string());
                    }
                }
                _ => {}
            }
        }
        if let Some(colors) = presets.get("filament_colors") {
            match colors {
                Value::String(s) => {
                    out.filament_colors = s
                        .split(',')
                        .map(str::trim)
                        .filter(|c| !c.is_empty())
                        .map(str::to_string)
                        .collect();
                }
                Value::Array(items) => {
                    out.filament_colors = items
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::trim)
                        .filter(|c| !c.is_empty())
                        .map(str::to_string)
                        .collect();
                }
                _ => {}
            }
        }
    }

    if let Some(recents) = root.get("recent_projects") {
        match recents {
            Value::Object(map) => {
                let mut pairs: Vec<(&String, &str)> = map
                    .iter()
                    .filter_map(|(k, v)| {
                        v.as_str()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(|s| (k, s))
                    })
                    .collect();
                pairs.sort_by_key(|(a, _)| *a);
                out.recent_projects = pairs.into_iter().map(|(_, p)| PathBuf::from(p)).collect();
            }
            Value::Array(items) => {
                out.recent_projects = items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(PathBuf::from)
                    .collect();
            }
            _ => {}
        }
    }

    if let Some(app) = root.get("app").and_then(Value::as_object) {
        if let Some(v) = app.get("dark_color_mode") {
            out.dark_mode = match v {
                Value::Bool(b) => Some(*b),
                Value::Number(n) => n.as_i64().map(|x| x != 0),
                Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
                    "1" | "true" | "yes" => Some(true),
                    "0" | "false" | "no" => Some(false),
                    _ => None,
                },
                _ => None,
            };
        }
    }

    Some(out)
}

pub(super) fn filament_file_stem(name: &str) -> String {
    let s: String = name
        .chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '\0' => '_',
            _ => c,
        })
        .collect();
    if s.trim().is_empty() {
        String::from("filament")
    } else {
        s
    }
}

pub(super) fn studio_system_bbl_dir() -> PathBuf {
    xdg_config_home()
        .join("BambuStudio")
        .join("system")
        .join("BBL")
}

fn xdg_config_home() -> PathBuf {
    if let Ok(p) = std::env::var("XDG_CONFIG_HOME") {
        if !p.is_empty() {
            return PathBuf::from(p);
        }
    }
    std::env::var("HOME")
        .map(|h| PathBuf::from(h).join(".config"))
        .unwrap_or_else(|_| PathBuf::from(".config"))
}

pub fn bbl_oracle_paths() -> Option<BblOraclePaths> {
    let roots: Vec<PathBuf> = [
        bbl_resources_dir().map(|r| r.join("profiles/BBL")),
        Some(studio_system_bbl_dir()),
    ]
    .into_iter()
    .flatten()
    .collect();
    for bbl in roots {
        let paths = BblOraclePaths {
            process: bbl.join("process/0.20mm Standard @BBL H2C.json"),
            machine: bbl.join("machine/Bambu Lab H2C 0.4 nozzle.json"),
            filament: bbl.join("filament/Generic PLA @BBL H2C 0.4 nozzle.json"),
        };
        if paths.process.is_file() && paths.machine.is_file() && paths.filament.is_file() {
            return Some(paths);
        }
    }
    None
}
