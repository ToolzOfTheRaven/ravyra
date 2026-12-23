//! Model configuration persisted as `models.yaml` in the ravyra home dir.
//!
//! This stores the local inference endpoint, the model selection and the
//! request-shape knobs. The harness talks to a local OpenAI-compatible server
//! only, so the URL policy is loopback-only, unconditionally.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use url::Url;

// M11: the token-estimation profile is persisted with the endpoint it belongs
// to. Only the enum travels through serde here; the weights themselves live in
// `crate::tokens`.
use crate::tokens::TokenProfile;

/// Name of the models config file inside the ravyra home dir.
pub const MODELS_FILE: &str = "models.yaml";

/// The model the harness assumes when nothing else is configured.
pub const DEFAULT_MODEL: &str = "qwen4-35b-a3b-ud-iq4_xs";

/// The endpoint the harness assumes when nothing else is configured: a local
/// OpenAI-compatible server on the default llama.cpp port.
pub const DEFAULT_BASE_URL: &str = "http://127.0.0.1:8080/v1";

/// Vision/image-input mode for multimodal models.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VisionMode {
    /// Probe model metadata from /models. When the server exposes no usable
    /// capability metadata, image input is treated as unsupported and the
    /// fallback is reported (see `resolve_image_support`).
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
///
/// Denying on an unknown probe is deliberate — attaching an image the server
/// would reject is worse than not offering vision at all. This function is
/// pure (no I/O): callers that ran a real probe report the unknown case via
/// `warn_if_vision_unknown`, because resolving before any probe ran (startup,
/// model switch) would otherwise fire a false "no capability metadata" alarm.
pub fn resolve_image_support(vision: VisionMode, probe: Option<bool>) -> bool {
    match vision {
        VisionMode::On => true,
        VisionMode::Off => false,
        VisionMode::Auto => probe.unwrap_or(false),
    }
}

/// Report the unknown-vision fallback exactly once per process — call this
/// only after a probe actually ran and found nothing, so the warning means
/// "the server really has no capability metadata", not "nothing probed yet".
/// Set `vision: on` in models.yaml to force image input.
pub fn warn_if_vision_unknown(vision: VisionMode, probe: Option<bool>) {
    if vision == VisionMode::Auto && probe.is_none() && warn_unknown_vision() {
        // m2: reported through the sink. In the TUI this fires while the first
        // frame is being drawn, so stderr would smudge the transcript.
        crate::notify::note(
            "ravyra: vision auto-detect found no capability metadata for this model — image input is off. Set `vision: on` in models.yaml to force it.",
        );
    }
}

/// Report the unknown-vision fallback exactly once per process: every call
/// site re-resolves this flag, and a warning per turn would be noise.
fn warn_unknown_vision() -> bool {
    static WARNED: AtomicBool = AtomicBool::new(false);
    !WARNED.swap(true, Ordering::Relaxed)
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

/// Request shape a backend expects for thinking/reasoning effort (M10).
///
/// The three shapes are mutually exclusive: a strict OpenAI-compatible server
/// rejects unknown parameters, so sending `reasoning_effort`, a nested
/// `reasoning` object and llama.cpp's `chat_template_kwargs` in one request is
/// the opposite of "compatible" — it fails on any server that validates its
/// body. One profile per backend, chosen explicitly, is the honest contract.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThinkingStyle {
    /// Do not send any reasoning field. The safe default: every server
    /// accepts it, including ones that reject unknown parameters.
    #[default]
    None,
    /// OpenAI-style flat `reasoning_effort` (OpenAI, vLLM, most gateways).
    OpenAi,
    /// Nested `reasoning: { effort }` (the newer OpenAI/Anthropic proxy shape).
    Nested,
    /// llama.cpp server's `chat_template_kwargs: { enable_thinking: true }`.
    ChatTemplate,
}

impl ThinkingStyle {
    pub fn label(self) -> &'static str {
        match self {
            ThinkingStyle::None => "none",
            ThinkingStyle::OpenAi => "openai",
            ThinkingStyle::Nested => "nested",
            ThinkingStyle::ChatTemplate => "chat_template",
        }
    }

    /// Parse a style from user input (case/separator insensitive).
    pub fn from_name(name: &str) -> Option<Self> {
        let key = name.trim().to_lowercase().replace(['-', ' '], "_");
        match key.as_str() {
            "none" | "off" | "0" | "false" | "" => Some(Self::None),
            "openai" | "open_ai" | "flat" | "reasoning_effort" => Some(Self::OpenAi),
            "nested" | "reasoning" | "object" => Some(Self::Nested),
            "chat_template" | "chattemplate" | "llamacpp" | "llama_cpp" | "llama.cpp" => {
                Some(Self::ChatTemplate)
            }
            _ => None,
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
    /// Request shape used for the thinking field (M10). Defaults to `None`,
    /// which sends no reasoning parameter at all — the only shape every
    /// OpenAI-compatible server accepts.
    #[serde(default)]
    pub thinking_style: ThinkingStyle,
    /// Which character-class weights estimate this endpoint's token count (M11).
    ///
    /// A property of the *server and model*, not of the harness: the fitted
    /// default is right for one tokenizer and wrong for every other. Defaults
    /// to `generic`, so existing `models.yaml` files load unchanged.
    #[serde(default)]
    pub token_profile: TokenProfile,
    /// Explicit API key for the endpoint, when the local server wants one.
    ///
    /// Stored in plaintext in `models.yaml`; prefer the environment instead.
    /// Saving a config that carries a key restricts the file to its owner.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
}

impl ModelConfig {
    /// Build a config with the default vision mode.
    ///
    /// Production paths build one from `models.yaml` or `new_with_vision`, so
    /// only tests reach this — kept as the obvious way to name a config.
    #[cfg_attr(not(test), allow(dead_code))]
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
            thinking_style: ThinkingStyle::None,
            token_profile: TokenProfile::default(),
            api_key: None,
        }
    }

    /// Attach an explicit API key (see the field docs: env is preferred).
    pub fn with_api_key(mut self, key: impl Into<String>) -> Self {
        self.api_key = Some(key.into());
        self
    }

    pub fn path(home: &Path) -> PathBuf {
        home.join(MODELS_FILE)
    }

    /// Load from `~/.ravyra/models.yaml`. Missing file returns `None`.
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
        Ok(Some(cfg.validated()?))
    }

    /// Save to `~/.ravyra/models.yaml`.
    pub fn save(&self, home: &Path) -> Result<()> {
        let cfg = self.validated()?;
        let path = Self::path(home);
        let text = serde_yaml::to_string(&cfg).context("serializing model config as YAML")?;
        std::fs::write(&path, text).with_context(|| format!("writing {}", path.display()))?;
        // A file holding an API key must not be world-readable. `models.yaml`
        // otherwise keeps whatever permissions it had, so a shared home dir can
        // still read the model selection.
        if cfg.api_key.is_some() {
            restrict_owner_only(&path);
        }
        Ok(())
    }

    /// Validate and normalize a config against the local-only URL policy.
    ///
    /// An empty `base_url` resolves to the default local endpoint instead of
    /// failing. Anything that is not loopback is refused: the harness serves
    /// local models only.
    pub fn validated(&self) -> Result<Self> {
        let base_url = if self.base_url.trim().is_empty() {
            DEFAULT_BASE_URL.to_string()
        } else {
            normalize_base_url(&self.base_url)
        };
        anyhow::ensure!(
            is_local_base_url(&base_url),
            "refusing non-local model base URL '{}'. The harness is local-only (http://127.0.0.1/..., http://localhost/..., http://[::1]/...).",
            base_url
        );
        let model = self.model.trim().to_string();
        anyhow::ensure!(!model.is_empty(), "model name must not be empty");
        Ok(Self {
            base_url,
            model,
            thinking: self.thinking,
            vision: self.vision,
            thinking_style: self.thinking_style,
            token_profile: self.token_profile,
            api_key: self.api_key.clone(),
        })
    }

    /// A short display string for the status/transcript.
    pub fn summary(&self) -> String {
        format!(
            "{} @ {} (thinking: {}, style: {}, vision: {}, tokens: {})",
            self.model,
            self.base_url,
            self.thinking.label(),
            self.thinking_style.label(),
            self.vision.label(),
            self.token_profile.label()
        )
    }
}

/// Normalize base URL by trimming whitespace and trailing slashes.
pub fn normalize_base_url(url: &str) -> String {
    url.trim().trim_end_matches('/').to_string()
}

/// Hosts that count as "local". Matched exactly against the parsed URL host,
/// never as a string prefix — see `is_local_base_url`.
const LOCAL_HOSTS: [&str; 4] = ["127.0.0.1", "localhost", "::1", "0.0.0.0"];

/// True for loopback endpoints: the harness supports local models only.
///
/// This parses the URL and compares the *host* against an exact allow-list.
/// A `starts_with` check is not sufficient: `http://127.0.0.1.evil.com/v1`
/// and the userinfo trick `http://127.0.0.1@evil.com/v1` both begin with an
/// allowed prefix but connect to a remote host (Review 1.1). URLs carrying
/// userinfo, a non-loopback host, or an unparseable form are rejected.
pub fn is_local_base_url(url: &str) -> bool {
    let parsed = match Url::parse(url.trim()) {
        Ok(parsed) => parsed,
        Err(_) => return false,
    };
    // Only HTTP(S) can reach an OpenAI-compatible server; anything else is a
    // misconfiguration (or a smuggling attempt), even if the host is loopback.
    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        return false;
    }
    // Userinfo (`user@host`) means the authority is whatever follows the `@`,
    // so credentials in a base URL are never acceptable here.
    if parsed.username() != "" || parsed.password().is_some() {
        return false;
    }
    match parsed.host_str() {
        // `host_str` keeps the brackets for IPv6 literals (`[::1]`), so strip
        // them before comparing against the bare allow-list form.
        Some(host) => {
            let host = host.strip_prefix('[').unwrap_or(host);
            let host = host.strip_suffix(']').unwrap_or(host);
            LOCAL_HOSTS.contains(&host)
        }
        None => false,
    }
}

/// Restrict a file to its owner (0600). Best-effort: on non-Unix platforms, or
/// when the call fails, the file keeps the permissions it already had.
#[cfg(unix)]
fn restrict_owner_only(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
}

#[cfg(not(unix))]
fn restrict_owner_only(_path: &Path) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validated_rejects_remote_endpoints() {
        let cfg = ModelConfig::new("https://example.com/v1", "m", ThinkingMode::Off);
        let err = cfg.validated().unwrap_err().to_string();
        assert!(err.contains("refusing non-local"));
    }

    /// Plaintext http to a remote host is refused: the harness is local-only.
    #[test]
    fn validated_refuses_plaintext_remote_http() {
        let cfg = ModelConfig::new("http://example.com", "m", ThinkingMode::Off);
        assert!(cfg.validated().is_err());
    }

    /// The userinfo trick must not smuggle a remote host past the check.
    #[test]
    fn validated_rejects_userinfo() {
        let cfg = ModelConfig::new("http://127.0.0.1:8080@evil.com", "m", ThinkingMode::Off);
        assert!(cfg.validated().is_err());
    }

    /// An empty base URL means "use the default local endpoint", not "error".
    #[test]
    fn an_empty_base_url_resolves_to_the_default_local_endpoint() {
        let cfg = ModelConfig::new("", "qwen-local", ThinkingMode::Off);
        let cfg = cfg.validated().unwrap();
        assert_eq!(cfg.base_url, DEFAULT_BASE_URL);
    }

    /// A `models.yaml` carrying a stale `provider:` key must still load —
    /// serde ignores unknown fields, so the local-only rewrite does not break
    /// configs written by older builds.
    #[test]
    fn a_stale_provider_key_is_ignored_at_load() {
        let dir = std::env::temp_dir().join(format!("ravyra-models-prov-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join(MODELS_FILE),
            "base_url: http://127.0.0.1:8080/v1\nmodel: qwen-local\nprovider: anthropic\n",
        )
        .unwrap();
        let loaded = ModelConfig::load(&dir).unwrap().expect("loads");
        assert_eq!(loaded.model, "qwen-local");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn local_host_allow_list_is_exact_not_a_prefix() {
        // Legitimate local endpoints.
        for url in [
            "http://127.0.0.1:8080/v1",
            "http://localhost:8080/v1",
            "http://[::1]:8080/v1",
            "http://0.0.0.0:8080/v1",
            "https://127.0.0.1:8443/v1",
            "https://localhost/v1",
        ] {
            assert!(is_local_base_url(url), "should be local: {url}");
        }
        // Hosts that merely *begin* with an allowed prefix are remote (Review 1.1).
        for url in [
            "http://127.0.0.1.evil.com/v1",
            "http://localhost.evil.com/v1",
            "http://[::1].evil.com/v1",
            "http://127.0.0.1x:8080/v1",
        ] {
            assert!(!is_local_base_url(url), "must not be local: {url}");
        }
        // The userinfo trick: the authority is the host after the `@`.
        for url in [
            "http://127.0.0.1@evil.com/v1",
            "http://localhost@evil.com/v1",
            "http://user:pass@127.0.0.1:8080/v1",
        ] {
            assert!(!is_local_base_url(url), "userinfo must be rejected: {url}");
        }
        // Garbage and unsupported schemes are not local.
        for url in ["", "not a url", "ftp://127.0.0.1/v1", "/v1"] {
            assert!(!is_local_base_url(url), "must not be local: {url}");
        }
    }

    #[test]
    fn validated_rejects_the_userinfo_bypass() {
        let cfg = ModelConfig::new("http://127.0.0.1@evil.com/v1", "m", ThinkingMode::Off);
        assert!(cfg.validated().is_err());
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
        let dir = std::env::temp_dir().join(format!("ravyra-models-miss-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        assert!(ModelConfig::load(&dir).unwrap().is_none());
    }

    #[test]
    fn roundtrip() {
        let dir = std::env::temp_dir().join(format!("ravyra-models-rt-{}", std::process::id()));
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

    /// M11: a `models.yaml` written before this field existed must still load —
    /// the default fills it in rather than rejecting the whole file.
    #[test]
    fn a_config_without_a_token_profile_loads_as_the_default() {
        let dir = std::env::temp_dir().join(format!("ravyra-models-tok-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join(MODELS_FILE),
            "base_url: http://127.0.0.1:8080/v1\nmodel: qwen-local\n",
        )
        .unwrap();
        let loaded = ModelConfig::load(&dir).unwrap().expect("loads");
        assert_eq!(loaded.token_profile, TokenProfile::Generic);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The profile round-trips through YAML, so a user's choice survives a restart.
    #[test]
    fn the_token_profile_round_trips_through_yaml() {
        let dir = std::env::temp_dir().join(format!("ravyra-models-tokrt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut cfg = ModelConfig::new("http://localhost:8080/v1", "qwen-local", ThinkingMode::Off);
        cfg.token_profile = TokenProfile::Conservative;
        cfg.save(&dir).unwrap();
        let loaded = ModelConfig::load(&dir).unwrap().unwrap();
        assert_eq!(loaded.token_profile, TokenProfile::Conservative);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// An unknown profile name is a user typo, not a silent fallback: rejecting
    /// it at load time is better than estimating with weights nobody chose.
    #[test]
    fn an_unknown_token_profile_name_is_rejected_at_load() {
        let dir = std::env::temp_dir().join(format!("ravyra-models-tokbad-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join(MODELS_FILE),
            "base_url: http://127.0.0.1:8080/v1\nmodel: qwen-local\ntoken_profile: vibes\n",
        )
        .unwrap();
        assert!(ModelConfig::load(&dir).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn thinking_effort_mapping() {
        assert_eq!(ThinkingMode::Off.reasoning_effort(), None);
        assert_eq!(ThinkingMode::Medium.reasoning_effort(), Some("medium"));
        assert_eq!(ThinkingMode::ExtraHigh.reasoning_effort(), Some("max"));
    }
}
