//! Loading and saving of `config.json`.
//!
//! The file format is compatible with the Python version of tc_guidl, so an
//! existing `config.json` can simply be placed next to the new executable.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::{Context, Result};
use serde::{Deserialize, Deserializer, Serialize};

pub const CONFIG_FILE: &str = "config.json";
pub const DEFAULT_SCHEMA: &str = "{clip_date} \u{a6} {game_name} \u{a6} {clip_title} \u{a6} {clip_creator}";

/// Buttons offered in the settings page to build the file name schema.
pub const SCHEMA_PARTS: &[(&str, &str)] = &[
    ("Date", "{clip_date}"),
    ("Game", "{game_name}"),
    ("Title", "{clip_title}"),
    ("Creator", "{clip_creator}"),
    ("Broadcaster", "{broadcaster_name}"),
    (" \u{a6} ", " \u{a6} "),
];

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Config {
    #[serde(default)]
    pub user: UserConfig,
    #[serde(default)]
    pub auth: AuthConfig,
    #[serde(default)]
    pub version: Version,
    /// Optional override for the Twitch web client id used for clip downloads.
    /// Twitch rotates this id from time to time; setting it here avoids a rebuild.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gql_client_id: Option<String>,
    /// Keep unknown keys so that nothing gets lost when saving.
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UserConfig {
    #[serde(default, deserialize_with = "null_as_empty")]
    pub default_user_name: String,
    #[serde(default = "default_schema", deserialize_with = "null_as_schema")]
    pub spacer: String,
    #[serde(default, deserialize_with = "null_as_empty")]
    pub dl_folder: String,
    /// Number of clips downloaded at the same time.
    #[serde(default = "default_parallel_downloads")]
    pub parallel_downloads: u32,
}

impl Default for UserConfig {
    fn default() -> Self {
        Self {
            default_user_name: String::new(),
            spacer: default_schema(),
            dl_folder: String::new(),
            parallel_downloads: default_parallel_downloads(),
        }
    }
}

fn default_parallel_downloads() -> u32 {
    3
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AuthConfig {
    #[serde(default, deserialize_with = "null_as_empty")]
    pub client_id: String,
    #[serde(default, deserialize_with = "null_as_empty")]
    pub client_secret: String,
    #[serde(default, deserialize_with = "null_as_empty")]
    pub access_token: String,
    /// Local time, format `%Y-%m-%d %H:%M:%S` (same as the Python version).
    #[serde(default, deserialize_with = "null_as_empty")]
    pub expires_at: String,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct Version {
    #[serde(default)]
    pub major: u32,
    #[serde(default)]
    pub minor: u32,
}

impl Version {
    pub fn current() -> Self {
        Self {
            major: env!("CARGO_PKG_VERSION_MAJOR").parse().unwrap_or(0),
            minor: env!("CARGO_PKG_VERSION_MINOR").parse().unwrap_or(0),
        }
    }
}

fn default_schema() -> String {
    DEFAULT_SCHEMA.to_string()
}

fn null_as_empty<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    Ok(Option::<String>::deserialize(d)?.unwrap_or_default())
}

fn null_as_schema<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    Ok(Option::<String>::deserialize(d)?
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(default_schema))
}

pub enum LoadStatus {
    Loaded,
    NotFound,
    Invalid(String),
}

/// Marker file of the portable (ZIP) version.
pub const PORTABLE_MARKER: &str = "portable.txt";

/// Where the configuration lives.
///
/// Portable mode: if a `config.json` (e.g. from the Python version) or the
/// `portable.txt` marker exists next to the executable, the configuration is
/// kept there. Otherwise the per-user configuration folder is used:
/// `%APPDATA%\tc_guidl` on Windows (the installed version), `~/.config/tc_guidl`
/// on Linux.
pub fn config_path() -> PathBuf {
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf));

    if let Some(dir) = &exe_dir {
        let candidate = dir.join(CONFIG_FILE);
        if candidate.exists() || dir.join(PORTABLE_MARKER).exists() {
            return candidate;
        }
    }
    dirs::config_dir()
        .map(|d| d.join("tc_guidl").join(CONFIG_FILE))
        .unwrap_or_else(|| PathBuf::from(CONFIG_FILE))
}

pub fn load(path: &Path) -> (Config, LoadStatus) {
    match std::fs::read_to_string(path) {
        Ok(text) => match serde_json::from_str::<Config>(&text) {
            Ok(cfg) => (cfg, LoadStatus::Loaded),
            Err(e) => (Config::default(), LoadStatus::Invalid(e.to_string())),
        },
        Err(_) => (Config::default(), LoadStatus::NotFound),
    }
}

pub fn save(path: &Path, cfg: &Config) -> Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("Cannot create {}", dir.display()))?;
    }
    let mut cfg = cfg.clone();
    cfg.version = Version::current();
    let json = serde_json::to_string_pretty(&cfg)?;

    // Write to a temporary file first so a crash never leaves a broken config.
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, json).with_context(|| format!("Cannot write {}", tmp.display()))?;
    std::fs::rename(&tmp, path).with_context(|| format!("Cannot write {}", path.display()))?;
    Ok(())
}

/// Thread-safe handle to the configuration that writes every change to disk.
pub struct ConfigStore {
    path: PathBuf,
    cfg: Mutex<Config>,
}

impl ConfigStore {
    pub fn new(path: PathBuf, cfg: Config) -> Self {
        Self { path, cfg: Mutex::new(cfg) }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn get(&self) -> Config {
        self.cfg.lock().unwrap().clone()
    }

    pub fn update(&self, f: impl FnOnce(&mut Config)) -> Result<()> {
        let mut cfg = self.cfg.lock().unwrap();
        f(&mut cfg);
        save(&self.path, &cfg)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_python_config() {
        let json = r#"{
            "auth": {"client_id": "abc", "client_secret": "def", "access_token": "tok", "expires_at": "2025-01-01 12:00:00"},
            "user": {"default_user_name": null, "dl_folder": "/tmp/clips", "spacer": "{clip_date} - {clip_title}"},
            "version": {"major": 1, "minor": 0}
        }"#;
        let cfg: Config = serde_json::from_str(json).unwrap();
        assert_eq!(cfg.auth.client_id, "abc");
        assert_eq!(cfg.user.default_user_name, "");
        assert_eq!(cfg.user.spacer, "{clip_date} - {clip_title}");
        assert_eq!(cfg.version.major, 1);
        assert_eq!(cfg.user.parallel_downloads, 3);
    }

    #[test]
    fn empty_config_gets_defaults() {
        let cfg: Config = serde_json::from_str("{}").unwrap();
        assert_eq!(cfg.user.spacer, DEFAULT_SCHEMA);
    }
}
