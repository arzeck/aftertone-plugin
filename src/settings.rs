//! Persistent Plugin Settings (`aftertone-plugin.json`)
//! Stored alongside the executable (never touches `aftertone-native`'s `settings.json`).

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

pub const SETTINGS_FILE_NAME: &str = "aftertone-plugin.json";
pub const LEGACY_TAILSCALE_FILE_NAME: &str = "tailscale.enabled";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum UpdateMode {
    #[default]
    NotifyOnly,
    AutoUpdate,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct PluginSettings {
    pub tailscale_enabled: bool,
    pub app_update_mode: UpdateMode,
    pub ytdlp_update_mode: UpdateMode,
}

/// Returns the directory containing the running executable.
pub fn exe_dir() -> Option<PathBuf> {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
}

/// Returns the path to `aftertone-plugin.json` beside the executable.
pub fn settings_path() -> Option<PathBuf> {
    exe_dir().map(|d| d.join(SETTINGS_FILE_NAME))
}

/// Loads `PluginSettings` from `dir`, migrating legacy `tailscale.enabled` if the JSON file is absent.
/// Falls back cleanly to defaults if the file is missing or corrupted.
pub fn load_settings_from_dir(dir: &Path) -> PluginSettings {
    let json_path = dir.join(SETTINGS_FILE_NAME);
    if json_path.exists() {
        return std::fs::read_to_string(&json_path)
            .ok()
            .and_then(|raw| serde_json::from_str::<PluginSettings>(&raw).ok())
            .unwrap_or_default();
    }

    let mut settings = PluginSettings::default();
    if dir.join(LEGACY_TAILSCALE_FILE_NAME).exists() {
        settings.tailscale_enabled = true;
    }
    settings
}

/// Atomically persists `PluginSettings` to `dir/aftertone-plugin.json` via a `.tmp` file + rename.
pub fn save_settings_to_dir(dir: &Path, settings: &PluginSettings) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let target = dir.join(SETTINGS_FILE_NAME);
    let tmp = dir.join(format!("{}.tmp", SETTINGS_FILE_NAME));
    let json = serde_json::to_string_pretty(settings)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;

    std::fs::write(&tmp, format!("{}\n", json))?;
    if let Err(err) = std::fs::rename(&tmp, &target) {
        // On Windows, rename can fail if target exists on some filesystems; retry once after remove.
        if target.exists() {
            let _ = std::fs::remove_file(&target);
            std::fs::rename(&tmp, &target).map_err(|_| err)?;
        } else {
            let _ = std::fs::remove_file(&tmp);
            return Err(err);
        }
    }
    Ok(())
}

pub fn load_settings() -> PluginSettings {
    exe_dir()
        .map(|d| load_settings_from_dir(&d))
        .unwrap_or_default()
}

pub fn save_settings(settings: &PluginSettings) -> std::io::Result<()> {
    let Some(dir) = exe_dir() else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "Cannot locate executable directory",
        ));
    };
    save_settings_to_dir(&dir, settings)
}
