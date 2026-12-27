//! The `/doctor` command: one report answering "why can't I talk to my model?"
//!
//! A turn needs two independent things to be true — the endpoint answers, and
//! the configured endpoint is the one you think it is. A failed turn names only
//! one of them and leaves the rest to be guessed at, which is how "my server is
//! down" gets debugged as a bad URL for twenty minutes. This gathers both at
//! once, plus what scoville's `local` probes find on the well-known backend
//! ports.
//!
//! The formatting lives here rather than inline in the worker because it is the
//! part worth testing: the gathering is two `await`s, the report is the
//! judgement.

use scoville::providers::{LocalBackend, LocalProfile};
use scoville::types::ModelInfo;

/// The configured endpoint's verdict, from the same `GET /models` the `/model`
/// command uses.
///
/// An empty list is reported separately from a populated one: a server that
/// answers with nothing is up but misconfigured, which is a different fix from
/// "not running" and from "wrong key".
pub(super) fn format_endpoint(result: &anyhow::Result<Vec<ModelInfo>>) -> String {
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
/// is itself a useful answer that still needs to be stated plainly. The probe
/// filtering is scoville's (`discover_local_ready`), so this receives only the
/// ready profiles.
pub(super) fn format_local_backends(ready: &[LocalProfile]) -> String {
    if ready.is_empty() {
        return "local backends: none running on their default ports".to_string();
    }
    let mut out = format!("local backends: {} running", ready.len());
    for profile in ready {
        out.push_str(&format!(
            "\n  {} — {}",
            profile.backend.display_name(),
            profile.base_url
        ));
    }
    // Counted against the full backend list, not against the probes that
    // returned: a backend whose probe never completed is still "not running"
    // as far as this report is concerned.
    let quiet = LocalBackend::all().len().saturating_sub(ready.len());
    if quiet > 0 {
        out.push_str(&format!("\n  {quiet} other backend(s) not running"));
    }
    out
}

/// The report's header: what is configured, so every verdict below has a subject.
pub(super) fn format_header(model: &str, base_url: &str) -> String {
    format!("doctor: model={model} base={base_url}")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A catalog entry as the endpoint lists it — the verdict only counts them.
    fn listed_model(id: &str) -> ModelInfo {
        ModelInfo::from_list_entry(serde_json::json!({"id": id})).expect("entry with an id")
    }

    #[test]
    fn a_populated_endpoint_reads_as_reachable_with_a_count() {
        let out = format_endpoint(&Ok(vec![listed_model("a"), listed_model("b")]));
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
        // The probe returns ready profiles only, so an all-down sweep arrives
        // as an empty list.
        let out = format_local_backends(&[]);
        assert_eq!(out, "local backends: none running on their default ports");
    }

    #[test]
    fn the_running_backend_is_spelled_out_and_the_rest_collapsed() {
        let out = format_local_backends(&[LocalProfile::new(LocalBackend::Ollama)]);
        assert!(out.contains("1 running"), "{out}");
        // The useful line: which server, and where.
        assert!(out.contains("Ollama"), "{out}");
        assert!(out.contains(":11434"), "{out}");
        // The noise, collapsed rather than five separate lines. The quiet count
        // is against the full backend list: five probed, one ready.
        assert!(out.contains("4 other backend(s) not running"), "{out}");
        assert!(!out.contains("llama.cpp —"), "{out}");
    }

    #[test]
    fn an_all_healthy_sweep_reports_no_silent_count() {
        let all_up: Vec<LocalProfile> = LocalBackend::all()
            .iter()
            .map(|backend| LocalProfile::new(*backend))
            .collect();
        let out = format_local_backends(&all_up);
        assert!(out.contains(&format!("{} running", all_up.len())), "{out}");
        assert!(!out.contains("other backend"), "{out}");
    }

    #[test]
    fn the_header_names_the_subject_of_every_verdict() {
        let out = format_header("qwen2.5-coder", "http://127.0.0.1:8080/v1");
        assert!(out.contains("qwen2.5-coder"), "{out}");
        assert!(out.contains("http://127.0.0.1:8080/v1"), "{out}");
    }
}
