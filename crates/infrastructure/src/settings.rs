//! Persistent settings, stored as `settings.yaml` in the ravyra home dir
//! (default `~/.ravyra`). Pure appearance config only — the personas live in
//! `persona.yaml` (see `persona.rs`).

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

/// Name of the settings file inside the ravyra home dir.
pub const SETTINGS_FILE: &str = "settings.yaml";

/// Durable appearance preferences, persisted across sessions. Every field is
/// optional so older settings files keep loading; unset fields are omitted
/// from the YAML.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Settings {
    /// Selected TUI color theme (Ravyra/Cherry/Forest/Ocean/Orange).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub theme: Option<String>,
}

/// Absolute path of the settings file for a given ravyra home dir.
pub fn settings_path(home: &Path) -> PathBuf {
    home.join(SETTINGS_FILE)
}

impl Settings {
    /// Load settings from the ravyra home dir. A missing file is not an error —
    /// it simply yields defaults.
    pub fn load(home: &Path) -> Result<Self> {
        let path = settings_path(home);
        if !path.exists() {
            return Ok(Self::default());
        }
        let text = std::fs::read_to_string(&path)
            .with_context(|| format!("reading {}", path.display()))?;
        let settings: Settings = serde_yaml::from_str(&text)
            .with_context(|| format!("parsing {} as YAML", path.display()))?;
        Ok(settings)
    }

    /// Write settings to the ravyra home dir as YAML (parents are created by
    /// `Config::from_cli`, so we assume the dir exists).
    pub fn save(&self, home: &Path) -> Result<()> {
        let path = settings_path(home);
        let text = serde_yaml::to_string(self).context("serializing settings as YAML")?;
        std::fs::write(&path, text).with_context(|| format!("writing {}", path.display()))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_home(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("ravyra-settings-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn missing_file_yields_defaults() {
        let dir = temp_home("miss");
        let settings = Settings::load(&dir).unwrap();
        assert_eq!(settings, Settings::default());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn theme_roundtrips() {
        let dir = temp_home("theme");
        let settings = Settings {
            theme: Some("Ocean".to_string()),
        };
        settings.save(&dir).unwrap();
        let loaded = Settings::load(&dir).unwrap();
        assert_eq!(loaded.theme.as_deref(), Some("Ocean"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn older_file_without_theme_still_loads() {
        let dir = temp_home("old");
        std::fs::write(settings_path(&dir), "").unwrap();
        let loaded = Settings::load(&dir).unwrap();
        assert_eq!(loaded.theme, None);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn settings_file_carries_no_persona_fields() {
        // Personas belong to persona.yaml; settings.yaml is appearance only.
        let dir = temp_home("no-persona");
        Settings::default().save(&dir).unwrap();
        let text = std::fs::read_to_string(settings_path(&dir)).unwrap();
        assert!(!text.contains("user_name"));
        assert!(!text.contains("ravyra"));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
