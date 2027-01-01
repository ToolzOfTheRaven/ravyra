//! Tests for the assembled system prompt.
//!
//! The prompt is the one artifact whose shape the model actually sees, so these
//! assertions are about *content*: that the identity bookends survive, that
//! placeholders are interpolated rather than left literal, and that each section
//! header appears exactly once. Split out of `prompt.rs` to keep that file under
//! the size cap AGENTS.md sets; the rationale for the prompt lives there.

use super::*;

/// Test-local stand-ins for the two convenience wrappers that used to be
/// public. Private on purpose: a public `system_prompt` hardcoding
/// `NetworkState::Unknown` is a footgun, because a caller that ran the
/// startup probe and then called it silently drops the measured verdict.
/// Production goes through `system_prompt_with`.
fn system_prompt(persona: &Persona) -> String {
    system_prompt_with(persona, NetworkState::Unknown, ToolCapabilities::default())
}

fn system_prompt_with_network(persona: &Persona, network: NetworkState) -> String {
    system_prompt_with(persona, network, ToolCapabilities::default())
}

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
            .matches("One pass. Exact scope only. First best answer, no extras. Stop when done.")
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

#[test]
fn debug_dump_prints_the_whole_prompt() {
    let p = Persona {
        user_name: Some("Friend".into()),
        ..Default::default()
    };
    println!("<<<{}>>>", system_prompt(&p));
}
