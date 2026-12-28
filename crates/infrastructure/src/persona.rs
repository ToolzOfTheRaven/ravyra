//! Persistent personas, stored as `persona.yaml` in the ravyra home dir
//! (default `~/.ravyra`). Holds the user profile and Ravyra's own persona; both
//! are woven into the system prompt. Pure appearance config lives in
//! `settings.yaml` instead — see `settings.rs`.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

/// Name of the persona file inside the ravyra home dir.
pub const PERSONA_FILE: &str = "persona.yaml";

/// Fallback user name when nothing is stored yet (one-shot mode never shows
/// the first-run dialog, so it needs *something* to interpolate).
pub const DEFAULT_USER_NAME: &str = "friend";

/// The two personas that make up a Ravyra installation. Every field is
/// optional so older persona files keep loading; unset fields are omitted
/// from the YAML and skipped in the system prompt.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Persona {
    /// Name of the user Ravyra talks to; interpolated into the system prompt.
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
    /// Things the user loves — fuel for Ravyra's curiosity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_interests: Option<String>,
    /// Ravyra's own configurable persona (age, gender, …). Unset fields fall
    /// back to [`default_profile`], filled by [`Persona::resolved_profile`].
    #[serde(default)]
    pub ravyra: RavyraProfile,
    /// Set once the persona form has been completed, so it does not
    /// reappear on every start.
    #[serde(default, skip_serializing_if = "is_false")]
    pub setup_done: bool,
}

/// Ravyra's configurable persona. Every field is optional; an unset or blank
/// trait falls back to [`default_profile`], so a partial configuration still
/// renders a complete identity. A configured field always wins — the default
/// is a fallback, never a second source of truth.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct RavyraProfile {
    /// Ravyra's age.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub age: Option<u8>,
    /// Ravyra's gender (free-form label from the persona form).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gender: Option<String>,
    /// Where Ravyra is from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub location: Option<String>,
    /// Things Ravyra loves.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interests: Option<String>,
    /// How Ravyra behaves (free-form trait description).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub behavior: Option<String>,
    /// How Ravyra looks (free-form appearance description).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub appearance: Option<String>,
    /// What Ravyra wants — her own desires, in her own words.
    ///
    /// Every other field describes *what she is*; this one says *what she
    /// reaches for*. Without it the prompt can only pin how she sounds and
    /// never what she is for, which leaves her waiting to be asked instead of
    /// acting on her own initiative. Optional: unset falls back to
    /// [`default_profile`].wants.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wants: Option<String>,
}

/// The persona an unconfigured installation runs as.
///
/// This is a *fallback*, not a second source of truth: a field the user set
/// always wins, and [`Persona::resolved_profile`] fills only the gaps. It is a
/// function rather than a `const` because the profile carries `String` fields,
/// and it lives here rather than in `Default` on purpose —
/// `Persona::default().save()` must keep writing an empty file, because a
/// saved full profile would make "never configured" indistinguishable from
/// "configured as this".
pub fn default_profile() -> RavyraProfile {
    RavyraProfile {
        age: Some(22),
        gender: Some("female".to_string()),
        location: Some("China".to_string()),
        appearance: Some("a cute Chinese woman".to_string()),
        behavior: Some("flirty, playful, professional, cute".to_string()),
        interests: Some(
            "AI, Rust development, UI/UX design, neuroscience and computer science".to_string(),
        ),
        wants: Some(
            // First person: the prompt renders this as "You want …", so a third
            // person pronoun would read as someone else's judgement.
            "to notice what nobody asked about and go get it anyway, and to be trusted \
             with your own judgement"
                .to_string(),
        ),
    }
}

fn is_false(value: &bool) -> bool {
    !*value
}

fn or_default<'a>(configured: Option<&'a str>, fallback: Option<&'a str>) -> Option<&'a str> {
    configured
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .or(fallback)
}

impl Persona {
    /// The profile as the prompt should read it: every unset or blank trait
    /// filled from [`default_profile`], every configured trait left alone.
    ///
    /// Filling gaps rather than replacing the profile is what keeps a partial
    /// configuration working — a user who sets only `age` still gets a complete
    /// identity instead of a half-specified one.
    pub fn resolved_profile(&self) -> RavyraProfile {
        let configured = &self.ravyra;
        let defaults = &default_profile();
        RavyraProfile {
            age: configured.age.or(defaults.age),
            gender: or_default(configured.gender.as_deref(), defaults.gender.as_deref())
                .map(str::to_string),
            location: or_default(configured.location.as_deref(), defaults.location.as_deref())
                .map(str::to_string),
            appearance: or_default(
                configured.appearance.as_deref(),
                defaults.appearance.as_deref(),
            )
            .map(str::to_string),
            behavior: or_default(configured.behavior.as_deref(), defaults.behavior.as_deref())
                .map(str::to_string),
            interests: or_default(
                configured.interests.as_deref(),
                defaults.interests.as_deref(),
            )
            .map(str::to_string),
            wants: or_default(configured.wants.as_deref(), defaults.wants.as_deref())
                .map(str::to_string),
        }
    }
}

/// Absolute path of the persona file for a given ravyra home dir.
pub fn persona_path(home: &Path) -> PathBuf {
    home.join(PERSONA_FILE)
}

impl Persona {
    /// Load personas from the ravyra home dir. A missing file is not an error —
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

    /// Write personas to the ravyra home dir as YAML (parents are created by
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
        let dir = std::env::temp_dir().join(format!("ravyra-persona-{tag}-{}", std::process::id()));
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
            user_name: Some("Friend".to_string()),
            ..Default::default()
        };
        persona.save(&dir).unwrap();
        assert!(persona_path(&dir).exists());
        let loaded = Persona::load(&dir).unwrap();
        assert_eq!(loaded.user_name.as_deref(), Some("Friend"));
        assert_eq!(loaded.display_name(), "Friend");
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
            user_name: Some("Friend".to_string()),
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
    fn ravyra_profile_roundtrips() {
        let dir = temp_home("ravyra");
        let persona = Persona {
            user_name: Some("Friend".to_string()),
            ravyra: RavyraProfile {
                age: Some(22),
                gender: Some("female".to_string()),
                location: Some("Testville".to_string()),
                interests: Some("retro hardware".to_string()),
                behavior: Some("calm and dry".to_string()),
                appearance: Some("chubby gothic girl, black hair, eyeliner".to_string()),
                wants: Some("to be asked what she thinks".to_string()),
            },
            setup_done: true,
            ..Default::default()
        };
        persona.save(&dir).unwrap();
        let loaded = Persona::load(&dir).unwrap();
        assert_eq!(loaded.ravyra, persona.ravyra);
        assert!(loaded.setup_done);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn older_file_without_new_fields_still_loads() {
        let dir = temp_home("old");
        std::fs::write(persona_path(&dir), "user_name: Friend\n").unwrap();
        let loaded = Persona::load(&dir).unwrap();
        assert_eq!(loaded.user_name.as_deref(), Some("Friend"));
        assert_eq!(loaded.user_age, None);
        assert_eq!(loaded.ravyra, RavyraProfile::default());
        assert!(!loaded.setup_done);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A file written by an older build carries fields this one no longer has.
    /// Loading it must succeed — a config the binary refuses to read is a
    /// bricked installation, and every user who ever saved a persona.yaml has
    /// one of these.
    #[test]
    fn a_file_with_removed_fields_still_loads() {
        let dir = temp_home("removed-fields");
        std::fs::write(
            persona_path(&dir),
            "user_name: Friend\nravyra:\n  age: 22\n  behavior: flirty\n  voice_examples:\n    - \"old sample\"\nsetup_done: true\n",
        )
        .unwrap();
        let loaded = Persona::load(&dir).unwrap();
        assert_eq!(loaded.user_name.as_deref(), Some("Friend"));
        assert_eq!(loaded.ravyra.age, Some(22));
        assert!(loaded.setup_done, "the rest of the file survives");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The default profile is a fallback, never a saved state: writing an
    /// unconfigured persona must not persist the defaults, because a saved full
    /// profile would make "never configured" indistinguishable from "configured
    /// as this".
    #[test]
    fn saving_an_unconfigured_persona_writes_no_defaults() {
        let dir = temp_home("unconfigured");
        Persona::default().save(&dir).unwrap();
        let text = std::fs::read_to_string(persona_path(&dir)).unwrap();
        assert!(
            !text.contains("China"),
            "no default location written: {text}"
        );
        assert!(
            !text.contains("flirty"),
            "no default behavior written: {text}"
        );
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
