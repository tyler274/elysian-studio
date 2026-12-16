//! Slicer credential files used for [Option B](https://github.com/ClusterM/open-bamboo-networking#option-b-cloud-mode-without-developer-mode).
//!
//! This crate never ships Bambu's keys. Load `slicer_cert.pem`,
//! `slicer_key.pem`, and `slicer_crl.pem` that you extracted from a local
//! stock plugin (or imported from Open Bamboo Networking's config dir).

use std::path::{Path, PathBuf};

use thiserror::Error;

#[derive(Debug, Error)]
pub enum CredentialError {
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("{0}")]
    Message(String),
}

#[derive(Debug, Clone, Default)]
pub struct SlicerCredentials {
    pub cert_pem: Option<String>,
    pub key_pem: Option<String>,
    pub crl_pem: Option<String>,
    pub client_auth_secret: Option<Vec<u8>>,
    pub server_wrap_pem: Option<String>,
}

impl SlicerCredentials {
    pub fn can_sign(&self) -> bool {
        self.key_pem.as_ref().is_some_and(|s| s.contains("BEGIN"))
    }

    pub fn has_cert_and_key(&self) -> bool {
        self.cert_pem
            .as_ref()
            .is_some_and(|s| s.contains("BEGIN CERTIFICATE"))
            && self.can_sign()
    }

    pub fn can_install_app_cert(&self) -> bool {
        self.cert_pem
            .as_ref()
            .is_some_and(|s| s.contains("BEGIN CERTIFICATE"))
            && self.crl_pem.as_ref().is_some_and(|s| s.contains("BEGIN"))
    }

    pub fn has_bootstrap(&self) -> bool {
        self.client_auth_secret
            .as_ref()
            .is_some_and(|s| s.len() >= 40)
            && self
                .server_wrap_pem
                .as_ref()
                .is_some_and(|s| s.contains("BEGIN"))
    }

    pub fn status_lines(&self) -> Vec<String> {
        vec![
            format!(
                "slicer_cert.pem: {}",
                if self.cert_pem.is_some() {
                    "present"
                } else {
                    "missing"
                }
            ),
            format!(
                "slicer_key.pem: {}",
                if self.key_pem.is_some() {
                    "present"
                } else {
                    "missing"
                }
            ),
            format!(
                "slicer_crl.pem: {}",
                if self.crl_pem.is_some() {
                    "present"
                } else {
                    "missing"
                }
            ),
            format!(
                "Option B MQTT signing: {}",
                if self.can_sign() {
                    "ready"
                } else {
                    "needs slicer_key.pem"
                }
            ),
            format!(
                "app_cert_install: {}",
                if self.can_install_app_cert() {
                    "ready"
                } else {
                    "needs cert + CRL"
                }
            ),
            format!(
                "client_auth_secret.txt: {}",
                if self
                    .client_auth_secret
                    .as_ref()
                    .is_some_and(|s| !s.is_empty())
                {
                    "present"
                } else {
                    "missing"
                }
            ),
            format!(
                "server_wrap_key.pem: {}",
                if self
                    .server_wrap_pem
                    .as_ref()
                    .is_some_and(|s| s.contains("BEGIN"))
                {
                    "present"
                } else {
                    "missing"
                }
            ),
        ]
    }
}

/// Config directory for extracted credentials (`$XDG_CONFIG_HOME/elysian-studio`).
/// Renames a leftover `bambu-studio-rs` dir (PEMs, tokens, prefs) on first use.
pub const REWRITE_CONFIG_DIR: &str = "elysian-studio";
pub const LEGACY_REWRITE_CONFIG_DIR: &str = "bambu-studio-rs";

fn config_home() -> PathBuf {
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
        if !xdg.is_empty() {
            return PathBuf::from(xdg);
        }
    }
    #[cfg(windows)]
    {
        if let Ok(appdata) = std::env::var("APPDATA") {
            return PathBuf::from(appdata);
        }
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
    PathBuf::from(home).join(".config")
}

pub fn default_config_dir() -> PathBuf {
    config_dir_in(&config_home())
}

pub(crate) fn config_dir_in(config_home: &Path) -> PathBuf {
    let preferred = config_home.join(REWRITE_CONFIG_DIR);
    if preferred.exists() {
        return preferred;
    }
    let legacy = config_home.join(LEGACY_REWRITE_CONFIG_DIR);
    if !legacy.exists() {
        return preferred;
    }
    if std::fs::rename(&legacy, &preferred).is_ok() {
        return preferred;
    }
    if copy_dir_all(&legacy, &preferred).is_ok() {
        let _ = std::fs::remove_dir_all(&legacy);
        return preferred;
    }
    legacy
}

fn copy_dir_all(src: &Path, dst: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let from = entry.path();
        let to = dst.join(entry.file_name());
        if from.is_dir() {
            copy_dir_all(&from, &to)?;
        } else {
            std::fs::copy(&from, &to)?;
        }
    }
    Ok(())
}

pub fn load_from_dir(dir: impl AsRef<Path>) -> Result<SlicerCredentials, CredentialError> {
    let dir = dir.as_ref();
    Ok(SlicerCredentials {
        cert_pem: read_optional(dir.join("slicer_cert.pem"))?,
        key_pem: read_optional(dir.join("slicer_key.pem"))?,
        crl_pem: read_optional(dir.join("slicer_crl.pem"))?,
        client_auth_secret: read_optional_bytes(dir.join("client_auth_secret.txt"))?,
        server_wrap_pem: read_optional(dir.join("server_wrap_key.pem"))?,
    })
}

pub fn write_to_dir(
    dir: impl AsRef<Path>,
    creds: &SlicerCredentials,
) -> Result<PathBuf, CredentialError> {
    let dir = dir.as_ref();
    std::fs::create_dir_all(dir)?;
    if let Some(pem) = &creds.cert_pem {
        write_secret_pem(dir.join("slicer_cert.pem"), pem)?;
    }
    if let Some(pem) = &creds.key_pem {
        write_secret_pem(dir.join("slicer_key.pem"), pem)?;
    }
    if let Some(pem) = &creds.crl_pem {
        write_secret_pem(dir.join("slicer_crl.pem"), pem)?;
    }
    if let Some(secret) = &creds.client_auth_secret {
        write_secret_bytes(dir.join("client_auth_secret.txt"), secret)?;
    }
    if let Some(pem) = &creds.server_wrap_pem {
        write_secret_pem(dir.join("server_wrap_key.pem"), pem)?;
    }
    Ok(dir.to_path_buf())
}

fn write_secret_pem(path: impl AsRef<Path>, pem: &str) -> Result<(), CredentialError> {
    write_secret_bytes(path, pem.as_bytes())
}

fn write_secret_bytes(path: impl AsRef<Path>, bytes: &[u8]) -> Result<(), CredentialError> {
    let path = path.as_ref();
    std::fs::write(path, bytes)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

fn read_optional_bytes(path: PathBuf) -> Result<Option<Vec<u8>>, CredentialError> {
    match std::fs::read(&path) {
        Ok(mut s) if !s.is_empty() => {
            if s.ends_with(b"\n") {
                s.pop();
            }
            if s.ends_with(b"\r") {
                s.pop();
            }
            Ok(Some(s).filter(|b| !b.is_empty()))
        }
        Ok(_) => Ok(None),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err.into()),
    }
}

pub fn device_cert_path(dir: impl AsRef<Path>, serial: &str) -> PathBuf {
    let safe: String = serial
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    dir.as_ref().join(format!("device_{safe}.pem"))
}

pub fn load_device_cert(
    dir: impl AsRef<Path>,
    serial: &str,
) -> Result<Option<String>, CredentialError> {
    read_optional(device_cert_path(dir, serial))
}

pub fn save_device_cert(
    dir: impl AsRef<Path>,
    serial: &str,
    pem: &str,
) -> Result<PathBuf, CredentialError> {
    let dir = dir.as_ref();
    std::fs::create_dir_all(dir)?;
    let path = device_cert_path(dir, serial);
    std::fs::write(&path, pem)?;
    Ok(path)
}

/// In-memory authoritative device-certificate RSA public-key store with disk fallback
/// and negative-cache TTL, matching OBN `obn::cert_store` (`cert_store_test.cpp`).
#[derive(Debug, Default)]
pub struct DeviceCertCache {
    config_dir: Option<PathBuf>,
    keys: std::collections::HashMap<String, rsa::RsaPublicKey>,
    neg_cache: std::collections::HashMap<String, std::time::Instant>,
    neg_ttl: std::time::Duration,
}

impl DeviceCertCache {
    pub fn new(config_dir: Option<PathBuf>) -> Self {
        Self {
            config_dir,
            keys: std::collections::HashMap::new(),
            neg_cache: std::collections::HashMap::new(),
            neg_ttl: std::time::Duration::from_secs(60),
        }
    }

    pub fn set_config_dir(&mut self, dir: Option<PathBuf>) {
        self.config_dir = dir;
    }

    /// Disk path matching OBN `<config_dir>/certs/<dev_id>.pem`.
    pub fn cert_path(config_dir: &Path, dev_id: &str) -> PathBuf {
        let safe: String = dev_id
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '-'
                }
            })
            .collect();
        config_dir.join("certs").join(format!("{safe}.pem"))
    }

    /// Store an authoritative public key (e.g. from `app_cert_install`), clearing any negative cache.
    pub fn set_printer_pub_key_from_cert_pem(&mut self, dev_id: &str, pem: &str) -> bool {
        let Ok(key) = crate::signing::public_key_from_cert_pem(pem) else {
            return false;
        };
        self.neg_cache.remove(dev_id);
        self.keys.insert(dev_id.to_string(), key);
        true
    }

    /// Prime the cache from a disk PEM file only if no authoritative in-memory key is present.
    pub fn prime_pub_key_from_cert_file(&mut self, dev_id: &str, path: &Path) -> bool {
        if self.keys.contains_key(dev_id) {
            return true;
        }
        let Ok(pem) = std::fs::read_to_string(path) else {
            return false;
        };
        self.set_printer_pub_key_from_cert_pem(dev_id, &pem)
    }

    /// Resolve a printer's RSA public key:
    /// 1. Return authoritative in-memory key immediately (corrupt disk never clobbers it).
    /// 2. If `config_dir` is unset, return `None` without entering the negative cache.
    /// 3. Respect negative cache TTL on missing/unparseable disk PEMs.
    /// 4. Fall back to reading `<config_dir>/certs/<dev_id>.pem` (or `device_<dev_id>.pem`).
    pub fn get_printer_pub_key(&mut self, dev_id: &str) -> Option<rsa::RsaPublicKey> {
        if let Some(k) = self.keys.get(dev_id) {
            return Some(k.clone());
        }
        let dir = self.config_dir.as_deref()?;
        if dir.as_os_str().is_empty() {
            return None;
        }
        if let Some(&until) = self.neg_cache.get(dev_id) {
            if std::time::Instant::now() < until {
                return None;
            }
            self.neg_cache.remove(dev_id);
        }
        let candidates = [Self::cert_path(dir, dev_id), device_cert_path(dir, dev_id)];
        for path in &candidates {
            if let Ok(pem) = std::fs::read_to_string(path) {
                if let Ok(key) = crate::signing::public_key_from_cert_pem(&pem) {
                    self.keys.insert(dev_id.to_string(), key.clone());
                    return Some(key);
                }
            }
        }
        self.neg_cache
            .insert(dev_id.to_string(), std::time::Instant::now() + self.neg_ttl);
        None
    }

    pub fn forget_printer(&mut self, dev_id: &str) {
        self.keys.remove(dev_id);
        self.neg_cache.remove(dev_id);
    }
}

fn read_optional(path: PathBuf) -> Result<Option<String>, CredentialError> {
    match std::fs::read_to_string(&path) {
        Ok(s) if s.contains("BEGIN") => Ok(Some(s)),
        Ok(_) => Ok(None),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err.into()),
    }
}

/// Directories that may already hold Option B PEMs (OBN / Studio).
pub fn candidate_import_dirs() -> Vec<PathBuf> {
    let mut dirs = vec![default_config_dir()];
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
        let xdg = PathBuf::from(xdg);
        dirs.push(xdg.join("BambuStudio"));
        dirs.push(xdg.join("OrcaSlicer"));
        dirs.push(xdg.join("BambuConnect"));
        dirs.push(xdg.join("open-bamboo-networking"));
    } else if let Ok(home) = std::env::var("HOME") {
        let home = PathBuf::from(home);
        dirs.push(home.join(".config/BambuStudio"));
        dirs.push(home.join(".config/OrcaSlicer"));
        dirs.push(home.join(".config/BambuConnect"));
        dirs.push(home.join(".config/open-bamboo-networking"));
    }
    #[cfg(windows)]
    if let Ok(appdata) = std::env::var("APPDATA") {
        let appdata = PathBuf::from(appdata);
        dirs.push(appdata.join("BambuStudio"));
        dirs.push(appdata.join("OrcaSlicer"));
        dirs.push(appdata.join("BambuConnect"));
        dirs.push(appdata.join("open-bamboo-networking"));
    }
    dirs
}

pub fn import_from_known_locations() -> Result<SlicerCredentials, CredentialError> {
    let mut merged = SlicerCredentials::default();
    for dir in candidate_import_dirs() {
        if !dir.is_dir() {
            continue;
        }
        let got = load_from_dir(&dir)?;
        if merged.cert_pem.is_none() {
            merged.cert_pem = got.cert_pem;
        }
        if merged.key_pem.is_none() {
            merged.key_pem = got.key_pem;
        }
        if merged.crl_pem.is_none() {
            merged.crl_pem = got.crl_pem;
        }
        if merged.client_auth_secret.is_none() {
            merged.client_auth_secret = got.client_auth_secret;
        }
        if merged.server_wrap_pem.is_none() {
            merged.server_wrap_pem = got.server_wrap_pem;
        }
    }
    Ok(merged)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "elysian-config-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("scratch config home");
        dir
    }

    #[test]
    fn prefers_elysian_studio_config_dir() {
        let root = scratch("prefer");
        std::fs::create_dir_all(root.join(REWRITE_CONFIG_DIR)).unwrap();
        std::fs::create_dir_all(root.join(LEGACY_REWRITE_CONFIG_DIR)).unwrap();
        assert_eq!(config_dir_in(&root), root.join(REWRITE_CONFIG_DIR));
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn moves_legacy_pems_into_elysian_studio() {
        let root = scratch("move");
        let legacy = root.join(LEGACY_REWRITE_CONFIG_DIR);
        std::fs::create_dir_all(&legacy).unwrap();
        std::fs::write(legacy.join("slicer_cert.pem"), "BEGIN CERTIFICATE\n").unwrap();
        std::fs::create_dir_all(legacy.join("hms")).unwrap();
        std::fs::write(legacy.join("hms").join("catalog.json"), "{}").unwrap();
        let dest = config_dir_in(&root);
        assert_eq!(dest, root.join(REWRITE_CONFIG_DIR));
        assert!(
            dest.join("slicer_cert.pem").is_file(),
            "legacy PEMs must land in elysian-studio, not stay in bambu-studio-rs"
        );
        assert!(dest.join("hms").join("catalog.json").is_file());
        assert!(
            !legacy.exists(),
            "legacy dir must be gone after the move, got {legacy:?}"
        );
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn uses_elysian_studio_when_neither_dir_exists() {
        let root = scratch("missing");
        assert_eq!(config_dir_in(&root), root.join(REWRITE_CONFIG_DIR));
        std::fs::remove_dir_all(&root).ok();
    }
}
