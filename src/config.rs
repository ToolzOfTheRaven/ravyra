use anyhow::{Context, Result};
use std::path::PathBuf;

use crate::models::{self, ModelConfig, ThinkingMode, ThinkingStyle, VisionMode};
use crate::persona::Persona;
use crate::settings::Settings;
use crate::tokens::TokenProfile;

/// Runtime configuration for the harness, resolved from CLI/env.
#[derive(Clone, Debug)]
pub struct Config {
    pub base_url: String,
    pub model: String,
    pub thinking: ThinkingMode,
    /// Request shape for the thinking field (M10): which backend's reasoning
    /// parameter this endpoint expects, or none at all.
    pub thinking_style: ThinkingStyle,
    pub vision: VisionMode,
    /// Resolved capability for the current model (after startup probe/mode).
    pub model_supports_images: bool,
    /// Most recent server probe for the current model's image capability
    /// (None = never probed). Invalidated whenever the model config changes.
    pub vision_probe: Option<bool>,
    /// Which character-class weights estimate this endpoint's token count (M11).
    /// Carried with the endpoint, because a tokenizer is a property of the
    /// server, not of the harness.
    pub token_profile: TokenProfile,
    pub workdir: PathBuf,
    pub home: PathBuf,
    pub initial_message: Option<String>,
    /// Appearance config, persisted in settings.yaml (theme only).
    pub settings: Settings,
    /// Durable personas referenced in the system prompt (persona.yaml).
    pub persona: Persona,
    /// Explicit offline override (`--no-internet` / `PIXY_OFFLINE`): skip the
    /// reachability probe and the Tor bootstrap entirely.
    pub offline: bool,
}

impl Config {
    pub fn from_cli(cli: super::Cli) -> Result<Self> {
        let home = expand_tilde(&cli.home).context("resolving home directory")?;
        std::fs::create_dir_all(&home).context("creating pixy home directory")?;
        let workdir = std::fs::canonicalize(&cli.workdir).context("resolving workdir")?;
        let settings = Settings::load(&home).context("loading settings")?;
        let persona = Persona::load(&home).context("loading personas")?;

        let default_base = "http://127.0.0.1:8080/v1";
        let default_model = "qwen4-35b-a3b-ud-iq4_xs";
        let mut base_url = cli.base_url.clone();
        let mut model = cli.model.clone();
        let mut thinking = ThinkingMode::Off;
        let mut thinking_style = ThinkingStyle::None;
        let mut vision = VisionMode::Auto;
        let mut token_profile = TokenProfile::default();

        if let Some(saved) = ModelConfig::load(&home).context("loading model config")? {
            let saved = saved
                .validated_local()
                .context("invalid saved models.yaml; refusing non-local endpoint")?;
            if cli.base_url == default_base && std::env::var("PIXY_BASE_URL").is_err() {
                base_url = saved.base_url;
            }
            if cli.model == default_model && std::env::var("PIXY_MODEL").is_err() {
                model = saved.model;
            }
            thinking = saved.thinking;
            vision = saved.vision;
            thinking_style = saved.thinking_style;
            token_profile = saved.token_profile;
        }

        let mut model_config = ModelConfig::new_with_vision(base_url, model, thinking, vision)
            .validated_local()
            .context("invalid model configuration")?;
        // The saved style is a property of the endpoint, so it carries over even
        // when the CLI overrode the URL or model name.
        model_config.thinking_style = thinking_style;
        // The saved profile belongs to the endpoint, so it carries over even when
        // the CLI overrode the URL or model name.
        model_config.token_profile = token_profile;

        Ok(Config {
            base_url: model_config.base_url,
            model: model_config.model,
            thinking: model_config.thinking,
            thinking_style: model_config.thinking_style,
            vision: model_config.vision,
            // Conservative default until startup probe runs (TUI probes /models);
            // Auto with no probe yet resolves through the shared vision rule.
            model_supports_images: models::resolve_image_support(model_config.vision, None),
            vision_probe: None,
            token_profile: model_config.token_profile,
            workdir,
            home,
            initial_message: cli.message,
            settings,
            persona,
            offline: cli.no_internet,
        })
    }

    /// Apply a new model configuration at runtime and persist it.
    pub fn apply_model_config(&mut self, cfg: &ModelConfig) -> Result<()> {
        let cfg = cfg.validated_local()?;
        cfg.save(&self.home)?;
        self.base_url = cfg.base_url;
        self.model = cfg.model;
        self.thinking = cfg.thinking;
        self.vision = cfg.vision;
        self.thinking_style = cfg.thinking_style;
        self.token_profile = cfg.token_profile;
        // A new model invalidates any earlier probe; the worker re-probes and
        // refreshes both slots through the shared vision rule.
        self.vision_probe = None;
        self.model_supports_images = models::resolve_image_support(self.vision, None);
        Ok(())
    }

    /// Snapshot the current model configuration.
    pub fn model_config(&self) -> ModelConfig {
        ModelConfig {
            thinking_style: self.thinking_style,
            token_profile: self.token_profile,
            ..ModelConfig::new_with_vision(
                self.base_url.clone(),
                self.model.clone(),
                self.thinking,
                self.vision,
            )
        }
    }
}

fn expand_tilde(path: &std::path::Path) -> Result<PathBuf> {
    let Some(rest) = path.to_str() else {
        return Ok(path.to_path_buf());
    };
    if rest == "~" {
        return dirs_home().context("no home directory available");
    }
    if let Some(suffix) = rest.strip_prefix("~/") {
        return Ok(dirs_home()?.join(suffix));
    }
    Ok(path.to_path_buf())
}

fn dirs_home() -> Result<PathBuf> {
    std::env::var("HOME")
        .map(PathBuf::from)
        .context("HOME environment variable not set")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn apply_model_config_resets_the_probe_and_resolves_through_the_rule() {
        let home = std::env::temp_dir().join(format!("pixy-cfg-m4-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        let mut config = Config {
            base_url: "http://127.0.0.1:8080/v1".to_string(),
            model: "m".to_string(),
            thinking: ThinkingMode::Off,
            thinking_style: ThinkingStyle::None,
            vision: VisionMode::Auto,
            model_supports_images: true,
            vision_probe: Some(true),
            token_profile: TokenProfile::default(),
            workdir: home.clone(),
            home: home.clone(),
            initial_message: None,
            settings: Settings::default(),
            persona: Persona::default(),
            offline: false,
        };

        // Explicit On wins even without a probe; the stale probe is cleared.
        let on = ModelConfig::new_with_vision(
            "http://127.0.0.1:8080/v1",
            "vision-model",
            ThinkingMode::Off,
            VisionMode::On,
        );
        config.apply_model_config(&on).unwrap();
        assert!(config.model_supports_images);
        assert_eq!(config.vision_probe, None);

        // Auto with no probe resolves through the shared rule to unsupported.
        let auto = ModelConfig::new("http://127.0.0.1:8080/v1", "auto-model", ThinkingMode::Off);
        config.apply_model_config(&auto).unwrap();
        assert!(!config.model_supports_images);
        assert_eq!(config.vision_probe, None);

        let _ = std::fs::remove_dir_all(&home);
    }
}
