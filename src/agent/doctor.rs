//! The `/doctor` command: one report answering "why can't I talk to my model?"
//!
//! A turn needs three independent things to be true — the endpoint answers, the
//! credential is valid, and for a CLI-backed provider the vendor binary is
//! installed. A failed turn names exactly one of them and leaves the other two to
//! be guessed at, which is how "my server is down" gets debugged as a bad API key
//! for twenty minutes. This gathers all three at once, plus what scoville's
//! `local` probes find on the well-known backend ports.
//!
//! The formatting lives here rather than inline in the worker because it is the
//! part worth testing: the gathering is four `await`s, the report is the
//! judgement.

use scoville::providers::LocalHealth;

/// The configured endpoint's verdict, from the same `GET /models` the `/model`
/// command uses.
///
/// An empty list is reported separately from a populated one: a server that
/// answers with nothing is up but misconfigured, which is a different fix from
/// "not running" and from "wrong key".
pub(super) fn format_endpoint(result: &anyhow::Result<Vec<String>>) -> String {
    match result {
        Ok(models) if models.is_empty() => "endpoint: reachable, but listed no models".to_string(),
        Ok(models) => format!("endpoint: reachable — {} model(s) listed", models.len()),
        Err(error) => format!("endpoint: unreachable — {error}"),
    }
}

/// One line per running local backend, plus a count of the silent ones.
///
/// The healthy ones are spelled out and the rest collapsed: five lines of
/// "not running" would bury the one server that *is* up, and "nothing is running"
/// is itself a useful answer that still needs to be stated plainly.
pub(super) fn format_local_backends(results: &[LocalHealth]) -> String {
    let healthy: Vec<&LocalHealth> = results.iter().filter(|health| health.healthy).collect();
    if healthy.is_empty() {
        return "local backends: none running on their default ports".to_string();
    }
    let mut out = format!("local backends: {} running", healthy.len());
    for health in &healthy {
        out.push_str(&format!(
            "\n  {} — {}",
            health.backend.display_name(),
            health.base_url
        ));
    }
    let quiet = results.len() - healthy.len();
    if quiet > 0 {
        out.push_str(&format!("\n  {quiet} other backend(s) not running"));
    }
    out
}

/// The vendor CLI line.
///
/// A missing CLI is only worth reporting for the providers that shell out to one;
/// the caller decides that, because "copilot cli: not found" means nothing to
/// someone pointed at Ollama.
pub(super) fn format_copilot_cli(status: &scoville::providers::CopilotCliStatus) -> String {
    if !status.available {
        return "copilot cli: not found on PATH".to_string();
    }
    let version = status.version.as_deref().unwrap_or("version unknown");
    let path = status
        .path
        .as_ref()
        .map(|path| path.display().to_string())
        .unwrap_or_else(|| "?".to_string());
    format!("copilot cli: {version} at {path}")
}

/// The report's header: what is configured, so every verdict below has a subject.
pub(super) fn format_header(provider: &str, model: &str, base_url: &str) -> String {
    format!("doctor: provider={provider} model={model} base={base_url}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn health(backend: scoville::providers::LocalBackend, healthy: bool) -> LocalHealth {
        LocalHealth {
            backend,
            base_url: backend.default_base_url(),
            health_url: backend.default_base_url(),
            reachable: healthy,
            healthy,
            status_code: if healthy { Some(200) } else { None },
            message: if healthy {
                "healthy".to_string()
            } else {
                "refused".to_string()
            },
        }
    }

    #[test]
    fn a_populated_endpoint_reads_as_reachable_with_a_count() {
        let out = format_endpoint(&Ok(vec!["a".to_string(), "b".to_string()]));
        assert!(out.starts_with("endpoint: reachable"), "{out}");
        assert!(out.contains("2 model(s)"), "{out}");
    }

    #[test]
    fn an_empty_model_list_is_its_own_verdict_not_a_success() {
        // Up but misconfigured: a different fix from "down" or "wrong key".
        let out = format_endpoint(&Ok(Vec::new()));
        assert!(out.contains("listed no models"), "{out}");
        assert!(!out.contains("reachable —"), "{out}");
    }

    #[test]
    fn a_failed_endpoint_report_carries_the_real_error() {
        let out = format_endpoint(&Err(anyhow::anyhow!("connection refused")));
        assert!(out.contains("unreachable"), "{out}");
        assert!(out.contains("connection refused"), "{out}");
    }

    #[test]
    fn every_local_backend_down_says_so_once_instead_of_five_times() {
        let all = [
            scoville::providers::LocalBackend::LlamaCpp,
            scoville::providers::LocalBackend::Strata,
            scoville::providers::LocalBackend::Ollama,
            scoville::providers::LocalBackend::LmStudio,
            scoville::providers::LocalBackend::Vllm,
        ];
        let results: Vec<LocalHealth> = all.iter().map(|b| health(*b, false)).collect();
        let out = format_local_backends(&results);
        assert_eq!(out, "local backends: none running on their default ports");
    }

    #[test]
    fn the_running_backend_is_spelled_out_and_the_rest_collapsed() {
        use scoville::providers::LocalBackend;
        let results = vec![
            health(LocalBackend::LlamaCpp, false),
            health(LocalBackend::Ollama, true),
            health(LocalBackend::Vllm, false),
            health(LocalBackend::Strata, false),
            health(LocalBackend::LmStudio, false),
        ];
        let out = format_local_backends(&results);
        assert!(out.contains("1 running"), "{out}");
        // The useful line: which server, and where.
        assert!(out.contains("Ollama"), "{out}");
        assert!(out.contains(":11434"), "{out}");
        // The noise, collapsed rather than five separate lines.
        assert!(out.contains("4 other backend(s) not running"), "{out}");
        assert!(!out.contains("llama.cpp —"), "{out}");
    }

    #[test]
    fn an_all_healthy_sweep_reports_no_silent_count() {
        use scoville::providers::LocalBackend;
        let results = vec![health(LocalBackend::Ollama, true)];
        let out = format_local_backends(&results);
        assert!(!out.contains("other backend"), "{out}");
    }

    #[test]
    fn a_missing_copilot_cli_is_reported_as_missing() {
        let status = scoville::providers::CopilotCliStatus {
            available: false,
            path: None,
            version: None,
        };
        assert_eq!(
            format_copilot_cli(&status),
            "copilot cli: not found on PATH"
        );
    }

    #[test]
    fn a_found_copilot_cli_reports_version_and_path() {
        let status = scoville::providers::CopilotCliStatus {
            available: true,
            path: Some(std::path::PathBuf::from("/usr/bin/copilot")),
            version: Some("copilot 1.2.3".to_string()),
        };
        let out = format_copilot_cli(&status);
        assert!(out.contains("copilot 1.2.3"), "{out}");
        assert!(out.contains("/usr/bin/copilot"), "{out}");
    }

    #[test]
    fn a_cli_without_a_version_still_reports_its_path() {
        // `--version` can fail on a working install; the binary is still there.
        let status = scoville::providers::CopilotCliStatus {
            available: true,
            path: Some(std::path::PathBuf::from("/usr/bin/copilot")),
            version: None,
        };
        let out = format_copilot_cli(&status);
        assert!(out.contains("version unknown"), "{out}");
        assert!(out.contains("/usr/bin/copilot"), "{out}");
    }

    #[test]
    fn the_header_names_the_subject_of_every_verdict() {
        let out = format_header(
            "openai_compatible",
            "qwen2.5-coder",
            "http://127.0.0.1:8080/v1",
        );
        assert!(out.contains("openai_compatible"), "{out}");
        assert!(out.contains("qwen2.5-coder"), "{out}");
        assert!(out.contains("http://127.0.0.1:8080/v1"), "{out}");
    }
}
