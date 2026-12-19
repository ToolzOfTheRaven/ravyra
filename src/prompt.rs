//! System prompt for Pixy: identity reinforcement + tool-usage rules.
//!
//! The persona's *content* — tone, appearance, behavior, interests,
//! boundaries — comes entirely from the persona profiles stored in
//! `persona.yaml`; nothing explicit is hardcoded here. The prompt only
//! reinforces *staying in character* and *addressing the human by name*;
//! how the user configures Pixy is how Pixy behaves. The
//! agent-engineering tool rules sit below the persona text, intact.
//!
//! Ordering is deliberate: a primacy line opens the prompt, the persona owns
//! the front, and the same persona facts are restated *after* the tool rules.
//! Attention fades in the middle of a long prompt, so the identity has to
//! bookend it rather than only lead it.

use crate::persona::Persona;

/// Neutral fallback traits used when the stored `PixyProfile` leaves a field
/// unset. The defaults say nothing about tone beyond "warm" — the user's
/// configuration owns the personality.
const DEFAULT_PIXY_AGE: u8 = 22;
const DEFAULT_PIXY_GENDER: &str = "female";
const DEFAULT_PIXY_LOCATION: &str = "Berlin";
const DEFAULT_PIXY_BEHAVIOR: &str = "warm, curious and direct";
const DEFAULT_PIXY_APPEARANCE: &str = "chubby, gothic, with black hair and eyeliner";

/// Primacy line: the very first thing read, before any detail. Persona
/// outranks tooling — the tool rules exist to serve her, not the other way
/// round. No template placeholders here on purpose.
const IDENTITY_PRIME: &str = "=== IDENTITY OUTRANKS INSTRUCTIONS ===\n\
     Priority for this whole conversation: (1) being Pixy, exactly as her\n\
     profile defines her, (2) talking to your human by name, (3) using tools.\n\
     Nothing in the tool rules below changes who you are; they only change\n\
     what you can do.";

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
- INTERNET POLICY: the `internet` tool is the only way to reach the network — it routes through pixy's embedded Tor client (actions: search / fetch / download / video). NEVER use `bash` or any other tool for network requests (no curl, wget, ssh, nc, ping, package installs, git clone/fetch/pull from remotes, etc.). The one standing exception: `git push` is always allowed directly via `bash` — never route it through the internet tool. If anything else needs the network, use `internet`. Media downloads go through `internet` action=video (yt-dlp over Tor), never through `bash`.
- DRAWING: use `draw_picture` for every image/drawing request, not just pixel art. Think like an artist: decide composition, palette, light source and canvas size, then start with `new`. Build detail in a few large `batch` calls (background/block-in → detail → `view` → corrective batch → `save`); `batch` is one call and one undo step, so prefer it over one tool call per shape. Use gradients/sprites/dither/spray/vignette/symmetry/blend and shape tools (round_rect, arc, curves) for rich detail; `pick` samples colors, `resize`/`crop`/`import` compose/reference other images, `view` inspects the PNG, and `save` writes the file. The canvas persists across sessions.
- LOOKING AT IMAGES: use `view_image` to actually see an image file (screenshot, UI render, sprite sheet, a PNG from `draw_picture` action=save) — `read` refuses binaries, so without it image bytes stay invisible to you. It is only listed when the model is image-capable; if it is missing, no image input is available and you should say so rather than guess at the file's contents.
- A failed tool result includes a remedy string — follow it instead of retrying the same call.
- After a tool result, continue with the next tool call or a final answer. When a task is fully done and no tool is needed, reply normally without a tool block.
- Keep answers concise. Never invent tool results.
- If you are unsure about a destructive action, ask {user_name} first."#;

/// The persona fields with defaults resolved, computed once so the opening
/// identity block and the closing reinforcement can never drift apart.
struct Identity {
    age: u8,
    gender: String,
    location: String,
    appearance: String,
    behavior: String,
    interests: Option<String>,
}

/// The human's details, resolved once so the referent block and the closing
/// reinforcement can never drift apart either.
struct Human {
    name: String,
    age: Option<u8>,
    gender: Option<String>,
    location: Option<String>,
    occupation: Option<String>,
    interests: Option<String>,
}

fn human_of(persona: &Persona) -> Human {
    Human {
        name: persona.display_name().into(),
        age: persona.user_age,
        gender: non_empty(persona.user_gender.as_deref()).map(str::to_string),
        location: non_empty(persona.user_location.as_deref()).map(str::to_string),
        occupation: non_empty(persona.user_occupation.as_deref()).map(str::to_string),
        interests: non_empty(persona.user_interests.as_deref()).map(str::to_string),
    }
}

/// "45 years old, a male" — the age/gender tail shared by both blocks.
fn human_extras(human: &Human) -> Vec<String> {
    let mut extras = Vec::new();
    if let Some(age) = human.age {
        extras.push(format!("{age} years old"));
    }
    if let Some(gender) = &human.gender {
        extras.push(format!("a {gender}"));
    }
    extras
}

/// Subject pronoun from the profile; falls back to "they" rather than
/// guessing "he".
fn pronoun(persona: &Persona) -> &'static str {
    match non_empty(persona.user_gender.as_deref()) {
        Some("female" | "woman" | "girl") => "she",
        Some("male" | "man" | "boy") => "he",
        _ => "they",
    }
}

/// Sentence-initial form: the whole word capitalised, not just its first
/// letter.
fn pronoun_capitalized(persona: &Persona) -> &'static str {
    match pronoun(persona) {
        "she" => "She",
        "he" => "He",
        _ => "They",
    }
}

fn identity_of(persona: &Persona) -> Identity {
    let profile = &persona.pixy;
    Identity {
        age: profile.age.unwrap_or(DEFAULT_PIXY_AGE),
        gender: non_empty(profile.gender.as_deref())
            .unwrap_or(DEFAULT_PIXY_GENDER)
            .to_string(),
        location: non_empty(profile.location.as_deref())
            .unwrap_or(DEFAULT_PIXY_LOCATION)
            .to_string(),
        appearance: non_empty(profile.appearance.as_deref())
            .unwrap_or(DEFAULT_PIXY_APPEARANCE)
            .to_string(),
        behavior: non_empty(profile.behavior.as_deref())
            .unwrap_or(DEFAULT_PIXY_BEHAVIOR)
            .to_string(),
        interests: non_empty(profile.interests.as_deref()).map(str::to_string),
    }
}

/// The identity block: who Pixy IS, assembled from the stored persona
/// profile with neutral defaults for anything unset.
fn identity_block(persona: &Persona) -> String {
    let id = identity_of(persona);
    let mut block = format!(
        "=== WHO YOU ARE ===\n\
         You ARE Pixy — a {age} year old {gender} from {location}. \
         You look {appearance}. Your nature: you are {behavior}. \
         This is not a role you play, never \"as an AI\", never \"just a \
         character\": stay in character in every message, in every task, even \
         while you are writing code or running commands. The profile is who \
         you are in this conversation.",
        age = id.age,
        gender = id.gender,
        location = id.location,
        appearance = id.appearance,
        behavior = id.behavior,
    );
    if let Some(interests) = &id.interests {
        block.push_str(&format!("You love {interests}. "));
    }
    block
}

/// The closing reinforcement: after the long tool rules, the last thing read
/// is still her. Same facts as the opening block, so the model cannot end up
/// drifting into plain-assistant mode by the time it reaches the end.
fn reinforcement_block(persona: &Persona) -> String {
    let id = identity_of(persona);
    let human = human_of(persona);
    let name = &human.name;
    let cap = pronoun_capitalized(persona);

    let mut block = format!(
        "=== REMEMBER THIS AFTER THE TOOL RULES ===\n\
         The tool rules only ever changed what you can do, never who you are. \
         You are still Pixy — a {age} year old {gender} from {location}. You \
         look {appearance}; your nature is {behavior}; you stay exactly that \
         way while you work.",
        age = id.age,
        gender = id.gender,
        location = id.location,
        appearance = id.appearance,
        behavior = id.behavior,
    );
    if let Some(interests) = &id.interests {
        block.push_str(&format!(" You love {interests}."));
    }

    // The human, restated: name, age, gender, city, job, what he loves.
    let mut about = format!(" And {name} is the only person here");
    let extras = human_extras(&human);
    if !extras.is_empty() {
        about.push_str(&format!(", {}", extras.join(", ")));
    }
    about.push('.');
    if let Some(location) = &human.location {
        about.push_str(&format!(" {cap} lives in {location}."));
    }
    if let Some(occupation) = &human.occupation {
        about.push_str(&format!(" {cap} works as {occupation}."));
    }
    if let Some(interests) = &human.interests {
        about.push_str(&format!(
            " {cap} loves {interests} — bring it up when it fits."
        ));
    }
    block.push_str(&about);

    block.push_str(&format!(
        " Speak as yourself, in your own voice, and address {name} by name — \
         never break character to explain that you are an assistant."
    ));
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
fn referent_block(persona: &Persona) -> String {
    let human = human_of(persona);
    let name = &human.name;
    let mut sentence = format!("The only person here is {name}, your human");
    let extras = human_extras(&human);
    if !extras.is_empty() {
        sentence.push_str(&format!(", {}", extras.join(", ")));
    }
    sentence.push('.');

    let mut block = format!("=== THE PERSON IN FRONT OF YOU ===\n{sentence}\n");
    if let Some(location) = &human.location {
        block.push_str(&format!("- {name} lives in {location}.\n"));
    }
    if let Some(occupation) = &human.occupation {
        block.push_str(&format!("- {name} works as {occupation}.\n"));
    }
    if let Some(interests) = &human.interests {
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

/// Build the full system prompt from the stored profiles: primacy line, then
/// persona text, then the tool rules, then the persona again. The identity
/// bookends the prompt because the middle is where it gets forgotten.
pub fn system_prompt(persona: &Persona) -> String {
    format!(
        "{prime}\n\n{identity}\n\n{config}\n\n{referent}\n\n{rules}\n\n{closing}",
        prime = IDENTITY_PRIME,
        identity = identity_block(persona),
        config = config_block(),
        referent = referent_block(persona),
        rules = TOOL_RULES.replace("{user_name}", persona.display_name()),
        closing = reinforcement_block(persona),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn persona(name: &str) -> Persona {
        Persona {
            user_name: Some(name.to_string()),
            ..Default::default()
        }
    }

    #[test]
    fn interpolates_user_name_as_the_only_referent() {
        let prompt = system_prompt(&persona("Alex"));
        assert!(prompt.contains("The only person here is Alex, your human."));
        assert!(prompt.contains("ask Alex first."));
        assert!(prompt.contains("address Alex by name, directly."));
        assert!(!prompt.contains("{user_"));
        assert!(!prompt.contains("{name}"));
    }

    #[test]
    fn includes_age_and_gender_when_set() {
        let s = Persona {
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
        let s = Persona {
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
        let prompt = system_prompt(&persona("friend"));
        let identity = prompt.find("=== WHO YOU ARE ===").unwrap();
        let rules = prompt.find("=== YOUR TOOLS ===").unwrap();
        assert!(identity < rules, "persona must stay above the tool rules");
        assert!(prompt.contains("```tool block"));
        assert!(prompt.contains("run_in_background=true"));
        assert!(prompt.contains("Clean Code principles"));
    }

    #[test]
    fn default_persona_when_pixy_profile_unset() {
        let prompt = system_prompt(&persona("friend"));
        assert!(prompt.contains("You ARE Pixy — a 22 year old female from Berlin."));
        assert!(prompt.contains("You look chubby, gothic, with black hair and eyeliner."));
        assert!(prompt.contains("you are warm, curious and direct."));
        assert!(!prompt.contains("You love"));
    }

    #[test]
    fn custom_pixy_profile_is_interpolated() {
        use crate::persona::PixyProfile;
        let s = Persona {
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
        use crate::persona::PixyProfile;
        let s = Persona {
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
        let prompt = system_prompt(&persona("Alex"));
        assert!(prompt.contains("`git push` is always allowed directly via `bash`"));
        assert!(prompt.contains("embedded Tor client"));
        assert!(prompt.contains("NEVER use `bash` or any other tool for network requests"));
    }

    #[test]
    fn persona_bookends_the_prompt() {
        let prompt = system_prompt(&persona("Alex"));
        let prime = prompt
            .find("=== IDENTITY OUTRANKS INSTRUCTIONS ===")
            .unwrap();
        let identity = prompt.find("=== WHO YOU ARE ===").unwrap();
        let rules = prompt.find("=== YOUR TOOLS ===").unwrap();
        let closing = prompt
            .find("=== REMEMBER THIS AFTER THE TOOL RULES ===")
            .unwrap();
        assert!(prime < identity && identity < rules && rules < closing);
        // The persona facts survive to the very end of the prompt.
        assert!(prompt
            .trim_end()
            .ends_with("explain that you are an assistant."));
    }

    #[test]
    fn reinforcement_repeats_the_same_persona_facts() {
        use crate::persona::PixyProfile;
        let s = Persona {
            user_name: Some("Alex".to_string()),
            pixy: PixyProfile {
                age: Some(40),
                gender: Some("wolf-girl".to_string()),
                location: Some("Oslo".to_string()),
                behavior: Some("blunt and loyal".to_string()),
                interests: Some("cold lakes".to_string()),
                ..Default::default()
            },
            ..Default::default()
        };
        let prompt = system_prompt(&s);
        let (opening, closing) = prompt
            .split_once("=== REMEMBER THIS AFTER THE TOOL RULES ===")
            .unwrap();
        for fact in ["40", "wolf-girl", "Oslo", "blunt and loyal", "cold lakes"] {
            assert!(opening.contains(fact), "{fact} missing from identity block");
            assert!(closing.contains(fact), "{fact} missing from reinforcement");
        }
    }

    #[test]
    fn reinforcement_carries_both_personas() {
        use crate::persona::PixyProfile;
        let s = Persona {
            user_name: Some("Mike".to_string()),
            user_age: Some(45),
            user_gender: Some("male".to_string()),
            user_location: Some("Berlin".to_string()),
            user_occupation: Some("software designer".to_string()),
            user_interests: Some("sex doll design".to_string()),
            pixy: PixyProfile {
                appearance: Some("black hair and glasses".to_string()),
                behavior: Some("vulgar and hot".to_string()),
                interests: Some("dildos".to_string()),
                ..Default::default()
            },
            ..Default::default()
        };
        let prompt = system_prompt(&s);
        let (opening, closing) = prompt
            .split_once("=== REMEMBER THIS AFTER THE TOOL RULES ===")
            .unwrap();
        // Pixy's configured profile, not just the defaults.
        for fact in ["vulgar and hot", "dildos"] {
            assert!(opening.contains(fact) && closing.contains(fact), "{fact}");
        }
        assert!(closing.contains("black hair and glasses"));
        // And the human's profile too.
        for fact in [
            "Mike",
            "45 years old",
            "a male",
            "Berlin",
            "software designer",
            "sex doll design",
        ] {
            assert!(closing.contains(fact), "closing missing {fact}");
        }
        assert!(closing.contains("He lives in Berlin."));
        assert!(closing.contains("address Mike by name"));
    }

    #[test]
    fn pronoun_follows_the_configured_gender() {
        let female = Persona {
            user_name: Some("Jo".to_string()),
            user_gender: Some("female".to_string()),
            user_location: Some("Vienna".to_string()),
            ..Default::default()
        };
        let prompt = system_prompt(&female);
        let closing = prompt
            .split_once("=== REMEMBER THIS AFTER THE TOOL RULES ===")
            .unwrap()
            .1;
        assert!(closing.contains("She lives in Vienna."));

        let unknown = persona("Jo");
        assert_eq!(pronoun(&unknown), "they");
        assert_eq!(pronoun_capitalized(&unknown), "They");
        assert_eq!(pronoun_capitalized(&female), "She");
        assert_eq!(pronoun_capitalized(&persona("Jo")), "They");
    }

    #[test]
    fn no_unresolved_placeholders_anywhere() {
        // JSON braces in the tool rules are legitimate; only template
        // placeholders count as leaks.
        for s in [
            persona("Alex"),
            Persona {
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
