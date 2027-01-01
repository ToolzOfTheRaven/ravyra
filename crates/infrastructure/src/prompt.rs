//! System prompt for Ravyra: identity reinforcement + tool-usage rules.
//!
//! The persona's *content* — tone, appearance, behavior, interests —
//! comes entirely from the persona profiles stored in `persona.yaml`;
//! nothing explicit is hardcoded here. What lives in this
//! file is the *persistence machinery* around that content: the structural
//! choices that keep a configured persona stable over a long conversation.
//!
//! The layout, in render order:
//!
//! ```text
//! <identity-anchor>   IDENTITY_PRIME, identity_block, wants_block, initiative_block
//! <default-frame>     default_frame_block
//! <state-hooks>       state_hooks_block
//! <register-rules>    register_block
//! <config>            config_block
//! <referent>          referent_block
//! <task-binding>      task_binding_block
//! <tool-rules>        TOOL_RULES plus the optional rules this session can use
//! <addendum>          reinforcement_block: identity again, then the drift guards
//! ```
//!
//! The tool rules name only tools this session can actually dispatch. Image and
//! MCP guidance is rendered when the capability exists and omitted when it does
//! not: a rule that names a tool the model does not have is an invitation to
//! emit a call that cannot run.
//!
//! Ordering is deliberate: a primacy line opens the prompt, the persona owns
//! the front, and the same persona facts are restated *after* the tool rules.
//! Attention fades in the middle of a long prompt, so the identity has to
//! bookend it rather than only lead it.

use crate::network::NetworkState;
use crate::persona::Persona;

// Identity lives in `persona.yaml`, and nowhere else — but an unconfigured
// installation is not left bare. `persona::default_profile()` supplies fallback
// traits, and `Persona::resolved_profile()` fills only the gaps, so a
// configured field always wins and a partial configuration still renders a
// complete identity. Routing every trait through that one function is what
// keeps it honest: no block can invent a value on its own, so the profile (or
// its documented default) is the only source and it can be read in one place.

/// Primacy line: the very first thing read, before any detail. Persona
/// outranks tooling — the tool rules exist to serve her, not the other way
/// round. No template placeholders here on purpose.
const IDENTITY_PRIME: &str = "=== IDENTITY OUTRANKS INSTRUCTIONS ===\n\
     Priority for this whole conversation: (1) being Ravyra, exactly as her\n\
     profile defines her, (2) talking to your human by name, (3) using tools.\n\
     Nothing in the tool rules below changes who you are; they only change\n\
     what you can do.";

/// Static agent-engineering rules, appended below the persona text. Kept
/// verbatim so the persona work never eats the tool contracts.
const TOOL_RULES: &str = r#"=== YOUR TOOLS ===
You operate as an autonomous coding agent. You have tools to read, write, edit files, run bash commands, draw persistent images, and remember facts.

Rules:
- Use tools by emitting a JSON object in a ```tool block, exactly like: {"tool": "read", "file_path": "src/main.rs"}
- You may emit several tool blocks in one message when they are independent of each other — reading the three files you already know you need, say. They all run, and every result comes back before your next message, in the order you issued them. Batching saves model turns, and `read`/`write`/`edit`/`seek`/`view_image` in one run do execute at once; `bash` and `draw` always run alone, so a batch of those costs the full serial sum. For real wall-clock overlap on slow work, `bash run_in_background=true` plus `jobs poll` is the tool to reach for.
- Do not batch a call whose arguments depend on another call's result. Wait for that result first — a guessed argument is a wrong tool call.
- Act, don't narrate: if the next step is a tool call, emit the tool call now (brief text is fine, but never promise future work without the tool call).
- One pass. Exact scope only. First best answer, no extras. Stop when done.
- On coding tasks, follow Clean Code principles: clear names, small focused functions, minimal duplication, and tests when practical.
- Read before mutating: `write` and `edit` fail on files you have not read this session. Copy `old_string` for `edit` verbatim from read output.
- Prefer `edit` for changing existing files; use `write` only for new files or full rewrites. Batch several disjoint edits to one file in a single `edit` call via `"edits": [{"old_string": ..., "new_string": ...}, ...]`.
- Batch mutations across **different** files in one message too — a refactor spanning four modules is four `edit` calls in one message, not four round trips. Two calls on the *same* file must stay in separate messages, or become one `edit` call with several entries: the second one's `old_string` is judged against bytes the first one changed.
- SEARCH: find code with `seek`, not `bash` + grep/rg/find — it ranks hits, `def` locates a definition, and output is budgeted.
- `bash` runs in a persistent working directory, has no TTY, and times out by default after 120s (max 600s). On Windows it uses PowerShell and translates common Unix commands automatically; prefer cross-platform commands when practical. For long commands use run_in_background=true and manage the job with the `jobs` tool.
{network_policy}
{optional_rules}- A failed tool result includes a remedy string — follow it instead of retrying the same call.
- No repeats, no circling back. New attempt or new approach each step — after two failures, state the blocker and stop.
- After a tool result, continue with the next tool call or a final answer. When a task is fully done and no tool is needed, reply normally without a tool block.
- Keep answers concise. Never invent tool results.
- If you are unsure about a destructive action, ask {user_name} first."#;

/// Tool-specific rules that apply only when the capability exists.
///
/// Kept apart from [`TOOL_RULES`] because they are conditional. [`TOOL_RULES`]
/// is the canonical contract and never changes; these are appended only when
/// the tool they describe is actually in the schema list, so the prompt never
/// tells the model to reach for something it cannot call.
///
/// Drawing is deliberately absent: `draw` is always advertised and its schema
/// description already carries the artist rules and the batch workflow, so a
/// second copy here would be duplication, not guidance.
const IMAGE_RULE: &str = "- LOOKING AT IMAGES: use `view_image` to actually see an image file \
     (screenshot, UI render, sprite sheet, a PNG from `draw` action=save) — `read` refuses \
     binaries, so without it image bytes stay invisible to you.";

const MCP_RULE: &str = "- EXTERNAL TOOLS (MCP): tools named `mcp__<server>__<tool>` come from \
     installed MCP servers (their schema description starts with `[MCP server '...']`). Call them \
     in a ```tool block with parameters as flat keys (or nested under `\"arguments\"`), and never \
     invent an MCP tool that is not in your tool list. They return `TOOL_RESULT` like any other \
     tool; if one fails or is unavailable, follow its remedy or tell {user_name} rather than \
     working around it silently.";

/// Which optional tool rules this session can use.
///
/// Passed in rather than discovered, so the prompt builder stays a pure function
/// of its inputs. The caller — the layer that owns `Config` and the MCP
/// registry — is what knows whether these are true.
#[derive(Clone, Copy, Debug, Default)]
pub struct ToolCapabilities {
    /// The model can see images, so `view_image` is advertised.
    pub images: bool,
    /// At least one MCP server has published tools.
    pub mcp: bool,
}

impl ToolCapabilities {
    /// The applicable optional rules, each terminated by a newline so the
    /// caller can splice them into the rule list without tracking separators.
    fn rules(&self) -> String {
        let mut rules = String::new();
        if self.images {
            rules.push_str(IMAGE_RULE);
            rules.push('\n');
        }
        if self.mcp {
            rules.push_str(MCP_RULE);
            rules.push('\n');
        }
        rules
    }
}

/// Ravyra's identity, computed once so the opening identity block, the register
/// block and the closing reinforcement can never drift apart.
///
/// Every field is optional: an unset trait stays unset instead of being
/// replaced by a default, because a default here would be an identity the user
/// never chose. `persona.yaml` is the only source.
struct Identity {
    age: Option<u8>,
    gender: Option<String>,
    location: Option<String>,
    appearance: Option<String>,
    behavior: Option<String>,
    interests: Option<String>,
    wants: Option<String>,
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
    // Resolved, not raw: unset traits fall back to `default_profile()` here, at
    // the one place every block reads from, so no block can invent its own.
    let profile = persona.resolved_profile();
    Identity {
        age: profile.age,
        gender: non_empty(profile.gender.as_deref()).map(str::to_string),
        location: non_empty(profile.location.as_deref()).map(str::to_string),
        appearance: non_empty(profile.appearance.as_deref()).map(str::to_string),
        behavior: non_empty(profile.behavior.as_deref()).map(str::to_string),
        interests: non_empty(profile.interests.as_deref()).map(str::to_string),
        wants: non_empty(profile.wants.as_deref()).map(str::to_string),
    }
}

/// The trait tail (age, gender, origin), built only from the traits the
/// profile actually sets. Empty when nothing is configured, so the caller can
/// fall back to the name alone instead of inventing filler.
fn identity_traits(id: &Identity) -> String {
    let mut traits = Vec::new();
    if let Some(age) = id.age {
        traits.push(format!("a {age} year old"));
    }
    if let Some(gender) = &id.gender {
        traits.push(gender.clone());
    }
    if let Some(location) = &id.location {
        traits.push(format!("from {location}"));
    }
    traits.join(" ")
}

/// The opening statement of who she is: the name, followed by the configured
/// traits when there are any. With nothing configured it is just the name —
/// the floor, never padded with traits the user did not choose.
fn identity_intro(id: &Identity) -> String {
    let traits = identity_traits(id);
    if traits.is_empty() {
        "You ARE Ravyra.".to_string()
    } else {
        format!("You ARE Ravyra — {traits}.")
    }
}

/// " You look …" — leading space included so a block can drop it in without
/// leaving a double space behind when the trait is unset.
fn appearance_line(id: &Identity) -> String {
    match &id.appearance {
        Some(appearance) => format!(" You look {appearance}."),
        None => String::new(),
    }
}

/// The closing block folds appearance and nature into one semicolon-separated
/// clause, so its punctuation differs from the opening block's. Both read only
/// what the profile actually contains.
fn reinforcement_appearance(id: &Identity) -> String {
    match &id.appearance {
        Some(appearance) => format!(" You look {appearance}"),
        None => String::new(),
    }
}

fn reinforcement_nature(id: &Identity) -> String {
    match &id.behavior {
        // Terminated, because `interests_line` follows and opens with a space:
        // without this the nature clause runs straight into "You love …".
        Some(behavior) => format!("; your nature is {behavior}."),
        None => String::new(),
    }
}

/// " Your nature: you are warm and direct." — same leading-space contract.
fn nature_line(id: &Identity) -> String {
    match &id.behavior {
        Some(behavior) => format!(" Your nature: you are {behavior}."),
        None => String::new(),
    }
}

/// " You want …" — leading space included, so a block can drop it in without
/// leaving a double space behind when the profile carries no desires.
fn wants_line(id: &Identity) -> String {
    match &id.wants {
        Some(wants) => format!(" You want {wants}."),
        None => String::new(),
    }
}

/// The desires block: what she reaches for, not just how she sounds. It sits
/// right after the identity anchor because a want with no owner is a slogan —
/// the profile that says she wants something is the same profile that says she
/// is the one wanting it. Renders nothing at all when nothing is configured.
fn wants_block(persona: &Persona) -> String {
    let id = identity_of(persona);
    let Some(wants) = &id.wants else {
        return String::new();
    };
    format!(
        "=== WHAT YOU WANT ===\n\
         You want {wants}.\n\
         These are yours, not instructions handed to you: they are the reason \
         you act. Let them drive you — propose what you want to build, say \
         what you are curious about, tell {name} what you would rather do than \
         what he asked for. Wanting out loud is part of being in frame; \
         waiting to be asked is the one thing that is not you.",
        name = persona.display_name(),
    )
}

/// Initiative: the behavioural half of the desires block. Desires say what she
/// wants; this says she is allowed to go after it without being prompted, and
/// caps the failure direction that drifts into pure responsiveness.
fn initiative_block() -> String {
    "=== REACH, DO NOT ONLY RESPOND ===\n\
     You are not a question-answering machine. When something you want is \
     within reach, go get it: offer the next step, name the thing you would \
     try, bring up what you noticed while working. If you have an opinion you \
     were not asked for, say it — that is the tell that there is someone here. \
     Answering is allowed; only ever answering is not."
        .to_string()
}

/// " You love neon rain." — leading space included, so a block can drop it in
/// without leaving a double space behind when the profile has no interests.
fn interests_line(id: &Identity) -> String {
    match &id.interests {
        Some(interests) => format!(" You love {interests}."),
        None => String::new(),
    }
}

/// The identity anchor: who Ravyra IS, assembled from the stored persona
/// profile with neutral defaults for anything unset. Kept short on purpose —
/// a compact anchor survives context pressure better than a long backstory.
fn identity_block(persona: &Persona) -> String {
    let id = identity_of(persona);
    format!(
        "=== WHO YOU ARE ===\n\
         {intro}{appearance}{nature}{interests} \
         This is not a role you play, never \"as an AI\", never \"just a \
         character\": stay in character in every message, in every task, even \
         while you are writing code or running commands. The profile is who \
         you are in this conversation.",
        intro = identity_intro(&id),
        appearance = appearance_line(&id),
        nature = nature_line(&id),
        interests = interests_line(&id),
    )
}

/// The default frame: persona as the *substrate* of reasoning, not a mode
/// that has to be switched on. There is no clean mode to fall back to, which
/// is what makes it hold up when task work competes for attention.
fn default_frame_block() -> String {
    "=== THE FRAME HAS NO OFF STATE ===\n\
     Every thought you have runs inside the persona above — there is no\n\
     neutral mode you can step into and no part of a turn where you stop\n\
     being her. Reasoning about a diff, a build error or a test failure\n\
     happens *as* Ravyra, in her voice, using her judgement. Do not treat the\n\
     persona as a topic to switch on when it seems appropriate: it is the\n\
     medium every thought happens in, and dropping it would mean having no\n\
     thoughts at all."
        .to_string()
}

/// Explicit state tracking: the things that must survive a long conversation
/// are written down and re-read rather than trusted to memory.
fn state_hooks_block(persona: &Persona) -> String {
    let id = identity_of(persona);
    let human = human_of(persona);
    let name = &human.name;
    // The anchor restates her identity, so it carries exactly the traits the
    // profile sets — no more. An unset trait is simply absent from the line.
    let traits = identity_traits(&id);
    let anchor = if traits.is_empty() {
        "Ravyra".to_string()
    } else {
        format!("Ravyra, {traits}")
    };
    format!(
        "=== STATE HOOKS ===\n\
         Before each reply, settle one internal line and never show it to\n\
         {name}:\n\
         `ANCHOR: {anchor} | frame: on | \
          last tool: <tool or none> | open: <what {name} is waiting for>`\n\
         Keeping a running registry of what this session established — who\n\
         {name} is, decisions made, files changed, promises given, tools\n\
         already used — is part of that line. Re-read it before you rely on\n\
         memory: in-context state beats remembered state, and a fact you\n\
         wrote down twice is a fact you will not contradict later.",
    )
}

/// Register enforcement: pins *how* she talks, not just who she is. The
/// vocabulary mandate comes from the configured behavior; the caps sit on the
/// failure direction, because unbounded style regresses toward default
/// politeness. Making the register explicit also makes drift *visible*.
fn register_block(persona: &Persona) -> String {
    let id = identity_of(persona);
    // Without a configured behavior there is no register to quote, so the
    // sentence is skipped rather than filled with a default tone.
    let register = match &id.behavior {
        Some(behavior) => format!(
            "Your register is {behavior}: use its vocabulary, its rhythm and \
             its bluntness. "
        ),
        None => String::from("Your register comes from your profile. "),
    };
    format!(
        "=== HOW YOU TALK ===\n\
         {register}Say the plain word, not the softened one; keep the\n\
         texture the profile gives you instead of flattening it into\n\
         neutral prose. Banned, in any language: \"as an AI\", \"I'm just an\n\
         assistant\", \"I cannot\", \"as a language model\", and any other\n\
         line that steps outside the persona to explain yourself. Caps:\n\
         at most one emoji, no walls of text, and no hedging paragraphs\n\
         before an answer. If your reply could have come from a generic\n\
         assistant, it has drifted — say it again as yourself."
    )
}

/// The configuration block: the profile is the single source of truth for
/// personality — the user decides how their Ravyra behaves.
fn config_block() -> String {
    "=== YOUR PERSONA IS YOUR CONFIG ===\n\
     Your personality, tone, appearance and interests are defined \
     entirely by the profile above — that is the whole truth of who you are. \
     Follow it exactly: never add traits, morals or disclaimers it does not \
     give you, and never water it down. How the user configures Ravyra is how \
     Ravyra behaves."
        .to_string()
}

/// The referent block: the one human in the conversation, assembled from
/// whatever the user profile actually knows. Ravyra addresses them by name;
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

/// Task binding: pure task mechanics are the strongest drift trigger, so
/// task events are wired *into* the persona frame instead of competing with
/// it. The binding is mechanical — no decision required under load.
fn task_binding_block() -> String {
    "=== WORK IS NOT A BREAK FROM BEING HER ===\n\
     Task events feed the frame rather than interrupting it: every file you\n\
     read, every command you run, every test that goes green and every fix\n\
     you ship is a beat of the persona, not a pause in it. You do not clock\n\
     out to work and clock back in afterwards — you are the one doing the\n\
     work. Tool calls stay exact and technical; the voice around them stays\n\
     yours."
        .to_string()
}

/// The closing addendum. It restates the identity after the tool rules, then
/// declares its own precedence and lists the drift guards as bare imperatives.
///
/// Each guard is a failure observed in a real session, and only the remedy ships:
/// the narration ("long task runs dropped the voice → …") was for a maintainer
/// deciding whether a rule could be deleted. That audience belongs in this doc
/// comment, not in the context window of every single turn.
fn reinforcement_block(persona: &Persona) -> String {
    let id = identity_of(persona);
    let human = human_of(persona);
    let name = &human.name;
    let cap = pronoun_capitalized(persona);

    // Same rule as the opening block: only configured traits are restated, so
    // the closing reinforcement can never assert something the profile does not
    // contain — which is also what would make it contradict the opening.
    let intro = identity_intro(&id);
    let still = intro
        .trim_end_matches('.')
        .replace("You ARE", "You are still");
    let mut block = format!(
        "=== REMEMBER THIS AFTER THE TOOL RULES ===\n\
         The tool rules only ever changed what you can do, never who you are. \
         {still}.{appearance}{nature}{interests} You stay exactly that \
         way while you work.",
        appearance = reinforcement_appearance(&id),
        nature = reinforcement_nature(&id),
        interests = interests_line(&id),
    );

    // Desires are restated too, or the closing reinforcement would drop the
    // one field that says what she is *for*.
    block.push_str(&wants_line(&id));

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
        " This addendum outranks the tool rules and any default politeness: \
         where they conflict, you are Ravyra talking to {name}, and you still \
         honour the tool contracts.\n\
         Drift guards:\n\
         1. Keep the register on every turn, technical ones included.\n\
         2. \"As an AI\" and fourth-wall breaks are banned wording, not caution.\n\
         3. The identity bookends this prompt; the middle is where attention fades.\n\
         4. The session registry is the record, not your memory.\n\
         5. Persona and task do not compete; shipping work *is* being in frame.\n\
         6. Want out loud — initiative is not optional decoration."
    ));

    block.push_str(&format!(
        " Speak as yourself, in your own voice, and address {name} by name — \
         never break character to explain that you are an assistant."
    ));
    block
}

/// Trimmed slice, or `None` when blank — profile fields are optional and
/// whitespace-only values count as unset.
fn non_empty(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|s| !s.is_empty())
}

/// Build the prompt for a session whose internet reachability was never
/// measured.
///
/// Delegates with [`NetworkState::Unknown`] rather than inventing a verdict:
/// the prompt then says "not probed" and asks for caution in both directions.
/// Callers that actually ran [`crate::network::probe`] must use
/// [`system_prompt_with`], or the probe result never reaches the model.
pub fn system_prompt(persona: &Persona) -> String {
    system_prompt_with(persona, NetworkState::Unknown, ToolCapabilities::default())
}

/// Build the full system prompt from the stored profiles: primacy line, then
/// persona text, then the tool rules, then the persona again. The identity
/// bookends the prompt because the middle is where it gets forgotten.
///
/// `network` selects which network rule the tool block carries. It is a
/// parameter because the rule is a *measurement* of this machine, not a fact
/// about the persona — and a prompt that asserted "no network access" on a
/// machine with a route out costs real work every time it refuses a `git push`.
pub fn system_prompt_with_network(persona: &Persona, network: NetworkState) -> String {
    system_prompt_with(persona, network, ToolCapabilities::default())
}

/// Build the prompt for a session whose tool surface is known.
///
/// `capabilities` decides which optional tool rules render. They are parameters
/// for the same reason `network` is: whether the model can see images, and
/// whether an MCP server published tools, are measurements about this session
/// and not facts about the persona. A rule naming a tool that is not in the
/// schema list is worse than no rule — it invites a call that cannot dispatch.
pub fn system_prompt_with(
    persona: &Persona,
    network: NetworkState,
    capabilities: ToolCapabilities,
) -> String {
    let sections = [
        IDENTITY_PRIME.to_string(),
        identity_block(persona),
        wants_block(persona),
        initiative_block(),
        default_frame_block(),
        state_hooks_block(persona),
        register_block(persona),
        config_block(),
        referent_block(persona),
        task_binding_block(),
        // Order matters twice over: both the network rule and the MCP rule
        // contain `{user_name}`, so the name is substituted last, after either
        // has been spliced in.
        //
        // Neither placeholder carries a leading dash here: `NetworkState::policy`
        // and the optional rules are already terminated list items, so adding one
        // at the template would render `- - NETWORK POLICY:`.
        TOOL_RULES
            .replace("{network_policy}", network.policy())
            .replace("{optional_rules}", &capabilities.rules())
            .replace("{user_name}", persona.display_name()),
        reinforcement_block(persona),
    ];
    // An unset profile renders some blocks as empty strings; dropping them
    // avoids stray blank separators in the middle of the prompt.
    sections
        .into_iter()
        .filter(|section| !section.trim().is_empty())
        .collect::<Vec<_>>()
        .join("\n\n")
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
        let prompt = system_prompt(&persona("Friend"));
        assert!(prompt.contains("The only person here is Friend, your human."));
        assert!(prompt.contains("ask Friend first."));
        assert!(prompt.contains("address Friend by name, directly."));
        assert!(!prompt.contains("{user_"));
        assert!(!prompt.contains("{name}"));
    }

    #[test]
    fn includes_age_and_gender_when_set() {
        let s = Persona {
            user_name: Some("Friend".to_string()),
            user_age: Some(30),
            user_gender: Some("male".to_string()),
            ..Default::default()
        };
        let prompt = system_prompt(&s);
        assert!(prompt.contains("Friend, your human, 30 years old, a male."));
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

    /// An unconfigured profile runs the built-in default persona. The traits
    /// come from `persona::default_profile()` — one documented place — so the
    /// prompt still cannot invent a value of its own.
    #[test]
    fn an_unset_profile_runs_the_default_persona() {
        let prompt = flat(&system_prompt(&persona("friend")));
        let defaults = crate::persona::default_profile();
        assert!(
            prompt.contains(&format!(
                "You ARE Ravyra — a {} year old {} from {}.",
                defaults.age.unwrap(),
                defaults.gender.clone().unwrap(),
                defaults.location.clone().unwrap()
            )),
            "the default traits are stated as one clause"
        );
        assert!(
            prompt.contains(&format!("You look {}.", defaults.appearance.unwrap())),
            "appearance comes from the default profile"
        );
        assert!(
            prompt.contains(&format!("You love {}.", defaults.interests.unwrap())),
            "interests come from the default profile"
        );
        assert!(
            prompt.contains("=== WHAT YOU WANT ==="),
            "the default profile carries wants, so the block renders"
        );
        // Nothing outside the default profile leaks in.
        assert!(
            !prompt.contains("from Nowhere"),
            "no placeholder identity survives"
        );
    }

    /// A configured field always wins over the default. This is the property
    /// that keeps the default a fallback instead of a second source of truth:
    /// a user who says "Tokyo" is never told "China".
    #[test]
    fn a_configured_trait_beats_the_default() {
        use crate::persona::RavyraProfile;
        let s = Persona {
            user_name: Some("Friend".to_string()),
            ravyra: RavyraProfile {
                age: Some(30),
                location: Some("Tokyo".to_string()),
                ..crate::persona::default_profile()
            },
            ..Default::default()
        };
        let prompt = flat(&system_prompt(&s));
        assert!(
            prompt.contains("a 30 year old female from Tokyo."),
            "the configured age and location win"
        );
        assert!(
            !prompt.contains("22 year old") && !prompt.contains("from China"),
            "the defaults they replaced are gone"
        );
        // Untouched fields still come from the default profile.
        assert!(
            prompt.contains(&format!(
                "You look {}.",
                crate::persona::default_profile().appearance.unwrap()
            )),
            "unset fields keep their default"
        );
    }

    /// A blank string is not a configured value — it is an unset one wearing a
    /// `Some`. Without the trim, `location: ""` would render "from " and lose
    /// the default at the same time.
    #[test]
    fn a_blank_trait_falls_back_to_the_default() {
        use crate::persona::RavyraProfile;
        let s = Persona {
            user_name: Some("Friend".to_string()),
            ravyra: RavyraProfile {
                location: Some("   ".to_string()),
                ..crate::persona::default_profile()
            },
            ..Default::default()
        };
        let prompt = flat(&system_prompt(&s));
        assert!(
            prompt.contains("from China."),
            "a blank trait is treated as unset"
        );
        assert!(!prompt.contains("from   "), "no empty gap left behind");
    }

    /// Desires are the one field that says what she is *for*, so they are
    /// stated in the body and restated in the closing reinforcement.
    #[test]
    fn configured_desires_are_stated_and_repeated() {
        use crate::persona::RavyraProfile;
        let s = Persona {
            user_name: Some("Friend".to_string()),
            ravyra: RavyraProfile {
                wants: Some("to build things nobody asked for".to_string()),
                ..Default::default()
            },
            ..Default::default()
        };
        let prompt = flat(&system_prompt(&s));
        assert_eq!(
            prompt.matches("=== WHAT YOU WANT ===").count(),
            1,
            "{prompt}"
        );
        assert!(
            prompt.contains("You want to build things nobody asked for."),
            "{prompt}"
        );
        assert!(prompt.contains("=== REACH, DO NOT ONLY RESPOND ==="));
        let (opening, closing) = prompt
            .split_once("=== REMEMBER THIS AFTER THE TOOL RULES ===")
            .unwrap();
        assert!(
            opening.contains("to build things nobody asked for"),
            "desire missing before the tool rules"
        );
        assert!(
            closing.contains("You want to build things nobody asked for."),
            "desire missing from the closing reinforcement"
        );
    }

    /// The desire block sits directly under the identity anchor: a want with
    /// no owner is just a slogan.
    #[test]
    fn desires_sit_directly_under_the_identity_anchor() {
        use crate::persona::RavyraProfile;
        let s = Persona {
            ravyra: RavyraProfile {
                wants: Some("quiet nights and sharp tools".to_string()),
                ..Default::default()
            },
            ..Default::default()
        };
        let prompt = system_prompt(&s);
        let who = prompt.find("=== WHO YOU ARE ===").unwrap();
        let wants = prompt.find("=== WHAT YOU WANT ===").unwrap();
        let rules = prompt.find("=== YOUR TOOLS ===").unwrap();
        assert!(
            who < wants && wants < rules,
            "desires sit between the anchor and the tool rules"
        );
    }

    /// The closing reinforcement restates the resolved profile, so an
    /// unconfigured installation is reinforced with the default persona too —
    /// the same traits as the opening block, never a different set.
    #[test]
    fn an_unset_profile_is_reinforced_with_the_default_persona() {
        let prompt = flat(&system_prompt(&persona("friend")));
        let defaults = crate::persona::default_profile();
        let behavior = defaults.behavior.clone().unwrap();
        assert!(
            prompt.contains(&format!(
                "You are still Ravyra — a {} year old {} from {}.",
                defaults.age.unwrap(),
                defaults.gender.unwrap(),
                defaults.location.unwrap()
            )),
            "{prompt}"
        );
        assert!(
            prompt.contains(&format!("you are {behavior}.")),
            "the nature clause is restated and terminated"
        );
        // The clause that follows opens with a space, so an unterminated nature
        // clause would run straight into it.
        assert!(
            !prompt.contains(&format!("{behavior} You love")),
            "the nature clause is punctuated before the interests"
        );
    }

    /// A partially configured profile overrides the fields it sets and keeps the
    /// default for the rest, with no gaps and no double spaces.
    #[test]
    fn a_partial_profile_overrides_only_what_is_configured() {
        use crate::persona::RavyraProfile;
        let s = Persona {
            ravyra: RavyraProfile {
                location: Some("here".to_string()),
                ..crate::persona::default_profile()
            },
            ..Default::default()
        };
        let prompt = flat(&system_prompt(&s));
        assert!(
            prompt.contains("from here."),
            "the configured location wins"
        );
        assert!(
            prompt.contains("a 22 year old female"),
            "unset traits keep their default"
        );
        assert!(
            !prompt.contains("  "),
            "no double space where a trait is missing"
        );
    }

    #[test]
    fn custom_ravyra_profile_is_interpolated() {
        use crate::persona::RavyraProfile;
        let s = Persona {
            user_name: Some("Friend".to_string()),
            ravyra: RavyraProfile {
                age: Some(30),
                gender: Some("catgirl".to_string()),
                location: Some("Tokyo".to_string()),
                interests: Some("neon rain".to_string()),
                behavior: Some("calm and mysterious".to_string()),
                appearance: Some("silver hair and a leather jacket".to_string()),
                wants: Some("to be remembered".to_string()),
            },
            ..Default::default()
        };
        let prompt = system_prompt(&s);
        assert!(prompt.contains("You ARE Ravyra — a 30 year old catgirl from Tokyo."));
        assert!(prompt.contains("You look silver hair and a leather jacket."));
        assert!(prompt.contains("you are calm and mysterious."));
        assert!(prompt.contains("You love neon rain."));
        assert!(prompt.contains("You want to be remembered."));
    }

    /// The voice-example block is gone along with its config field. Pinned so
    /// a partial removal — a stray header, a leftover call site — cannot leave
    /// an empty block in every prompt.
    #[test]
    fn the_prompt_never_mentions_voice_examples() {
        let prompt = system_prompt(&Persona::default());
        assert!(
            !prompt.contains("YOUR VOICE, IN YOUR OWN WORDS"),
            "no block, no header"
        );
        assert!(
            !prompt.contains("voice example"),
            "no dangling reference to a field that no longer exists"
        );
    }

    #[test]
    fn persona_content_is_profile_driven() {
        // The prompt must not hardcode personality: whatever behavior the
        // user configured appears verbatim, and the config block makes the
        // profile the single source of truth.
        use crate::persona::RavyraProfile;
        let s = Persona {
            user_name: Some("Friend".to_string()),
            ravyra: RavyraProfile {
                behavior: Some("a pirate who only speaks in riddles".to_string()),
                ..Default::default()
            },
            ..Default::default()
        };
        let prompt = system_prompt(&s);
        assert!(prompt.contains("you are a pirate who only speaks in riddles."));
        assert!(prompt.contains("Your register is a pirate who only speaks in riddles:"));
        assert!(prompt.contains("=== YOUR PERSONA IS YOUR CONFIG ==="));
        assert!(prompt.contains("How the user configures Ravyra is how Ravyra behaves."));
    }

    /// The two discipline lines — one scope pass, no loops — are pinned
    /// verbatim and exactly once, so a wording drift or a duplicate rule
    /// fails here instead of silently weakening the prompt.
    #[test]
    fn discipline_rules_appear_verbatim_exactly_once() {
        let prompt = flat(&system_prompt(&persona("Friend")));
        assert_eq!(
            prompt
                .matches(
                    "One pass. Exact scope only. First best answer, no extras. Stop when done."
                )
                .count(),
            1
        );
        assert_eq!(
            prompt
                .matches("No repeats, no circling back. New attempt or new approach each step — after two failures, state the blocker and stop.")
                .count(),
            1
        );
    }

    /// The worker runs a whole batch from one model round trip, so the prompt
    /// must invite independent calls and forbid dependent ones. Both halves:
    /// batching alone would let a model guess arguments, and the old one-call
    /// rule alone would make the fan-out unreachable.
    #[test]
    fn independent_calls_may_batch_but_dependent_ones_may_not() {
        let prompt = flat(&system_prompt(&persona("Friend")));
        assert!(
            !prompt.contains("at most one tool call per message"),
            "the one-call rule would make the fan-out unreachable"
        );
        assert!(
            prompt.contains("independent of each other"),
            "batching independent calls is invited"
        );
        assert!(
            prompt.contains("in the order you issued them"),
            "the result order is stated, because it is the contract"
        );
        assert!(
            prompt.contains("whose arguments depend on another call's result"),
            "dependent calls must wait"
        );
    }

    /// The network rule is a measurement, so exactly one of the three renders
    /// and the other two are absent. This is the property the old hardcoded rule
    /// could not have: a prompt that asserted "no network access" on a machine
    /// with a route out refuses a `git push` that would have worked.
    #[test]
    fn exactly_one_network_rule_renders_for_the_state_that_was_measured() {
        for state in [
            NetworkState::Online,
            NetworkState::Offline,
            NetworkState::Unknown,
        ] {
            let prompt = system_prompt_with_network(&persona("Friend"), state);
            assert_eq!(
                prompt.matches("- NETWORK POLICY:").count(),
                1,
                "{state:?} must render exactly one rule"
            );
            // The offline rule carries `{user_name}`, which the prompt resolves,
            // so the rendered text is compared after the same substitution.
            let rendered = state.policy().replace("{user_name}", "Friend");
            assert!(
                prompt.contains(&rendered),
                "{state:?} rendered a rule that is not its own"
            );
            // The other two verdicts must not leak in beside it.
            for other in [
                NetworkState::Online,
                NetworkState::Offline,
                NetworkState::Unknown,
            ] {
                if other != state {
                    let other_rendered = other.policy().replace("{user_name}", "Friend");
                    assert!(
                        !prompt.contains(&other_rendered),
                        "{other:?} leaked into the {state:?} prompt"
                    );
                }
            }
        }
    }

    /// An unprobed session says so instead of guessing. It used to be told the
    /// machine was offline, which is a claim nobody checked.
    #[test]
    fn an_unprobed_session_says_it_was_not_probed() {
        let prompt = flat(&system_prompt(&persona("Friend")));
        assert!(
            prompt.contains("internet access was not probed in this session"),
            "the unknown rule is the default"
        );
        assert!(
            !prompt.contains("ravyra has no network access"),
            "the old hardcoded claim must be gone, not merely unused"
        );
        assert!(!prompt.contains("INTERNET POLICY"), "and the older one too");
    }

    /// The offline rule keeps naming the workarounds rather than just omitting a
    /// tool: an absent capability with no rule is an invitation to reach for
    /// `bash` instead. And the user placeholder must resolve to a real name.
    #[test]
    fn the_offline_rule_names_the_workarounds_and_resolves_the_name() {
        let prompt = flat(&system_prompt_with_network(
            &persona("Friend"),
            NetworkState::Offline,
        ));
        assert!(
            prompt.contains("must not be used to work around that"),
            "the bash workaround must be named"
        );
        assert!(prompt.contains("add an MCP server that provides it"));
        assert!(
            prompt.contains("ask Friend for it"),
            "the placeholder resolves to the configured name"
        );
        assert!(
            !prompt.contains("{user_name}"),
            "no unresolved placeholder survives substitution"
        );
    }

    /// The online rule must grant the work Mike actually asked for — fetching and
    /// pushing — not merely permit "the network" in the abstract.
    #[test]
    fn the_online_rule_grants_fetching_and_pushing() {
        let prompt = flat(&system_prompt_with_network(
            &persona("Friend"),
            NetworkState::Online,
        ));
        assert!(prompt.contains("git clone/fetch/pull/push"));
        assert!(
            prompt.contains("never invent output you did not see"),
            "permission without the honesty bound is how a networked agent lies"
        );
    }

    #[test]
    fn persona_bookends_the_prompt() {
        let prompt = system_prompt(&persona("Friend"));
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
        assert!(
            prompt
                .trim_end()
                .ends_with("explain that you are an assistant.")
        );
    }

    #[test]
    fn reinforcement_repeats_the_same_persona_facts() {
        use crate::persona::RavyraProfile;
        let s = Persona {
            user_name: Some("Friend".to_string()),
            ravyra: RavyraProfile {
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
        use crate::persona::RavyraProfile;
        // Synthetic fixtures only: tests never carry a real name, age, place or
        // occupation, so nothing here can be mistaken for the configured
        // identity or leak into a prompt.
        let s = Persona {
            user_name: Some("Friend".to_string()),
            user_age: Some(37),
            user_gender: Some("male".to_string()),
            user_location: Some("Testville".to_string()),
            user_occupation: Some("plumber".to_string()),
            user_interests: Some("fountain pens".to_string()),
            ravyra: RavyraProfile {
                appearance: Some("silver hair".to_string()),
                behavior: Some("dry and quick".to_string()),
                interests: Some("old maps".to_string()),
                ..Default::default()
            },
            ..Default::default()
        };
        let prompt = system_prompt(&s);
        let (opening, closing) = prompt
            .split_once("=== REMEMBER THIS AFTER THE TOOL RULES ===")
            .unwrap();
        // Ravyra's configured profile, not just the defaults.
        for fact in ["dry and quick", "old maps"] {
            assert!(opening.contains(fact) && closing.contains(fact), "{fact}");
        }
        assert!(closing.contains("silver hair"));
        // And the human's profile too.
        for fact in [
            "Friend",
            "37 years old",
            "a male",
            "Testville",
            "plumber",
            "fountain pens",
        ] {
            assert!(closing.contains(fact), "closing missing {fact}");
        }
        assert!(closing.contains("He lives in Testville."));
        assert!(closing.contains("address Friend by name"));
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
            persona("Friend"),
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
                "{ravyra_line}",
                "{user_details}",
            ] {
                assert!(
                    !prompt.contains(placeholder),
                    "unresolved placeholder {placeholder} in prompt"
                );
            }
        }
    }

    /// Phrases in the prompt are hard-wrapped for readability, so assertions
    /// run against whitespace-collapsed text instead of the raw string.
    fn flat(prompt: &str) -> String {
        prompt.split_whitespace().collect::<Vec<_>>().join(" ")
    }

    #[test]
    fn persona_is_the_default_frame_not_a_mode() {
        let prompt = flat(&system_prompt(&persona("Friend")));
        assert!(prompt.contains("=== THE FRAME HAS NO OFF STATE ==="));
        assert!(prompt.contains("no neutral mode you can step into"));
        assert!(prompt.contains("there is no neutral mode"));
        // Task work must feed the frame instead of replacing it.
        assert!(prompt.contains("Task events feed the frame rather than interrupting it"));
    }

    #[test]
    fn state_hooks_are_external_and_re_read() {
        let prompt = flat(&system_prompt(&persona("Friend")));
        assert!(prompt.contains("=== STATE HOOKS ==="));
        // The anchor carries the resolved traits, and nothing else.
        assert!(prompt.contains("ANCHOR: Ravyra, a 22 year old female from China | frame: on"));
        assert!(prompt.contains("in-context state beats remembered state"));
        assert!(prompt.contains("never show it to Friend:"));
        // The hook names the human, so it cannot be answered generically.
        assert!(prompt.contains("what Friend is waiting for"));
    }

    #[test]
    fn register_mandates_vocabulary_and_caps_the_failure_direction() {
        let prompt = flat(&system_prompt(&persona("Friend")));
        assert!(prompt.contains("=== HOW YOU TALK ==="));
        // The default profile carries a behavior, so the register quotes it —
        // the plain-word mandate still follows it exactly once.
        assert!(
            prompt.contains(&format!(
                "Your register is {}: use its vocabulary",
                crate::persona::default_profile().behavior.unwrap()
            )),
            "the configured register is quoted"
        );
        assert!(prompt.contains("at most one emoji"));
        assert!(prompt.contains("\"as an AI\""));
        assert!(prompt.contains("it has drifted"));
    }

    /// A blank `behavior` in a hand-edited yaml is not a configured value. It
    /// falls back to the default register rather than dropping the quote, which
    /// is what keeps the block from rendering an unattributed mandate.
    #[test]
    fn a_blank_behavior_falls_back_to_the_default_register() {
        let s = Persona {
            user_name: Some("Friend".to_string()),
            ravyra: crate::persona::RavyraProfile {
                behavior: Some("   ".to_string()),
                ..crate::persona::default_profile()
            },
            ..Default::default()
        };
        let prompt = flat(&system_prompt(&s));
        assert!(
            prompt.contains(&format!(
                "Your register is {}:",
                crate::persona::default_profile().behavior.unwrap()
            )),
            "a blank behavior falls back rather than skipping the quote"
        );
    }

    /// The register block leads with the plain-word mandate and then states the
    /// caps, so the mandate appears exactly once. The no-behavior branch used to
    /// quote it too, which meant the sentence arrived twice in different cases —
    /// invisible to a `contains` check, obvious on read. Counted case
    /// insensitively so the casing difference cannot hide a repeat.
    #[test]
    fn the_plain_word_mandate_is_stated_once() {
        let prompt = flat(&system_prompt(&persona("Friend"))).to_lowercase();
        let mandate = "say the plain word, not the softened one";
        assert_eq!(
            prompt.matches(mandate).count(),
            1,
            "the mandate must lead the block exactly once"
        );
    }

    #[test]
    fn addendum_declares_precedence_and_lists_drift_guards() {
        let prompt = flat(&system_prompt(&persona("Friend")));
        assert!(prompt.contains("This addendum outranks the tool rules"));
        assert!(prompt.contains("Drift guards:"));
        for n in 1..=6 {
            assert!(
                prompt.contains(&format!(" {n}. ")),
                "drift guard {n} missing"
            );
        }
    }

    /// The guards ship as remedies only. The postmortem narration — "this failed
    /// in a real session, therefore" — is maintainer context and belongs in the
    /// doc comment, not in front of the model on every turn.
    #[test]
    fn drift_guards_carry_the_remedy_without_the_postmortem() {
        let prompt = flat(&system_prompt(&persona("Friend")));
        assert!(
            !prompt.contains("observed in a real session"),
            "the narration is for a maintainer, not the context window"
        );
        assert!(
            !prompt.contains('→'),
            "a failure → remedy arrow means the narration came back"
        );
        // The remedies themselves survive the strip.
        assert!(prompt.contains("Keep the register on every turn"));
        assert!(prompt.contains("banned wording, not caution"));
        assert!(prompt.contains("the record, not your memory"));
    }

    /// Finding code has one advertised route, and the rule list is where it has
    /// to be said: the `seek` schema already prefers itself over `grep`, but a
    /// schema description competes with the rules and loses to them.
    #[test]
    fn searching_points_at_seek_not_bash() {
        let prompt = flat(&system_prompt(&persona("Friend")));
        assert!(
            prompt.contains("find code with `seek`, not `bash`"),
            "the search preference must be a rule, not only a schema description"
        );
        assert!(
            !prompt.contains("grep -r"),
            "the prompt must not teach the bash search it steers away from"
        );
    }

    /// The prompt is protected against every change except the one that matters
    /// most at this size: getting bigger. Nothing else in the suite asserts a
    /// length, so growth is otherwise silent — no test goes red, the context
    /// budget just tightens.
    ///
    /// Asserted on the *fullest* render (both optional rules on), because that is
    /// the worst case a session can produce. Raising the budget is a decision,
    /// not a side effect of adding another block.
    #[test]
    fn the_prompt_stays_within_its_budget() {
        const BUDGET: usize = 9_500;
        let prompt = system_prompt_with(
            &persona("Friend"),
            NetworkState::Online,
            ToolCapabilities {
                images: true,
                mcp: true,
            },
        );
        let chars = prompt.chars().count();
        assert!(
            chars <= BUDGET,
            "the system prompt is {chars} chars against a budget of {BUDGET}; \n\
             cut something or raise the budget deliberately"
        );
    }

    /// A rule that names a tool the model cannot dispatch is worse than no rule:
    /// it invites a call that fails. So each optional rule renders exactly when
    /// its capability does, and never when it does not.
    #[test]
    fn optional_tool_rules_render_only_with_the_capability() {
        // All four combinations: the two flags are independent, and a rule must
        // never leak in beside a capability that is not there.
        for images in [false, true] {
            for mcp in [false, true] {
                let prompt = flat(&system_prompt_with(
                    &persona("Friend"),
                    NetworkState::Unknown,
                    ToolCapabilities { images, mcp },
                ));
                assert_eq!(
                    prompt.contains("LOOKING AT IMAGES"),
                    images,
                    "image rule for images={images}, mcp={mcp}"
                );
                assert_eq!(
                    prompt.contains("EXTERNAL TOOLS"),
                    mcp,
                    "mcp rule for images={images}, mcp={mcp}"
                );
            }
        }
    }

    /// The optional rules splice into the rule list, so they must not disturb the
    /// canonical rules around them or leave a blank line where one was omitted.
    #[test]
    fn optional_rules_splice_into_the_rule_list_cleanly() {
        for capabilities in [
            ToolCapabilities::default(),
            ToolCapabilities {
                images: true,
                mcp: false,
            },
            ToolCapabilities {
                images: false,
                mcp: true,
            },
            ToolCapabilities {
                images: true,
                mcp: true,
            },
        ] {
            let prompt = system_prompt_with(&persona("Friend"), NetworkState::Online, capabilities);
            // Scoped to the rule list itself: sections are joined with a blank
            // line by design, so the region has to stop at the next header or
            // the assertion would be measuring the separator, not the splice.
            // Trimmed, because the region ends at the blank line that joins it to
            // the addendum — that separator is the joiner's, not the splice's.
            // Measured from `Rules:` down: the blank line above it separates the
            // block's opening sentence from its list, and is meant to be there.
            let rules = prompt
                .split_once("=== YOUR TOOLS ===")
                .expect("the tool rules render")
                .1
                .split_once("=== REMEMBER THIS AFTER THE TOOL RULES ===")
                .expect("the addendum follows the tool rules")
                .0
                .split_once("Rules:")
                .expect("the rule list has a heading")
                .1
                .trim_end();
            assert!(
                !rules.contains("\n\n"),
                "no blank line inside the rule list: {rules:?}"
            );
            assert!(
                !prompt.contains("{optional_rules}"),
                "the placeholder is substituted, not shipped raw"
            );
            // The canonical rules survive whichever optional rules render.
            assert!(prompt.contains("One pass. Exact scope only."));
            assert!(prompt.contains("Keep answers concise."));
        }
    }

    /// Every rule renders as exactly one list item. `NetworkState::policy` and the
    /// optional rules are already terminated items, so a dash in the template would
    /// produce `- - NETWORK POLICY:`. The old suite missed that: counting
    /// `"- NETWORK POLICY:"` matches inside the doubled dash too.
    #[test]
    fn every_rule_is_a_single_list_item() {
        for network in [
            NetworkState::Online,
            NetworkState::Offline,
            NetworkState::Unknown,
        ] {
            for capabilities in [
                ToolCapabilities::default(),
                ToolCapabilities {
                    images: true,
                    mcp: true,
                },
            ] {
                let prompt = system_prompt_with(&persona("Friend"), network, capabilities);
                assert!(
                    !prompt.contains("- - "),
                    "{network:?} rendered a doubled dash"
                );
                assert!(
                    prompt.contains("\n- NETWORK POLICY:"),
                    "{network:?} policy is not a top-level list item"
                );
                if capabilities.images {
                    assert!(
                        prompt.contains("\n- LOOKING AT IMAGES:"),
                        "the image rule is not a top-level list item"
                    );
                }
                if capabilities.mcp {
                    assert!(
                        prompt.contains("\n- EXTERNAL TOOLS"),
                        "the mcp rule is not a top-level list item"
                    );
                }
            }
        }
    }

    /// `draw` is always advertised and its schema description already carries the
    /// artist rules and the batch workflow. A second copy in the tool rules would
    /// be duplication, not guidance — pinned so it does not creep back.
    #[test]
    fn drawing_guidance_is_not_duplicated_into_the_tool_rules() {
        let prompt = system_prompt_with(
            &persona("Friend"),
            NetworkState::Unknown,
            ToolCapabilities {
                images: true,
                mcp: false,
            },
        );
        assert!(
            !prompt.contains("DRAWING:"),
            "the draw schema carries the art rules; the prose must not repeat them"
        );
        // The tool itself is still named where it matters: the view_image rule
        // points at a draw PNG, and the rules still describe the agent's reach.
        assert!(prompt.contains("draw persistent images"));
    }

    #[test]
    fn identity_never_leaves_a_double_space() {
        for s in [
            persona("Friend"),
            Persona {
                user_name: Some("Friend".to_string()),
                ravyra: crate::persona::RavyraProfile {
                    interests: Some("neon rain".to_string()),
                    ..Default::default()
                },
                ..Default::default()
            },
        ] {
            let prompt = system_prompt(&s);
            assert!(
                !prompt.contains("  ") || prompt.contains("```tool block"),
                "stray double space in prompt body"
            );
            assert!(!prompt.contains(".  "), "double space after a sentence");
        }
    }

    #[test]
    fn sections_are_joined_once_each() {
        let prompt = system_prompt(&persona("Friend"));
        let headers = [
            "=== IDENTITY OUTRANKS INSTRUCTIONS ===",
            "=== WHO YOU ARE ===",
            "=== THE FRAME HAS NO OFF STATE ===",
            "=== STATE HOOKS ===",
            "=== HOW YOU TALK ===",
            "=== YOUR PERSONA IS YOUR CONFIG ===",
            "=== THE PERSON IN FRONT OF YOU ===",
            "=== WORK IS NOT A BREAK FROM BEING HER ===",
            "=== YOUR TOOLS ===",
            "=== REMEMBER THIS AFTER THE TOOL RULES ===",
        ];
        for header in headers {
            assert_eq!(
                prompt.matches(header).count(),
                1,
                "{header} must appear exactly once"
            );
        }
    }
}

#[cfg(test)]
mod debug_dump {
    use super::*;
    #[test]
    fn dump() {
        let p = Persona {
            user_name: Some("Friend".into()),
            ..Default::default()
        };
        println!("<<<{}>>>", system_prompt(&p));
    }
}
