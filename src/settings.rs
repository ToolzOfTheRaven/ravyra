//! Persistent settings, stored as `settings.yaml` in the pixy home dir
//! (default `~/.pixy`). Holds the configurable user profile and Pixy's own
//! persona profile; both are woven into the system prompt.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

/// Name of the settings file inside the pixy home dir.
pub const SETTINGS_FILE: &str = "settings.yaml";

/// Fallback user name when nothing is stored yet (one-shot mode never shows
/// the first-run dialog, so it needs *something* to interpolate).
pub const DEFAULT_USER_NAME: &str = "friend";

/// Durable user preferences, persisted across sessions. Every field is
/// optional so older settings files keep loading; unset fields are omitted
/// from the YAML and skipped in the system prompt.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Settings {
    /// Name of the user Pixy talks to; interpolated into the system prompt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_name: Option<String>,
    /// Age of the user, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_age: Option<u8>,
    /// Gender of the user (free-form label from the onboarding form).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_gender: Option<String>,
    /// Where the user lives (city / region).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_location: Option<String>,
    /// What the user does (job / craft).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_occupation: Option<String>,
    /// Things the user loves — fuel for Pixy's curiosity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_interests: Option<String>,
    /// Selected TUI color theme (Cherry/Purple/Green/Blue/Orange).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub theme: Option<String>,
    /// Pixy's own configurable persona (age, gender, …). Unset fields fall
    /// back to the defaults in `prompt.rs`.
    #[serde(default)]
    pub pixy: PixyProfile,
    /// Set once the onboarding form has been completed, so it does not
    /// reappear on every start.
    #[serde(default, skip_serializing_if = "is_false")]
    pub pixy_setup_done: bool,
}

/// Pixy's configurable persona. Every field is optional; the prompt builder
/// substitutes the classic persona defaults for anything missing.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PixyProfile {
    /// Pixy's age.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub age: Option<u8>,
    /// Pixy's gender (free-form label from the onboarding form).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gender: Option<String>,
    /// Where Pixy is from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub location: Option<String>,
    /// Things Pixy loves.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interests: Option<String>,
    /// How Pixy behaves (free-form trait description).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub behavior: Option<String>,
    /// How Pixy looks (free-form appearance description).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub appearance: Option<String>,
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// Absolute path of the settings file for a given pixy home dir.
pub fn settings_path(home: &Path) -> PathBuf {
    home.join(SETTINGS_FILE)
}

impl Settings {
    /// Load settings from the pixy home dir. A missing file is not an error —
    /// it simply yields defaults (first-run state).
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

    /// Write settings to the pixy home dir as YAML (parents are created by
    /// `Config::from_cli`, so we assume the dir exists).
    pub fn save(&self, home: &Path) -> Result<()> {
        let path = settings_path(home);
        let text = serde_yaml::to_string(self).context("serializing settings as YAML")?;
        std::fs::write(&path, text).with_context(|| format!("writing {}", path.display()))?;
        Ok(())
    }

    /// The name to show in the system prompt, falling back to the default
    /// when the user never set one.
    pub fn display_name(&self) -> &str {
        self.user_name
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .unwrap_or(DEFAULT_USER_NAME)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_file_yields_defaults() {
        let dir = std::env::temp_dir().join(format!("pixy-settings-miss-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let settings = Settings::load(&dir).unwrap();
        assert_eq!(settings.user_name, None);
        assert_eq!(settings.display_name(), DEFAULT_USER_NAME);
    }

    #[test]
    fn save_load_roundtrip() {
        let dir = std::env::temp_dir().join(format!("pixy-settings-rt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let settings = Settings {
            user_name: Some("Alex".to_string()),
            ..Default::default()
        };
        settings.save(&dir).unwrap();
        assert!(settings_path(&dir).exists());
        let loaded = Settings::load(&dir).unwrap();
        assert_eq!(loaded.user_name.as_deref(), Some("Alex"));
        assert_eq!(loaded.display_name(), "Alex");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn blank_name_falls_back_to_default() {
        let settings = Settings {
            user_name: Some("   ".to_string()),
            ..Default::default()
        };
        assert_eq!(settings.display_name(), DEFAULT_USER_NAME);
    }

    #[test]
    fn full_profile_roundtrips() {
        let dir = std::env::temp_dir().join(format!("pixy-settings-full-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let settings = Settings {
            user_name: Some("Alex".to_string()),
            user_age: Some(30),
            user_gender: Some("male".to_string()),
            user_location: Some("Berlin".to_string()),
            user_occupation: Some("game dev".to_string()),
            user_interests: Some("retro hardware, synthwave".to_string()),
            ..Default::default()
        };
        settings.save(&dir).unwrap();
        let loaded = Settings::load(&dir).unwrap();
        assert_eq!(loaded.user_age, Some(30));
        assert_eq!(loaded.user_gender.as_deref(), Some("male"));
        assert_eq!(loaded.user_location.as_deref(), Some("Berlin"));
        assert_eq!(loaded.user_occupation.as_deref(), Some("game dev"));
        assert_eq!(
            loaded.user_interests.as_deref(),
            Some("retro hardware, synthwave")
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn pixy_profile_roundtrips() {
        let dir = std::env::temp_dir().join(format!("pixy-settings-pixy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let settings = Settings {
            user_name: Some("Alex".to_string()),
            pixy: PixyProfile {
                age: Some(22),
                gender: Some("female".to_string()),
                location: Some("Berlin".to_string()),
                interests: Some("retro hardware".to_string()),
                behavior: Some("flirty and uncensored".to_string()),
                appearance: Some("chubby gothic girl, black hair, eyeliner".to_string()),
            },
            pixy_setup_done: true,
            ..Default::default()
        };
        settings.save(&dir).unwrap();
        let loaded = Settings::load(&dir).unwrap();
        assert_eq!(loaded.pixy, settings.pixy);
        assert!(loaded.pixy_setup_done);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn older_file_without_new_fields_still_loads() {
        let dir = std::env::temp_dir().join(format!("pixy-settings-old-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(settings_path(&dir), "user_name: Alex\n").unwrap();
        let loaded = Settings::load(&dir).unwrap();
        assert_eq!(loaded.user_name.as_deref(), Some("Alex"));
        assert_eq!(loaded.user_age, None);
        assert_eq!(loaded.theme, None);
        assert_eq!(loaded.pixy, PixyProfile::default());
        assert!(!loaded.pixy_setup_done);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn theme_roundtrips() {
        let dir = std::env::temp_dir().join(format!("pixy-settings-theme-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let settings = Settings {
            theme: Some("Blue".to_string()),
            ..Default::default()
        };
        settings.save(&dir).unwrap();
        let loaded = Settings::load(&dir).unwrap();
        assert_eq!(loaded.theme.as_deref(), Some("Blue"));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
