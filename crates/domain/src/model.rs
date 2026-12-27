//! Model and endpoint value objects, plus the loopback-only endpoint policy.
//!
//! The harness talks to a local OpenAI-compatible server and never to a hosted
//! API. Putting that policy in the domain (rather than in HTTP adapters) means
//! no caller — CLI, TUI, MCP, self-update — can accidentally point the model
//! transport at a remote host. The enums here are framework-free; adapters map
//! them to YAML and wire formats via their `label()` / `from_name()` pairs.

use alloc::string::{String, ToString};
use core::fmt;

use crate::error::DomainError;
use crate::tokens::TokenProfile;

/// Default model id used when nothing else is configured.
pub const DEFAULT_MODEL: &str = "qwen4-35b-a3b-ud-iq4_xs";
/// Default local inference endpoint.
pub const DEFAULT_BASE_URL: &str = "http://127.0.0.1:8080/v1";

/// Hosts that count as loopback. Compared exactly against the parsed host,
/// never as a string prefix.
const LOCAL_HOSTS: [&str; 4] = ["127.0.0.1", "localhost", "::1", "0.0.0.0"];

/// Normalize a base URL by trimming whitespace and trailing slashes.
pub fn normalize_base_url(url: &str) -> String {
    url.trim().trim_end_matches('/').to_string()
}

/// True for loopback endpoints: the harness supports local models only.
///
/// Parses the URL authority and compares the *host* against an exact allow-list.
/// A `starts_with` check is not sufficient: `http://127.0.0.1.evil.com/v1`,
/// `http://[::1].evil.com/v1` and the userinfo trick
/// `http://127.0.0.1@evil.com/v1` all begin with an allowed prefix but connect
/// to a remote host. URLs carrying userinfo, a non-HTTP(S) scheme or an
/// unparseable authority are rejected.
pub fn is_local_base_url(url: &str) -> bool {
    let Ok(host) = parse_local_host(url.trim()) else {
        return false;
    };
    LOCAL_HOSTS.contains(&host.as_str())
}

/// Extract the normalized host of an HTTP(S) URL with no userinfo.
fn parse_local_host(url: &str) -> Result<String, ()> {
    let (scheme, rest) = url.split_once("://").ok_or(())?;
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return Err(());
    }
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    if authority.is_empty() || authority.contains('@') || authority.contains(char::is_whitespace) {
        return Err(());
    }
    let host = if let Some(inside) = authority.strip_prefix('[') {
        // Bracketed IPv6 literal, optionally followed by `:port`.
        let end = inside.find(']').ok_or(())?;
        let tail = &inside[end + 1..];
        if !tail.is_empty() && !tail.starts_with(':') {
            return Err(());
        }
        &inside[..end]
    } else {
        match authority.rsplit_once(':') {
            Some((host, port)) => {
                if port.is_empty() || !port.bytes().all(|byte| byte.is_ascii_digit()) {
                    return Err(());
                }
                host
            }
            None => authority,
        }
    };
    if host.is_empty() {
        return Err(());
    }
    Ok(host.to_ascii_lowercase())
}

/// Vision/image-input mode for multimodal models.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum VisionMode {
    /// Probe model metadata; unknown falls back to unsupported.
    #[default]
    Auto,
    /// Treat the model as image-capable.
    On,
    /// Treat the model as text-only.
    Off,
}

impl VisionMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::On => "on",
            Self::Off => "off",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "auto" | "detect" => Some(Self::Auto),
            "on" | "true" | "yes" | "1" => Some(Self::On),
            "off" | "false" | "no" | "0" => Some(Self::Off),
            _ => None,
        }
    }

    /// Resolve effective image support from the explicit setting and an
    /// optional probe result. Explicit On/Off always wins; Auto trusts the
    /// probe and denies on an unknown result (rejecting an image the server
    /// would reject is worse than not offering vision).
    pub fn supports_images(self, probe: Option<bool>) -> bool {
        match self {
            Self::On => true,
            Self::Off => false,
            Self::Auto => probe.unwrap_or(false),
        }
    }
}

/// Thinking/reasoning effort for models that support it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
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
            Self::Off => "off",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::ExtraHigh => "extra high",
        }
    }

    /// Case/separator-insensitive parse, including the common `hight` typo.
    pub fn from_name(name: &str) -> Option<Self> {
        let key = name.trim().to_ascii_lowercase().replace(['-', ' '], "_");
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
            Self::Off => None,
            Self::Low => Some("low"),
            Self::Medium => Some("medium"),
            Self::High => Some("high"),
            Self::ExtraHigh => Some("max"),
        }
    }
}

/// Request shape a backend expects for thinking/reasoning effort.
///
/// The shapes are mutually exclusive: strict OpenAI-compatible servers reject
/// unknown body keys, so exactly one shape goes out per request.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ThinkingStyle {
    /// Send no reasoning field (the safe default).
    #[default]
    None,
    /// Flat `reasoning_effort`.
    OpenAi,
    /// Nested `reasoning: { effort }`.
    Nested,
    /// llama.cpp `chat_template_kwargs: { enable_thinking: true }`.
    ChatTemplate,
}

impl ThinkingStyle {
    pub fn label(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::OpenAi => "openai",
            Self::Nested => "nested",
            Self::ChatTemplate => "chat_template",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        match name
            .trim()
            .to_ascii_lowercase()
            .replace(['-', ' '], "_")
            .as_str()
        {
            "none" | "off" => Some(Self::None),
            "openai" | "flat" => Some(Self::OpenAi),
            "nested" | "reasoning" => Some(Self::Nested),
            "chat_template" | "chattemplate" | "llamacpp" => Some(Self::ChatTemplate),
            _ => None,
        }
    }
}

/// An immutable, validated description of the local model endpoint.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelSpec {
    /// Normalized loopback base URL.
    pub base_url: String,
    /// Non-empty model identifier.
    pub model: String,
    pub thinking: ThinkingMode,
    pub thinking_style: ThinkingStyle,
    pub vision: VisionMode,
    pub token_profile: TokenProfile,
    /// Optional bearer token; never part of `Display` or summaries.
    api_key: Option<String>,
}

impl ModelSpec {
    /// Validate the endpoint and model id, returning a domain error otherwise.
    pub fn new(
        base_url: impl Into<String>,
        model: impl Into<String>,
        thinking: ThinkingMode,
        thinking_style: ThinkingStyle,
        vision: VisionMode,
        token_profile: TokenProfile,
        api_key: Option<String>,
    ) -> Result<Self, DomainError> {
        let base_url = normalize_base_url(&base_url.into());
        if !is_local_base_url(&base_url) {
            return Err(DomainError::NonLocalEndpoint {
                url: base_url,
                allowed: "http://127.0.0.1/..., http://localhost/..., http://[::1]/...",
            });
        }
        let model = model.into().trim().to_string();
        if model.is_empty() {
            return Err(DomainError::EmptyField { field: "model" });
        }
        Ok(Self {
            base_url,
            model,
            thinking,
            thinking_style,
            vision,
            token_profile,
            api_key,
        })
    }

    /// The optional bearer token, kept private so it cannot be printed by
    /// accident in a `Debug` or `Display` context.
    pub fn api_key(&self) -> Option<&str> {
        self.api_key.as_deref()
    }

    /// Short display string for the status bar; deliberately excludes the key.
    pub fn summary(&self) -> String {
        alloc::format!(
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

impl fmt::Display for ModelSpec {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.summary())
    }
}

/// Catalog entry reported by a local `/models` probe.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelInfo {
    pub id: String,
    pub context_window: Option<usize>,
}

/// A resolved context window: the effective token budget for one session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ContextWindow(usize);

impl ContextWindow {
    /// Conservative fallback when neither env nor server reports a window.
    pub const FALLBACK: usize = 32_768;

    /// Resolve from an env override, a server-reported window, and the fallback.
    /// Non-positive and unparseable overrides are ignored.
    pub fn resolve(override_raw: Option<&str>, server_reported: Option<usize>) -> Self {
        let from_env = override_raw
            .and_then(|raw| raw.trim().parse::<usize>().ok())
            .filter(|value| *value > 0);
        Self(
            from_env
                .or_else(|| server_reported.filter(|value| *value > 0))
                .unwrap_or(Self::FALLBACK),
        )
    }

    pub fn tokens(self) -> usize {
        self.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loopback_hosts_are_allowed() {
        for url in [
            "http://127.0.0.1:8080/v1",
            "https://localhost/v1",
            "http://[::1]:8080/v1",
            "http://0.0.0.0/v1",
            "HTTP://LOCALHOST:8080/v1/",
        ] {
            assert!(is_local_base_url(url), "should be local: {url}");
        }
    }

    #[test]
    fn prefix_spoofs_userinfo_and_foreign_schemes_are_rejected() {
        for url in [
            "https://example.com/v1",
            "http://example.com",
            "http://127.0.0.1.evil.com/v1",
            "http://localhost.evil.com/v1",
            "http://[::1].evil.com/v1",
            "http://127.0.0.1x:8080/v1",
            "http://127.0.0.1@evil.com/v1",
            "http://localhost@evil.com/v1",
            "http://user:pass@127.0.0.1:8080/v1",
            "ftp://127.0.0.1/v1",
            "",
            "not a url",
            "/v1",
        ] {
            assert!(!is_local_base_url(url), "must not be local: {url}");
        }
    }

    #[test]
    fn model_spec_validates_endpoint_and_model() {
        let spec = ModelSpec::new(
            " http://localhost:8080/v1/ ",
            " qwen-local ",
            ThinkingMode::High,
            ThinkingStyle::OpenAi,
            VisionMode::Auto,
            TokenProfile::Generic,
            Some("secret".into()),
        )
        .unwrap();
        assert_eq!(spec.base_url, "http://localhost:8080/v1");
        assert_eq!(spec.model, "qwen-local");
        assert_eq!(spec.api_key(), Some("secret"));
        assert!(!spec.summary().contains("secret"));
        assert!(
            ModelSpec::new(
                "http://127.0.0.1@evil.com/v1",
                "m",
                ThinkingMode::Off,
                ThinkingStyle::None,
                VisionMode::Off,
                TokenProfile::Generic,
                None,
            )
            .is_err()
        );
    }

    #[test]
    fn thinking_name_tolerates_common_typos() {
        assert_eq!(ThinkingMode::from_name("hight"), Some(ThinkingMode::High));
        assert_eq!(
            ThinkingMode::from_name("extra hight"),
            Some(ThinkingMode::ExtraHigh)
        );
        assert_eq!(
            ThinkingMode::from_name("max"),
            Some(ThinkingMode::ExtraHigh)
        );
        assert_eq!(
            ThinkingStyle::from_name("chat_template"),
            Some(ThinkingStyle::ChatTemplate)
        );
    }

    #[test]
    fn vision_resolution_denies_on_unknown_probe() {
        assert!(VisionMode::On.supports_images(Some(false)));
        assert!(!VisionMode::Off.supports_images(Some(true)));
        assert!(VisionMode::Auto.supports_images(Some(true)));
        assert!(!VisionMode::Auto.supports_images(None));
    }

    #[test]
    fn context_window_prefers_env_then_server_then_fallback() {
        assert_eq!(
            ContextWindow::resolve(Some("65536"), Some(131_072)).tokens(),
            65536
        );
        assert_eq!(
            ContextWindow::resolve(Some("-1"), Some(131_072)).tokens(),
            131_072
        );
        assert_eq!(
            ContextWindow::resolve(Some("0"), Some(0)).tokens(),
            ContextWindow::FALLBACK
        );
    }
}
