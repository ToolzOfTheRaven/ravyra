//! Adapter bridge between JSON/YAML wire formats and the pure domain rules.
//!
//! The token estimation and live calibration rules live in
//! [`ravyra_domain::tokens`] (`#![no_std]`, zero JSON dependency). This module
//! owns the two wire-format concerns that cannot live in the domain: parsing
//! `usage` JSON from OpenAI-compatible servers, and (de)serializing
//! [`TokenProfile`] for `models.yaml` / `Config`.

pub use ravyra_domain::tokens::*;

use serde::{Deserialize, Deserializer, Serializer};

/// Pull a prompt-token count out of a server-reported `usage` object.
///
/// The field name differs across the OpenAI-compatible ecosystem, so every
/// spelling seen in the wild is tried. A key that is present but unusable
/// (zero, non-numeric, out of range) is not an answer: the search continues
/// to the next spelling instead of returning `None`, because a server that
/// zeroes one field while filling another still reports a real count.
/// Returns `None` only when no spelling carries a usable count — the normal
/// case for a server that does not report usage, and the caller keeps the
/// plain heuristic.
pub fn parse_prompt_tokens(usage: &serde_json::Value) -> Option<usize> {
    for key in [
        "prompt_tokens",
        "input_tokens",
        "prompt_eval_count",
        "prompt_eval_length",
        "input_token_count",
    ] {
        if let Some(count) = usage
            .get(key)
            .and_then(serde_json::Value::as_u64)
            .and_then(|count| usize::try_from(count).ok())
            .filter(|count| *count > 0)
        {
            return Some(count);
        }
    }
    None
}

/// Serde bridge for `token_profile` fields in YAML config structs.
///
/// Keeping serde in the adapter means the domain value object needs no
/// serialization dependency at all. Unknown names are rejected at load time
/// rather than silently defaulting, matching the old derived-enum behaviour.
pub mod serde_profile {
    use super::*;

    pub fn serialize<S: Serializer>(
        profile: &TokenProfile,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(profile.label())
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<TokenProfile, D::Error> {
        let name = String::deserialize(deserializer)?;
        TokenProfile::from_name(&name)
            .ok_or_else(|| serde::de::Error::custom(format!("unknown token profile `{name}`")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn every_spelling_of_prompt_tokens_is_recognised() {
        for key in [
            "prompt_tokens",
            "input_tokens",
            "prompt_eval_count",
            "prompt_eval_length",
            "input_token_count",
        ] {
            assert_eq!(
                parse_prompt_tokens(&json!({key: 4_096})),
                Some(4_096),
                "{key}"
            );
        }
    }

    /// A server that does not report usage is the normal case, not an error: it
    /// yields `None` and the caller keeps the plain heuristic.
    #[test]
    fn a_missing_or_zero_usage_count_is_not_a_number() {
        assert_eq!(parse_prompt_tokens(&json!({"completion_tokens": 12})), None);
        assert_eq!(parse_prompt_tokens(&json!({"prompt_tokens": 0})), None);
        assert_eq!(parse_prompt_tokens(&json!({"prompt_tokens": "lots"})), None);
        assert_eq!(parse_prompt_tokens(&json!({})), None);
    }

    /// A float count is not a token count — reject it instead of truncating.
    #[test]
    fn a_non_integer_usage_count_is_rejected() {
        assert_eq!(parse_prompt_tokens(&json!({"prompt_tokens": 12.7})), None);
    }

    /// A zeroed first spelling must not blind the later ones: some servers
    /// emit `prompt_tokens: 0` next to their real count under another name.
    /// The old code returned `None` here without trying the remaining keys.
    #[test]
    fn an_unusable_count_does_not_stop_the_search_for_the_next_spelling() {
        assert_eq!(
            parse_prompt_tokens(&json!({"prompt_tokens": 0, "prompt_eval_count": 512})),
            Some(512)
        );
        assert_eq!(
            parse_prompt_tokens(&json!({"prompt_tokens": "lots", "input_token_count": 7})),
            Some(7)
        );
        // And when every spelling is unusable, the honest answer is still None.
        assert_eq!(
            parse_prompt_tokens(&json!({"prompt_tokens": 0, "input_tokens": 0})),
            None
        );
    }
}
