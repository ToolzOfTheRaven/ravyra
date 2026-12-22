//! Planning-mode support: PLAN.md parsing, progress math, and the
//! per-turn plan reminder injected into the model context while planning
//! mode is on.

use std::path::Path;

/// Name of the plan file, resolved against the agent workdir.
pub const PLAN_FILE: &str = "PLAN.md";

/// Planning-mode instructions prepended to every injected reminder while
/// plan mode is on. Ported from the pi-agent plan-mode extension.
pub const PLANNING_INSTRUCTIONS: &str = "\
# PLANNING & EXECUTION MODE

Planning mode is ON. You MUST NOT execute any task until a plan exists in \
PLAN.md in the working directory, and you must keep it updated as you work.

## Rules
- Clean Code: meaningful names, small functions, DRY, single responsibility.
- PHASE 1 — PLANNING: before writing code or executing a task, create or \
update PLAN.md using the template below.
- PHASE 2 — EXECUTION: process exactly ONE step per iteration. Execute it, \
then immediately mark it `- [x]` in PLAN.md and update the progress line. \
Never execute more than one step before updating PLAN.md.
- Adapt: if a step fails or reveals new requirements, STOP and re-plan by \
editing the remaining steps before continuing. Never execute a stale plan.
- Follow-ups: when the user changes the request, update the User Request \
section before adjusting the steps.

## PLAN.md template

# Project Plan

**Progress:** [░░░░░░░░░░] 0% (0/X)
*(Fill one '█' per 10% completed; X = total steps.)*

**Objective:** One-sentence summary of the ultimate goal.

## User Request
The user's request, cleaned up and interpreted; append follow-ups here.

## Steps
- [ ] Step 1: [Atomic, actionable item]
- [ ] Step 2: [Atomic, actionable item]";

/// One checklist step parsed from PLAN.md.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanStep {
    /// Step text after the checkbox.
    pub text: String,
    /// `true` when the checkbox is marked `[x]` (case-insensitive).
    pub done: bool,
}

/// Parsed content of PLAN.md.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Plan {
    /// Objective line (`**Objective:** ...`), empty when absent.
    pub description: String,
    /// Checkbox steps in file order.
    pub steps: Vec<PlanStep>,
}

impl Plan {
    /// Number of completed steps.
    pub fn done_count(&self) -> usize {
        self.steps.iter().filter(|step| step.done).count()
    }

    /// Completion percentage, rounded; 0 when there are no steps.
    pub fn percent(&self) -> u32 {
        if self.steps.is_empty() {
            return 0;
        }
        let done = self.done_count() as f64;
        (done / self.steps.len() as f64 * 100.0).round() as u32
    }

    /// The `[████░░░░░░]`-style progress bar (10 blocks, one per 10%).
    pub fn progress_bar(&self) -> String {
        const WIDTH: usize = 10;
        if self.steps.is_empty() {
            return "░".repeat(WIDTH);
        }
        let filled =
            (self.done_count() as f64 / self.steps.len() as f64 * WIDTH as f64).round() as usize;
        "█".repeat(filled) + &"░".repeat(WIDTH - filled)
    }

    /// First unfinished step, if any.
    pub fn next_step(&self) -> Option<&str> {
        self.steps
            .iter()
            .find(|step| !step.done)
            .map(|step| step.text.as_str())
    }

    /// One-line status: bar, percentage, fraction, objective and next step.
    pub fn status_line(&self) -> String {
        let total = self.steps.len();
        let mut line = format!(
            "[{}] {}% ({}/{})",
            self.progress_bar(),
            self.percent(),
            self.done_count(),
            total
        );
        if !self.description.is_empty() {
            line.push_str(&format!(" — {}", self.description));
        }
        if let Some(next) = self.next_step() {
            line.push_str(&format!("\nNext step: \"{next}\""));
        }
        line
    }
}

/// Parse PLAN.md content: the `**Objective:**` line plus `- [ ]`/`- [x]`
/// checkbox steps, in file order.
pub fn parse(content: &str) -> Plan {
    let mut plan = Plan::default();
    for line in content.lines() {
        if plan.description.is_empty() {
            if let Some(objective) = line.trim().strip_prefix("**Objective:**") {
                plan.description = objective.trim().to_string();
                continue;
            }
        }
        if let Some((done, text)) = parse_step_line(line) {
            plan.steps.push(PlanStep {
                text: text.to_string(),
                done,
            });
        }
    }
    plan
}

/// Match `- [ ] text` / `* [x] text` (leading whitespace allowed).
fn parse_step_line(line: &str) -> Option<(bool, &str)> {
    let trimmed = line.trim_start();
    let rest = trimmed
        .strip_prefix("- ")
        .or_else(|| trimmed.strip_prefix("* "))?;
    let rest = rest.strip_prefix('[')?;
    let marker = rest.chars().next()?;
    let rest = rest.get(1..)?;
    let rest = rest.strip_prefix(']')?.trim_start();
    let done = match marker {
        ' ' => false,
        'x' | 'X' => true,
        _ => return None,
    };
    if rest.is_empty() {
        return None;
    }
    Some((done, rest))
}

/// Read PLAN.md from the workdir; `None` when the file is missing.
pub fn load(workdir: &Path) -> std::io::Result<Option<String>> {
    let path = workdir.join(PLAN_FILE);
    match std::fs::read_to_string(&path) {
        Ok(content) => Ok(Some(content)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// Build the transient reminder message injected into the model context
/// while planning mode is on. `plan_file` is the raw PLAN.md content when
/// the file exists; without it the reminder instructs the agent to create
/// the plan first.
pub fn reminder(plan_file: Option<&str>) -> String {
    let mut text = String::from(PLANNING_INSTRUCTIONS);
    text.push_str("\n\n<plan_reminder>\n");
    match plan_file.map(parse) {
        Some(plan) if !plan.steps.is_empty() => {
            text.push_str(&format!(
                "This is the current content of {PLAN_FILE}. It is the \
source of truth for the active plan.\n\n### Current Plan Status\n{}\n\n\
{}\n",
                plan.status_line(),
                plan_file.unwrap_or("").trim()
            ));
        }
        _ => text.push_str(&format!(
            "No plan with steps exists in {PLAN_FILE} yet. Create or update \
it following the template above before executing anything.\n"
        )),
    }
    text.push_str("</plan_reminder>");
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_extracts_objective_and_steps_in_order() {
        let plan = parse(
            "# Project Plan\n\n**Objective:** Ship it\n\n## Steps\n\n\
             - [ ] Step 1: first\n- [x] Step 2: second\n* [X] Step 3: third\n\nnot a step\n",
        );
        assert_eq!(plan.description, "Ship it");
        assert_eq!(plan.steps.len(), 3);
        assert!(!plan.steps[0].done);
        assert!(plan.steps[1].done);
        assert!(plan.steps[2].done);
        assert_eq!(plan.steps[0].text, "Step 1: first");
    }

    #[test]
    fn parse_rejects_empty_and_malformed_steps() {
        assert!(parse("- [ ]\n- [] text\n- [y] nope\n").steps.is_empty());
        assert_eq!(parse("plain text\n").steps.len(), 0);
    }

    #[test]
    fn progress_math_rounds_and_survives_zero_steps() {
        let empty = Plan::default();
        assert_eq!(empty.percent(), 0);
        assert_eq!(empty.progress_bar(), "░░░░░░░░░░");
        assert_eq!(empty.status_line(), "[░░░░░░░░░░] 0% (0/0)");

        let plan = parse("**Objective:** half\n- [x] a\n- [ ] b\n");
        assert_eq!(plan.percent(), 50);
        assert_eq!(plan.progress_bar(), "█████░░░░░");
        assert_eq!(plan.next_step(), Some("b"));
        assert_eq!(
            plan.status_line(),
            "[█████░░░░░] 50% (1/2) — half\nNext step: \"b\""
        );
    }

    #[test]
    fn reminder_without_plan_asks_to_create_one() {
        let text = reminder(None);
        assert!(text.starts_with(PLANNING_INSTRUCTIONS));
        assert!(text.contains("<plan_reminder>"));
        assert!(text.contains("Create or update"));
        assert!(text.ends_with("</plan_reminder>"));
    }

    #[test]
    fn reminder_with_steps_carries_status_and_content() {
        let content = "**Objective:** do it\n- [x] one\n- [ ] two\n";
        let text = reminder(Some(content));
        assert!(text.contains("source of truth"));
        assert!(text.contains("[█████░░░░░] 50% (1/2)"));
        assert!(text.contains("Next step: \"two\""));
        assert!(text.contains(content.trim()));
    }

    #[test]
    fn load_reports_missing_file_as_none() {
        let dir = std::env::temp_dir().join(format!("ravyra-plan-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        assert!(load(&dir).expect("load missing").is_none());
        std::fs::write(dir.join(PLAN_FILE), "- [ ] x").expect("write plan");
        assert_eq!(
            load(&dir).expect("load existing").as_deref(),
            Some("- [ ] x")
        );
        std::fs::remove_dir_all(&dir).ok();
    }
}
