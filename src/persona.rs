//! Persistent personas, stored as `persona.yaml` in the pixy home dir
//! (default `~/.pixy`). Holds the user profile and Pixy's own persona; both
//! are woven into the system prompt. Pure appearance config lives in
//! `settings.yaml` instead — see `settings.rs`.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

/// Name of the persona file inside the pixy home dir.
pub const PERSONA_FILE: &str = "persona.yaml";

/// Fallback user name when nothing is stored yet (one-shot mode never shows
/// the first-run dialog, so it needs *something* to interpolate).
pub const DEFAULT_USER_NAME: &str = "friend";

/// The two personas that make up a Pixy installation. Every field is
/// optional so older persona files keep loading; unset fields are omitted
/// from the YAML and skipped in the system prompt.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Persona {
    /// Name of the user Pixy talks to; interpolated into the system prompt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_name: Option<String>,
    /// Age of the user, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_age: Option<u8>,
    /// Gender of the user (free-form label from the persona form).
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
    /// Pixy's own configurable persona (age, gender, …). Unset fields fall
    /// back to the defaults in `prompt.rs`.
    #[serde(default)]
    pub pixy: PixyProfile,
    /// Set once the persona form has been completed, so it does not
    /// reappear on every start.
    #[serde(default, skip_serializing_if = "is_false")]
    pub setup_done: bool,
}

/// Pixy's configurable persona. Every field is optional; the prompt builder
/// substitutes the classic persona defaults for anything missing.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PixyProfile {
    /// Pixy's age.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub age: Option<u8>,
    /// Pixy's gender (free-form label from the persona form).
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
    /// What Pixy wants — her own desires, in her own words.
    ///
    /// Every other field describes *what she is*; this one says *what she
    /// reaches for*. Without it the prompt can only pin how she sounds and
    /// never what she is for, which leaves her waiting to be asked instead of
    /// acting on her own initiative. Optional: unset renders no block at all.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wants: Option<String>,
    /// Verbatim sample turns in Pixy's own voice.
    ///
    /// A description of a texture is not the texture: `behavior` tells the model
    /// *how* to sound with adjectives, while these lines show it. Imitation is a
    /// far stronger signal than instruction, which is why this field earns its
    /// place in the prompt despite costing tokens.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub voice_examples: Vec<String>,
}

/// Most voice examples kept in the prompt. Three is the sweet spot: enough to
/// establish rhythm and register, cheap enough that it cannot crowd out the
/// identity blocks it is meant to reinforce.
pub const MAX_VOICE_EXAMPLES: usize = 3;

/// Hard per-example cap (chars) so one runaway line cannot dominate the prompt.
const MAX_VOICE_EXAMPLE_CHARS: usize = 220;

/// Cut a voice example at a character count, never a byte offset: `truncate`
/// panics when the offset lands mid-character, which a CJK or accented example
/// would do.
fn truncate_voice_example(example: &str) -> String {
    if example.chars().count() <= MAX_VOICE_EXAMPLE_CHARS {
        return example.to_string();
    }
    let cut: String = example.chars().take(MAX_VOICE_EXAMPLE_CHARS - 1).collect();
    format!("{cut}…")
}

impl PixyProfile {
    /// Voice examples ready for the prompt: trimmed, blank entries dropped,
    /// over-long lines cut with an ellipsis, capped at [`MAX_VOICE_EXAMPLES`].
    /// Returns empty when the profile has none, so the caller can skip the block
    /// entirely instead of rendering an empty one.
    pub fn voice_examples(&self) -> Vec<String> {
        self.voice_examples
            .iter()
            .map(|example| example.trim())
            .filter(|example| !example.is_empty())
            .map(truncate_voice_example)
            .take(MAX_VOICE_EXAMPLES)
            .collect()
    }
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// Absolute path of the persona file for a given pixy home dir.
pub fn persona_path(home: &Path) -> PathBuf {
    home.join(PERSONA_FILE)
}

impl Persona {
    /// Load personas from the pixy home dir. A missing file is not an error —
    /// it simply yields defaults (first-run state).
    pub fn load(home: &Path) -> Result<Self> {
        let path = persona_path(home);
        if !path.exists() {
            return Ok(Self::default());
        }
        let text = std::fs::read_to_string(&path)
            .with_context(|| format!("reading {}", path.display()))?;
        let persona: Persona = serde_yaml::from_str(&text)
            .with_context(|| format!("parsing {} as YAML", path.display()))?;
        Ok(persona)
    }

    /// Write personas to the pixy home dir as YAML (parents are created by
    /// `Config::from_cli`, so we assume the dir exists).
    pub fn save(&self, home: &Path) -> Result<()> {
        let path = persona_path(home);
        let text = serde_yaml::to_string(self).context("serializing persona as YAML")?;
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

    fn temp_home(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("pixy-persona-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn missing_file_yields_defaults() {
        let dir = temp_home("miss");
        let persona = Persona::load(&dir).unwrap();
        assert_eq!(persona.user_name, None);
        assert_eq!(persona.display_name(), DEFAULT_USER_NAME);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn save_load_roundtrip() {
        let dir = temp_home("rt");
        let persona = Persona {
            user_name: Some("Alex".to_string()),
            ..Default::default()
        };
        persona.save(&dir).unwrap();
        assert!(persona_path(&dir).exists());
        let loaded = Persona::load(&dir).unwrap();
        assert_eq!(loaded.user_name.as_deref(), Some("Alex"));
        assert_eq!(loaded.display_name(), "Alex");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn blank_name_falls_back_to_default() {
        let persona = Persona {
            user_name: Some("   ".to_string()),
            ..Default::default()
        };
        assert_eq!(persona.display_name(), DEFAULT_USER_NAME);
    }

    #[test]
    fn full_user_profile_roundtrips() {
        let dir = temp_home("user");
        let persona = Persona {
            user_name: Some("Alex".to_string()),
            user_age: Some(30),
            user_gender: Some("male".to_string()),
            user_location: Some("Testville".to_string()),
            user_occupation: Some("game dev".to_string()),
            user_interests: Some("retro hardware, synthwave".to_string()),
            ..Default::default()
        };
        persona.save(&dir).unwrap();
        let loaded = Persona::load(&dir).unwrap();
        assert_eq!(loaded.user_age, Some(30));
        assert_eq!(loaded.user_gender.as_deref(), Some("male"));
        assert_eq!(loaded.user_location.as_deref(), Some("Testville"));
        assert_eq!(loaded.user_occupation.as_deref(), Some("game dev"));
        assert_eq!(
            loaded.user_interests.as_deref(),
            Some("retro hardware, synthwave")
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn pixy_profile_roundtrips() {
        let dir = temp_home("pixy");
        let persona = Persona {
            user_name: Some("Alex".to_string()),
            pixy: PixyProfile {
                age: Some(22),
                gender: Some("female".to_string()),
                location: Some("Testville".to_string()),
                interests: Some("retro hardware".to_string()),
                behavior: Some("calm and dry".to_string()),
                appearance: Some("chubby gothic girl, black hair, eyeliner".to_string()),
                wants: Some("to be asked what she thinks".to_string()),
                voice_examples: vec![
                    "Dry one-liner, no hedging.".to_string(),
                    "Second sample, still dry.".to_string(),
                ],
            },
            setup_done: true,
            ..Default::default()
        };
        persona.save(&dir).unwrap();
        let loaded = Persona::load(&dir).unwrap();
        assert_eq!(loaded.pixy, persona.pixy);
        assert!(loaded.setup_done);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn older_file_without_new_fields_still_loads() {
        let dir = temp_home("old");
        std::fs::write(persona_path(&dir), "user_name: Alex\n").unwrap();
        let loaded = Persona::load(&dir).unwrap();
        assert_eq!(loaded.user_name.as_deref(), Some("Alex"));
        assert_eq!(loaded.user_age, None);
        assert_eq!(loaded.pixy, PixyProfile::default());
        assert!(!loaded.setup_done);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn persona_file_never_carries_the_theme() {
        // Theme is appearance config and belongs to settings.yaml only.
        let dir = temp_home("no-theme");
        Persona::default().save(&dir).unwrap();
        let text = std::fs::read_to_string(persona_path(&dir)).unwrap();
        assert!(!text.contains("theme"));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
