use anyhow::{Context, Result};
use std::path::PathBuf;

use crate::models::{self, ModelConfig, ThinkingMode, ThinkingStyle, VisionMode};
use crate::persona::Persona;
use crate::settings::Settings;
use crate::skills::SkillSet;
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
    /// Explicit API key for the endpoint (`None` = let scoville read the
    /// environment).
    pub api_key: Option<String>,
    pub workdir: PathBuf,
    pub home: PathBuf,
    pub initial_message: Option<String>,
    /// Appearance config, persisted in settings.yaml (theme only).
    pub settings: Settings,
    /// Durable personas referenced in the system prompt (persona.yaml).
    pub persona: Persona,
    /// Explicit offline override (`--no-internet` / `RAVYRA_OFFLINE`): skip the
    /// reachability probe and the Tor bootstrap entirely.
    pub offline: bool,
    /// Global agent skills discovered from `~/.ravyra/skills` at startup
    /// (see [`crate::skills`]); rendered into the system message as a catalog
    /// of name + description + path.
    pub skills: SkillSet,
}

/// m3: whether an endpoint argument came from the user or from clap's default.
///
/// Comparing a parsed value against the built-in default cannot tell those two
/// apart, so a user who explicitly passes the default endpoint would silently
/// receive the saved `models.yaml` value instead. clap records the origin, so
/// ask clap. This also folds away the manual `RAVYRA_BASE_URL`/`RAVYRA_MODEL`
/// probes: an env var already arrives as clap's `EnvVariable` source.
#[derive(Clone, Copy, Debug, Default)]
pub struct ArgSources {
    pub base_url_explicit: bool,
    pub model_explicit: bool,
}

impl ArgSources {
    pub fn from_matches(matches: &clap::ArgMatches) -> Self {
        let explicit = |id: &str| {
            matches
                .value_source(id)
                .is_some_and(|source| source != clap::parser::ValueSource::DefaultValue)
        };
        Self {
            base_url_explicit: explicit("base_url"),
            model_explicit: explicit("model"),
        }
    }
}

/// Resolve the endpoint against the saved `models.yaml`.
///
/// A saved value only wins for arguments the user did not supply, so an
/// explicit `--base-url` that happens to equal the built-in default is still
/// respected rather than overwritten.
fn resolve_endpoint(
    saved: Option<&ModelConfig>,
    cli_base_url: Option<&str>,
    cli_model: &str,
    sources: ArgSources,
) -> (String, String) {
    let base_url = match cli_base_url {
        Some(url) => url.to_string(),
        None => match saved {
            Some(saved) if !sources.base_url_explicit => saved.base_url.clone(),
            _ => models::DEFAULT_BASE_URL.to_string(),
        },
    };

    let mut model = cli_model.to_string();
    if let Some(saved) = saved {
        if !sources.model_explicit {
            model = saved.model.clone();
        }
    }
    (base_url, model)
}

impl Config {
    pub fn from_cli(cli: super::Cli, sources: ArgSources) -> Result<Self> {
        let home = expand_tilde(&cli.home).context("resolving home directory")?;
        std::fs::create_dir_all(&home).context("creating ravyra home directory")?;
        let workdir = std::fs::canonicalize(&cli.workdir).context("resolving workdir")?;
        let settings = Settings::load(&home).context("loading settings")?;
        let persona = Persona::load(&home).context("loading personas")?;

        let saved = ModelConfig::load(&home)
            .context("loading model config")?
            .map(|saved| {
                saved
                    .validated()
                    .context("invalid saved models.yaml; refusing this endpoint")
            })
            .transpose()?;
        let (base_url, model) =
            resolve_endpoint(saved.as_ref(), cli.base_url.as_deref(), &cli.model, sources);
        let mut thinking = ThinkingMode::Off;
        let mut thinking_style = ThinkingStyle::None;
        let mut vision = VisionMode::Auto;
        let mut token_profile = TokenProfile::default();

        if let Some(saved) = saved.as_ref() {
            thinking = saved.thinking;
            vision = saved.vision;
            thinking_style = saved.thinking_style;
            token_profile = saved.token_profile;
        }

        // An explicit key wins; otherwise scoville reads the environment.
        let api_key = cli
            .api_key
            .clone()
            .or_else(|| saved.as_ref().and_then(|s| s.api_key.clone()));
        let mut model_config = ModelConfig::new_with_vision(base_url, model, thinking, vision)
            .validated()
            .context("invalid model configuration")?;
        if let Some(key) = api_key {
            model_config = model_config.with_api_key(key);
        }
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
            api_key: model_config.api_key.clone(),
            workdir,
            home,
            initial_message: cli.message,
            settings,
            persona,
            offline: cli.no_internet,
            // Discovered in `agent::run` once the home dir is final; tests and
            // direct `Config` builders keep the empty set.
            skills: SkillSet::default(),
        })
    }

    /// Apply a new model configuration at runtime and persist it.
    pub fn apply_model_config(&mut self, cfg: &ModelConfig) -> Result<()> {
        let cfg = cfg.validated()?;
        cfg.save(&self.home)?;
        self.base_url = cfg.base_url;
        self.model = cfg.model;
        self.thinking = cfg.thinking;
        self.vision = cfg.vision;
        self.thinking_style = cfg.thinking_style;
        self.token_profile = cfg.token_profile;
        self.api_key = cfg.api_key.clone();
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
            api_key: self.api_key.clone(),
            ..ModelConfig::new_with_vision(
                self.base_url.clone(),
                self.model.clone(),
                self.thinking,
                self.vision,
            )
        }
    }
}

pub(crate) fn expand_tilde(path: &std::path::Path) -> Result<PathBuf> {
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
    use crate::Cli;
    use clap::{CommandFactory, FromArgMatches};

    #[test]
    fn apply_model_config_resets_the_probe_and_resolves_through_the_rule() {
        let home = std::env::temp_dir().join(format!("ravyra-cfg-m4-{}", std::process::id()));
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
            api_key: None,
            workdir: home.clone(),
            home: home.clone(),
            initial_message: None,
            settings: Settings::default(),
            persona: Persona::default(),
            offline: false,
            skills: SkillSet::default(),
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

    /// m3: an endpoint passed explicitly beats the saved `models.yaml` even
    /// when it is byte-identical to the built-in default, while omitting the
    /// flags still lets the saved config win.
    #[test]
    fn explicit_default_cli_value_overrides_models_yaml() {
        // The env vars would otherwise be read as an explicit source.
        for var in ["RAVYRA_BASE_URL", "RAVYRA_MODEL"] {
            std::env::remove_var(var);
        }
        let root = std::env::temp_dir().join(format!("ravyra-cfg-m3-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let home = root.join("home");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(
            home.join("models.yaml"),
            "base_url: http://127.0.0.1:9999/v1\nmodel: saved-model\n",
        )
        .unwrap();

        // `--home` points at the fixture, so a stray real `~/.ravyra/models.yaml`
        // cannot be what the assertions read.
        let resolve = |argv: &[&str]| -> Config {
            let mut full: Vec<&str> = vec!["ravyra", "--home", home.to_str().unwrap()];
            full.extend_from_slice(argv);
            let matches = Cli::command().try_get_matches_from(full).unwrap();
            let cli = Cli::from_arg_matches(&matches).unwrap();
            Config::from_cli(cli, ArgSources::from_matches(&matches)).unwrap()
        };

        // No flags: the saved endpoint wins.
        let config = resolve(&[]);
        assert_eq!(config.base_url, "http://127.0.0.1:9999/v1");
        assert_eq!(config.model, "saved-model");

        // The same values passed explicitly: the CLI wins, even though they are
        // identical to the defaults clap would have filled in.
        let config = resolve(&[
            "--base-url",
            "http://127.0.0.1:8080/v1",
            "--model",
            "qwen4-35b-a3b-ud-iq4_xs",
        ]);
        assert_eq!(config.base_url, "http://127.0.0.1:8080/v1");
        assert_eq!(config.model, "qwen4-35b-a3b-ud-iq4_xs");

        let _ = std::fs::remove_dir_all(&root);
    }
}
