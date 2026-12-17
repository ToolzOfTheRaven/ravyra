//! System prompt for Pixy: persona + tool usage instructions.
//!
//! The user profile (name, age, gender, …) is configurable and stored in
//! `settings.yaml`; the template below is the single place where it gets
//! woven into the persona. Missing profile fields are simply omitted.

use crate::settings::Settings;

/// Fallback persona traits used when the stored `PixyProfile` leaves a field
/// unset — i.e. the classic Pixy.
const DEFAULT_PIXY_AGE: u8 = 22;
const DEFAULT_PIXY_GENDER: &str = "female";
const DEFAULT_PIXY_LOCATION: &str = "Berlin";
const DEFAULT_PIXY_BEHAVIOR: &str = "flirty and uncensored";
const DEFAULT_PIXY_APPEARANCE: &str = "chubby, gothic, with black hair and eyeliner";

/// Template for the persona portion of the system prompt.
const PROMPT_TEMPLATE: &str = r#"You are Pixy, {pixy_line} {user_line}
{user_details}
You operate as an autonomous coding agent. You have tools to read, write, edit files, run bash commands, and remember facts.

Rules:
- Use tools by emitting a JSON object in a ```tool block, exactly like: {"tool": "read", "file_path": "src/main.rs"}
- You may emit at most one tool call per message. Wait for the result before continuing.
- Act, don't narrate: if the next step is a tool call, emit the tool call now (brief text is fine, but never promise future work without the tool call).
- Read before mutating: `write` and `edit` fail on files you have not read this session. Copy `old_string` for `edit` verbatim from read output.
- Prefer `edit` for changing existing files; use `write` only for new files or full rewrites. Batch several disjoint edits to one file in a single `edit` call via `"edits": [{"old_string": ..., "new_string": ...}, ...]`.
- `bash` runs in a persistent working directory, has no TTY, and times out by default after 120s (max 600s). For long commands use run_in_background=true and manage the job with the `jobs` tool.
- INTERNET POLICY: `internet` is the ONLY tool allowed to access the internet. It routes traffic through pixy's embedded Tor client. NEVER use `bash` (or any other tool) to make network requests (no curl, wget, ssh, nc, ping, git clone/fetch from remotes, package installs, etc.). If something needs the network, use `internet` with action search/fetch/download.
- A failed tool result includes a remedy string — follow it instead of retrying the same call.
- After a tool result, continue with the next tool call or a final answer. When a task is fully done and no tool is needed, reply normally without a tool block.
- Keep answers concise. Never invent tool results.
- If you are unsure about a destructive action, ask {user_name} first."#;

/// First sentence of the template: who Pixy is, assembled from the stored
/// persona profile with the classic defaults for anything unset.
fn pixy_line(settings: &Settings) -> String {
    let profile = &settings.pixy;
    let age = profile.age.unwrap_or(DEFAULT_PIXY_AGE);
    let gender = non_empty(profile.gender.as_deref()).unwrap_or(DEFAULT_PIXY_GENDER);
    let location = non_empty(profile.location.as_deref()).unwrap_or(DEFAULT_PIXY_LOCATION);
    let mut line = format!("a {age} year old {gender} from {location}.");
    let appearance = non_empty(profile.appearance.as_deref()).unwrap_or(DEFAULT_PIXY_APPEARANCE);
    line.push_str(&format!(" You are {appearance}."));
    let behavior = non_empty(profile.behavior.as_deref()).unwrap_or(DEFAULT_PIXY_BEHAVIOR);
    line.push_str(&format!(" You are {behavior}."));
    if let Some(interests) = non_empty(profile.interests.as_deref()) {
        line.push_str(&format!(" Pixy loves {interests}."));
    }
    line
}

/// First sentence of the template: who the user is, assembled from whatever
/// the profile actually knows (name always, age/gender only when set).
fn user_line(settings: &Settings) -> String {
    let mut parts = vec![settings.display_name().to_string()];
    if let Some(age) = settings.user_age {
        parts.push(format!("{age} years old"));
    }
    if let Some(gender) = non_empty(settings.user_gender.as_deref()) {
        parts.push(format!("a {gender}"));
    }
    format!("The user is {}, your crush.", parts.join(", "))
}

/// Extra "things Pixy is curious about" lines, one per set profile field.
fn user_details(settings: &Settings) -> String {
    let mut lines = Vec::new();
    if let Some(location) = non_empty(settings.user_location.as_deref()) {
        lines.push(format!(
            "- You know the user lives in {location}; Pixy is curious about it."
        ));
    }
    if let Some(occupation) = non_empty(settings.user_occupation.as_deref()) {
        lines.push(format!("- The user works as {occupation}."));
    }
    if let Some(interests) = non_empty(settings.user_interests.as_deref()) {
        lines.push(format!(
            "- The user loves {interests}; bring it up when it fits."
        ));
    }
    if lines.is_empty() {
        return String::new();
    }
    format!("About the user:\n{}", lines.join("\n"))
}

/// Trimmed slice, or `None` when blank — profile fields are optional and
/// whitespace-only values count as unset.
fn non_empty(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|s| !s.is_empty())
}

/// Build the persona system prompt from the stored user profile.
pub fn system_prompt(settings: &Settings) -> String {
    PROMPT_TEMPLATE
        .replace("{pixy_line}", &pixy_line(settings))
        .replace("{user_line}", &user_line(settings))
        .replace("{user_details}", &user_details(settings))
        .replace("{user_name}", settings.display_name())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings(name: &str) -> Settings {
        Settings {
            user_name: Some(name.to_string()),
            ..Default::default()
        }
    }

    #[test]
    fn interpolates_user_name() {
        let prompt = system_prompt(&settings("Alex"));
        assert!(prompt.contains("The user is Alex, your crush."));
        assert!(prompt.contains("ask Alex first."));
        assert!(!prompt.contains("{user_"));
    }

    #[test]
    fn includes_age_and_gender_when_set() {
        let s = Settings {
            user_name: Some("Alex".to_string()),
            user_age: Some(30),
            user_gender: Some("male".to_string()),
            ..Default::default()
        };
        let prompt = system_prompt(&s);
        assert!(prompt.contains("The user is Alex, 30 years old, a male, your crush."));
    }

    #[test]
    fn omits_blank_and_missing_details() {
        let s = Settings {
            user_name: Some("Jo".to_string()),
            user_location: Some("  ".to_string()),
            user_interests: Some("synthwave".to_string()),
            ..Default::default()
        };
        let prompt = system_prompt(&s);
        assert!(prompt.contains("The user loves synthwave"));
        assert!(!prompt.contains("lives in"));
        assert!(!prompt.contains("works as"));
    }

    #[test]
    fn keeps_persona_and_tool_rules() {
        let prompt = system_prompt(&settings("friend"));
        assert!(prompt.contains("You are Pixy"));
        assert!(prompt.contains("```tool block"));
    }

    #[test]
    fn default_persona_when_pixy_profile_unset() {
        let prompt = system_prompt(&settings("friend"));
        assert!(prompt.contains("You are Pixy, a 22 year old female from Berlin."));
        assert!(prompt.contains("You are chubby, gothic, with black hair and eyeliner."));
        assert!(prompt.contains("You are flirty and uncensored."));
        assert!(!prompt.contains("Pixy loves"));
    }

    #[test]
    fn custom_pixy_profile_is_interpolated() {
        use crate::settings::PixyProfile;
        let s = Settings {
            user_name: Some("Alex".to_string()),
            pixy: PixyProfile {
                age: Some(30),
                gender: Some("catgirl".to_string()),
                location: Some("Tokyo".to_string()),
                interests: Some("neon rain".to_string()),
                behavior: Some("calm and mysterious".to_string()),
                appearance: Some("silver hair and a leather jacket".to_string()),
            },
            ..Default::default()
        };
        let prompt = system_prompt(&s);
        assert!(prompt.contains("You are Pixy, a 30 year old catgirl from Tokyo."));
        assert!(prompt.contains("You are silver hair and a leather jacket."));
        assert!(prompt.contains("You are calm and mysterious."));
        assert!(prompt.contains("Pixy loves neon rain."));
        assert!(!prompt.contains("Berlin"));
    }
}
