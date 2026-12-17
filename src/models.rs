//! Local model configuration persisted as `models.yaml` in the pixy home dir.
//!
//! This stores the inference endpoint and model selection used by the harness.
//! Only local/OpenAI-compatible endpoints are supported by the harness.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

/// Name of the models config file inside the pixy home dir.
pub const MODELS_FILE: &str = "models.yaml";

/// Vision/image-input mode for multimodal models.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VisionMode {
    /// Probe model metadata from /models; fall back to unknown (allow with warning).
    #[default]
    Auto,
    /// Treat model as image-capable.
    On,
    /// Treat model as text-only.
    Off,
}

impl VisionMode {
    pub fn label(self) -> &'static str {
        match self {
            VisionMode::Auto => "auto",
            VisionMode::On => "on",
            VisionMode::Off => "off",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        match name.trim().to_lowercase().as_str() {
            "auto" | "detect" => Some(Self::Auto),
            "on" | "true" | "yes" | "1" => Some(Self::On),
            "off" | "false" | "no" | "0" => Some(Self::Off),
            _ => None,
        }
    }
}

/// Resolve the effective image-support flag from the user's explicit setting
/// and an optional server probe result. This is the single vision rule used
/// everywhere: explicit On/Off always wins; Auto trusts the most recent
/// probe and falls back to unsupported when nothing has been probed yet.
pub fn resolve_image_support(vision: VisionMode, probe: Option<bool>) -> bool {
    match vision {
        VisionMode::On => true,
        VisionMode::Off => false,
        VisionMode::Auto => probe.unwrap_or(false),
    }
}

/// Thinking/reasoning effort for models that support it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThinkingMode {
    #[default]
    Off,
    Low,
    Medium,
    High,
    ExtraHigh,
}

impl ThinkingMode {
    pub fn label(self) -> &'static str {
        match self {
            ThinkingMode::Off => "off",
            ThinkingMode::Low => "low",
            ThinkingMode::Medium => "medium",
            ThinkingMode::High => "high",
            ThinkingMode::ExtraHigh => "extra high",
        }
    }

    /// Parse a thinking mode from user input (case/separator insensitive).
    pub fn from_name(name: &str) -> Option<Self> {
        let key = name.trim().to_lowercase().replace(['-', ' '], "_");
        match key.as_str() {
            "off" | "none" | "0" | "false" => Some(Self::Off),
            "low" => Some(Self::Low),
            "medium" | "med" => Some(Self::Medium),
            "high" | "hight" => Some(Self::High),
            "extra_high" | "extrahigh" | "extra_hight" | "xhigh" | "very_high" | "max" => {
                Some(Self::ExtraHigh)
            }
            _ => None,
        }
    }

    /// Value sent as OpenAI-compatible `reasoning_effort`, if any.
    pub fn reasoning_effort(self) -> Option<&'static str> {
        match self {
            ThinkingMode::Off => None,
            ThinkingMode::Low => Some("low"),
            ThinkingMode::Medium => Some("medium"),
            ThinkingMode::High => Some("high"),
            // Common extension used by some local servers; harmless if ignored.
            ThinkingMode::ExtraHigh => Some("max"),
        }
    }
}

/// Persisted local model configuration.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ModelConfig {
    /// OpenAI-compatible base URL, e.g. http://127.0.0.1:8080/v1
    pub base_url: String,
    /// Model id served by the backend.
    pub model: String,
    /// Thinking/reasoning mode.
    #[serde(default)]
    pub thinking: ThinkingMode,
    /// Vision/image-input mode.
    #[serde(default)]
    pub vision: VisionMode,
}

impl ModelConfig {
    pub fn new(
        base_url: impl Into<String>,
        model: impl Into<String>,
        thinking: ThinkingMode,
    ) -> Self {
        Self::new_with_vision(base_url, model, thinking, VisionMode::Auto)
    }

    pub fn new_with_vision(
        base_url: impl Into<String>,
        model: impl Into<String>,
        thinking: ThinkingMode,
        vision: VisionMode,
    ) -> Self {
        Self {
            base_url: normalize_base_url(&base_url.into()),
            model: model.into().trim().to_string(),
            thinking,
            vision,
        }
    }

    pub fn path(home: &Path) -> PathBuf {
        home.join(MODELS_FILE)
    }

    /// Load from `~/.pixy/models.yaml`. Missing file returns `None`.
    /// Loaded configs are normalized and validated against the local-only policy.
    pub fn load(home: &Path) -> Result<Option<Self>> {
        let path = Self::path(home);
        if !path.exists() {
            return Ok(None);
        }
        let text = std::fs::read_to_string(&path)
            .with_context(|| format!("reading {}", path.display()))?;
        let cfg: Self = serde_yaml::from_str(&text)
            .with_context(|| format!("parsing {} as YAML", path.display()))?;
        Ok(Some(cfg.validated_local()?))
    }

    /// Save to `~/.pixy/models.yaml`.
    pub fn save(&self, home: &Path) -> Result<()> {
        let cfg = self.validated_local()?;
        let path = Self::path(home);
        let text = serde_yaml::to_string(&cfg).context("serializing model config as YAML")?;
        std::fs::write(&path, text).with_context(|| format!("writing {}", path.display()))?;
        Ok(())
    }

    /// Validate and normalize a config for the local-only harness policy.
    pub fn validated_local(&self) -> Result<Self> {
        let base_url = normalize_base_url(&self.base_url);
        anyhow::ensure!(
            is_local_base_url(&base_url),
            "refusing non-local model base URL '{}'. pixy supports local OpenAI-compatible endpoints only (http://127.0.0.1/..., http://localhost/..., http://[::1]/...).",
            base_url
        );
        let model = self.model.trim().to_string();
        anyhow::ensure!(!model.is_empty(), "model name must not be empty");
        Ok(Self {
            base_url,
            model,
            thinking: self.thinking,
            vision: self.vision,
        })
    }

    /// A short display string for the status/transcript.
    pub fn summary(&self) -> String {
        format!(
            "{} @ {} (thinking: {}, vision: {})",
            self.model,
            self.base_url,
            self.thinking.label(),
            self.vision.label()
        )
    }
}

/// Normalize base URL by trimming whitespace and trailing slashes.
pub fn normalize_base_url(url: &str) -> String {
    url.trim().trim_end_matches('/').to_string()
}

/// True for loopback endpoints: the harness supports local models only.
pub fn is_local_base_url(url: &str) -> bool {
    let u = url.trim().to_lowercase();
    u.starts_with("http://127.0.0.1")
        || u.starts_with("http://localhost")
        || u.starts_with("http://[::1]")
        || u.starts_with("https://127.0.0.1")
        || u.starts_with("https://localhost")
        || u.starts_with("https://[::1]")
        || u.starts_with("http://0.0.0.0")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validated_local_rejects_remote_endpoints() {
        let cfg = ModelConfig::new("https://example.com/v1", "m", ThinkingMode::Off);
        let err = cfg.validated_local().unwrap_err().to_string();
        assert!(err.contains("refusing non-local"));
    }

    #[test]
    fn explicit_vision_modes_win_regardless_of_probe() {
        assert!(resolve_image_support(VisionMode::On, Some(false)));
        assert!(resolve_image_support(VisionMode::On, None));
        assert!(!resolve_image_support(VisionMode::Off, Some(true)));
        assert!(!resolve_image_support(VisionMode::Off, None));
    }

    #[test]
    fn auto_vision_follows_the_probe_and_defaults_to_unsupported() {
        assert!(resolve_image_support(VisionMode::Auto, Some(true)));
        assert!(!resolve_image_support(VisionMode::Auto, Some(false)));
        assert!(!resolve_image_support(VisionMode::Auto, None));
    }

    #[test]
    fn missing_file_returns_none() {
        let dir = std::env::temp_dir().join(format!("pixy-models-miss-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        assert!(ModelConfig::load(&dir).unwrap().is_none());
    }

    #[test]
    fn roundtrip() {
        let dir = std::env::temp_dir().join(format!("pixy-models-rt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = ModelConfig::new_with_vision(
            "http://localhost:8080/v1/",
            "qwen-local",
            ThinkingMode::High,
            VisionMode::On,
        );
        cfg.save(&dir).unwrap();
        let loaded = ModelConfig::load(&dir).unwrap().unwrap();
        assert_eq!(loaded.base_url, "http://localhost:8080/v1");
        assert_eq!(loaded.model, "qwen-local");
        assert_eq!(loaded.thinking, ThinkingMode::High);
        assert_eq!(loaded.vision, VisionMode::On);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn thinking_effort_mapping() {
        assert_eq!(ThinkingMode::Off.reasoning_effort(), None);
        assert_eq!(ThinkingMode::Medium.reasoning_effort(), Some("medium"));
        assert_eq!(ThinkingMode::ExtraHigh.reasoning_effort(), Some("max"));
    }
}
