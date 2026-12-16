use anyhow::{Context, Result};
use std::path::PathBuf;

use crate::models::{self, ModelConfig, ThinkingMode, VisionMode};
use crate::settings::Settings;

/// Runtime configuration for the harness, resolved from CLI/env.
#[derive(Clone, Debug)]
pub struct Config {
    pub base_url: String,
    pub model: String,
    pub thinking: ThinkingMode,
    pub vision: VisionMode,
    /// Resolved capability for the current model (after startup probe/mode).
    pub model_supports_images: bool,
    pub workdir: PathBuf,
    pub home: PathBuf,
    pub initial_message: Option<String>,
    /// Durable user profile referenced in the system prompt (settings.yaml).
    pub settings: Settings,
}

impl Config {
    pub fn from_cli(cli: super::Cli) -> Result<Self> {
        let home = expand_tilde(&cli.home).context("resolving home directory")?;
        std::fs::create_dir_all(&home).context("creating pixy home directory")?;
        let workdir = std::fs::canonicalize(&cli.workdir).context("resolving workdir")?;
        let settings = Settings::load(&home).context("loading user settings")?;

        let default_base = "http://127.0.0.1:8080/v1";
        let default_model = "qwen4-35b-a3b-ud-iq4_xs";
        let mut base_url = cli.base_url.clone();
        let mut model = cli.model.clone();
        let mut thinking = ThinkingMode::Off;
        let mut vision = VisionMode::Auto;

        if let Some(saved) = ModelConfig::load(&home).context("loading model config")? {
            if cli.base_url == default_base && std::env::var("PIXY_BASE_URL").is_err() {
                base_url = saved.base_url;
            }
            if cli.model == default_model && std::env::var("PIXY_MODEL").is_err() {
                model = saved.model;
            }
            thinking = saved.thinking;
            vision = saved.vision;
        }

        Ok(Config {
            base_url: models::normalize_base_url(&base_url),
            model,
            thinking,
            vision,
            // Conservative default until startup probe runs (TUI probes /models).
            model_supports_images: matches!(vision, VisionMode::On),
            workdir,
            home,
            initial_message: cli.message,
            settings,
        })
    }

    /// Apply a new model configuration at runtime and persist it.
    pub fn apply_model_config(&mut self, cfg: &ModelConfig) -> Result<()> {
        cfg.save(&self.home)?;
        self.base_url = models::normalize_base_url(&cfg.base_url);
        self.model = cfg.model.trim().to_string();
        self.thinking = cfg.thinking;
        self.vision = cfg.vision;
        self.model_supports_images = matches!(self.vision, models::VisionMode::On);
        Ok(())
    }

    /// Snapshot the current model configuration.
    pub fn model_config(&self) -> ModelConfig {
        ModelConfig::new_with_vision(
            self.base_url.clone(),
            self.model.clone(),
            self.thinking,
            self.vision,
        )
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
