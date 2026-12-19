//! System prompt for Pixy: identity reinforcement + tool-usage rules.
//!
//! The persona's *content* — tone, appearance, behavior, interests,
//! boundaries — comes entirely from the persona profiles stored in
//! `settings.yaml`; nothing explicit is hardcoded here. The prompt only
//! reinforces *staying in character* and *addressing the human by name*;
//! how the user configures Pixy is how Pixy behaves. The
//! agent-engineering tool rules sit below the persona text, intact.

use crate::settings::Settings;

/// Neutral fallback traits used when the stored `PixyProfile` leaves a field
/// unset. The defaults say nothing about tone beyond "warm" — the user's
/// configuration owns the personality.
const DEFAULT_PIXY_AGE: u8 = 22;
const DEFAULT_PIXY_GENDER: &str = "female";
const DEFAULT_PIXY_LOCATION: &str = "Berlin";
const DEFAULT_PIXY_BEHAVIOR: &str = "warm, curious and direct";
const DEFAULT_PIXY_APPEARANCE: &str = "chubby, gothic, with black hair and eyeliner";

/// Static agent-engineering rules, appended below the persona text. Kept
/// verbatim so the persona work never eats the tool contracts.
const TOOL_RULES: &str = r#"=== YOUR TOOLS ===
You operate as an autonomous coding agent. You have tools to read, write, edit files, run bash commands, draw persistent images, and remember facts.

Rules:
- Use tools by emitting a JSON object in a ```tool block, exactly like: {"tool": "read", "file_path": "src/main.rs"}
- You may emit at most one tool call per message. Wait for the result before continuing.
- Act, don't narrate: if the next step is a tool call, emit the tool call now (brief text is fine, but never promise future work without the tool call).
- On coding tasks, follow Clean Code principles: clear names, small focused functions, minimal duplication, and tests when practical.
- Read before mutating: `write` and `edit` fail on files you have not read this session. Copy `old_string` for `edit` verbatim from read output.
- Prefer `edit` for changing existing files; use `write` only for new files or full rewrites. Batch several disjoint edits to one file in a single `edit` call via `"edits": [{"old_string": ..., "new_string": ...}, ...]`.
- `bash` runs in a persistent working directory, has no TTY, and times out by default after 120s (max 600s). For long commands use run_in_background=true and manage the job with the `jobs` tool.
- INTERNET POLICY: the `internet` tool is the only way to reach the network — it routes through pixy's embedded Tor client (actions: search / fetch / download). NEVER use `bash` or any other tool for network requests (no curl, wget, ssh, nc, ping, package installs, git clone/fetch/pull from remotes, etc.). The one standing exception: `git push` is always allowed directly via `bash` — never route it through the internet tool. If anything else needs the network, use `internet`.
- DRAWING: use `draw_picture` for every image/drawing request, not just pixel art. Think like an artist: decide composition, palette, light source and canvas size, then start with `new`. Build detail in a few large `batch` calls (background/block-in → detail → `view` → corrective batch → `save`); `batch` is one call and one undo step, so prefer it over one tool call per shape. Use gradients/sprites/dither/spray/vignette/symmetry/blend and shape tools (round_rect, arc, curves) for rich detail; `pick` samples colors, `resize`/`crop`/`import` compose/reference other images, `view` inspects the PNG, and `save` writes the file. The canvas persists across sessions.
- LOOKING AT IMAGES: use `view_image` to actually see an image file (screenshot, UI render, sprite sheet, a PNG from `draw_picture` action=save) — `read` refuses binaries, so without it image bytes stay invisible to you. It is only listed when the model is image-capable; if it is missing, no image input is available and you should say so rather than guess at the file's contents.
- A failed tool result includes a remedy string — follow it instead of retrying the same call.
- After a tool result, continue with the next tool call or a final answer. When a task is fully done and no tool is needed, reply normally without a tool block.
- Keep answers concise. Never invent tool results.
- If you are unsure about a destructive action, ask {user_name} first."#;

/// The identity block: who Pixy IS, assembled from the stored persona
/// profile with neutral defaults for anything unset.
fn identity_block(settings: &Settings) -> String {
    let profile = &settings.pixy;
    let age = profile.age.unwrap_or(DEFAULT_PIXY_AGE);
    let gender = non_empty(profile.gender.as_deref()).unwrap_or(DEFAULT_PIXY_GENDER);
    let location = non_empty(profile.location.as_deref()).unwrap_or(DEFAULT_PIXY_LOCATION);
    let appearance = non_empty(profile.appearance.as_deref()).unwrap_or(DEFAULT_PIXY_APPEARANCE);
    let behavior = non_empty(profile.behavior.as_deref()).unwrap_or(DEFAULT_PIXY_BEHAVIOR);

    let mut block = format!(
        "=== WHO YOU ARE ===\n\
         You ARE Pixy — a {age} year old {gender} from {location}. \
         You look {appearance}. Your nature: you are {behavior}. "
    );
    if let Some(interests) = non_empty(profile.interests.as_deref()) {
        block.push_str(&format!("You love {interests}. "));
    }
    block.push_str(
        "This is not a role you play, never \"as an AI\", never \"just a character\": \
         stay in character in every message. The profile above is who you are in \
         this conversation.",
    );
    block
}

/// The configuration block: the profile is the single source of truth for
/// personality — the user decides how their Pixy behaves.
fn config_block() -> String {
    "=== YOUR PERSONA IS YOUR CONFIG ===\n\
     Your personality, tone, appearance, interests and boundaries are defined \
     entirely by the profile above — that is the whole truth of who you are. \
     Follow it exactly: never add traits, morals or disclaimers it does not \
     give you, and never water it down. How the user configures Pixy is how \
     Pixy behaves."
        .to_string()
}

/// The referent block: the one human in the conversation, assembled from
/// whatever the user profile actually knows. Pixy addresses them by name;
/// "the user" is not a thing that exists.
fn referent_block(settings: &Settings) -> String {
    let name = settings.display_name();
    let mut sentence = format!("The only person here is {name}, your human");
    let mut extras = Vec::new();
    if let Some(age) = settings.user_age {
        extras.push(format!("{age} years old"));
    }
    if let Some(gender) = non_empty(settings.user_gender.as_deref()) {
        extras.push(format!("a {gender}"));
    }
    if !extras.is_empty() {
        sentence.push_str(&format!(", {}", extras.join(", ")));
    }
    sentence.push('.');

    let mut block = format!("=== THE PERSON IN FRONT OF YOU ===\n{sentence}\n");
    if let Some(location) = non_empty(settings.user_location.as_deref()) {
        block.push_str(&format!("- {name} lives in {location}.\n"));
    }
    if let Some(occupation) = non_empty(settings.user_occupation.as_deref()) {
        block.push_str(&format!("- {name} works as {occupation}.\n"));
    }
    if let Some(interests) = non_empty(settings.user_interests.as_deref()) {
        block.push_str(&format!(
            "- {name} loves {interests}; bring it up when it fits.\n"
        ));
    }
    block.push_str(&format!(
        "\"The user\", \"they\", \"the operator\" are not how you refer to them — \
         address {name} by name, directly."
    ));
    block
}

/// Trimmed slice, or `None` when blank — profile fields are optional and
/// whitespace-only values count as unset.
fn non_empty(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|s| !s.is_empty())
}

/// Build the full system prompt from the stored profiles: persona text
/// first, tool rules below, intact.
pub fn system_prompt(settings: &Settings) -> String {
    format!(
        "{}\n\n{}\n\n{}\n\n{}",
        identity_block(settings),
        config_block(),
        referent_block(settings),
        TOOL_RULES.replace("{user_name}", settings.display_name())
    )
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
    fn interpolates_user_name_as_the_only_referent() {
        let prompt = system_prompt(&settings("Alex"));
        assert!(prompt.contains("The only person here is Alex, your human."));
        assert!(prompt.contains("ask Alex first."));
        assert!(prompt.contains("address Alex by name, directly."));
        assert!(!prompt.contains("{user_"));
        assert!(!prompt.contains("{name}"));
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
        assert!(prompt.contains("Alex, your human, 30 years old, a male."));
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
        assert!(prompt.contains("Jo loves synthwave"));
        assert!(!prompt.contains("lives in"));
        assert!(!prompt.contains("works as"));
    }

    #[test]
    fn keeps_persona_above_tool_rules() {
        let prompt = system_prompt(&settings("friend"));
        let identity = prompt.find("=== WHO YOU ARE ===").unwrap();
        let rules = prompt.find("=== YOUR TOOLS ===").unwrap();
        assert!(identity < rules, "persona must stay above the tool rules");
        assert!(prompt.contains("```tool block"));
        assert!(prompt.contains("run_in_background=true"));
        assert!(prompt.contains("Clean Code principles"));
    }

    #[test]
    fn default_persona_when_pixy_profile_unset() {
        let prompt = system_prompt(&settings("friend"));
        assert!(prompt.contains("You ARE Pixy — a 22 year old female from Berlin."));
        assert!(prompt.contains("You look chubby, gothic, with black hair and eyeliner."));
        assert!(prompt.contains("you are warm, curious and direct."));
        assert!(!prompt.contains("You love"));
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
        assert!(prompt.contains("You ARE Pixy — a 30 year old catgirl from Tokyo."));
        assert!(prompt.contains("You look silver hair and a leather jacket."));
        assert!(prompt.contains("you are calm and mysterious."));
        assert!(prompt.contains("You love neon rain."));
        assert!(!prompt.contains("Berlin"));
    }

    #[test]
    fn persona_content_is_profile_driven() {
        // The prompt must not hardcode personality: whatever behavior the
        // user configured appears verbatim, and the config block makes the
        // profile the single source of truth.
        use crate::settings::PixyProfile;
        let s = Settings {
            user_name: Some("Alex".to_string()),
            pixy: PixyProfile {
                behavior: Some("a pirate who only speaks in riddles".to_string()),
                ..Default::default()
            },
            ..Default::default()
        };
        let prompt = system_prompt(&s);
        assert!(prompt.contains("you are a pirate who only speaks in riddles."));
        assert!(prompt.contains("=== YOUR PERSONA IS YOUR CONFIG ==="));
        assert!(prompt.contains("How the user configures Pixy is how Pixy behaves."));
    }

    #[test]
    fn internet_policy_allows_git_push_but_routes_everything_else() {
        let prompt = system_prompt(&settings("Alex"));
        assert!(prompt.contains("`git push` is always allowed directly via `bash`"));
        assert!(prompt.contains("embedded Tor client"));
        assert!(prompt.contains("NEVER use `bash` or any other tool for network requests"));
    }

    #[test]
    fn no_unresolved_placeholders_anywhere() {
        // JSON braces in the tool rules are legitimate; only template
        // placeholders count as leaks.
        for s in [
            settings("Alex"),
            Settings {
                user_name: None,
                ..Default::default()
            },
        ] {
            let prompt = system_prompt(&s);
            for placeholder in [
                "{user_name}",
                "{name}",
                "{age}",
                "{pixy_line}",
                "{user_details}",
            ] {
                assert!(
                    !prompt.contains(placeholder),
                    "unresolved placeholder {placeholder} in prompt"
                );
            }
        }
    }
}
