//! Agent skills: directory bundles with a `SKILL.md` contract, discovered at
//! startup and advertised in the system prompt.
//!
//! A skill is a directory containing `SKILL.md`: YAML-ish frontmatter
//! (`name`, `description`, `disable-model-invocation`) followed by markdown
//! instructions, optionally bundling scripts/references/assets resolved
//! relative to the skill directory. Only the name, description and path go
//! into the prompt — the full instructions stay out of context until the model
//! `read`s the file, which is the whole point of the mechanism.
//!
//! The frontmatter reader understands the shapes real-world skill files use:
//! folded/literal block scalars (`description: >` with indented continuation
//! lines — pi's own skills ship them), quoted inline values, and nested maps
//! (`metadata:`) whose indented keys are never mistaken for top-level ones.
//!
//! Skills are global: they live under `~/.ravyra/skills/` and nowhere else.
//! The folder is scanned recursively for directories containing `SKILL.md`.
//! Malformed files and skills without a description are skipped with a
//! warning, never fatal: one broken skill must not take the harness down.
//! Name collisions keep the shallowest skill: a top-level skill beats a copy
//! nested below it, and alphabetical order breaks ties inside one directory.

use std::collections::VecDeque;
use std::fs;
use std::path::{Path, PathBuf};

/// One discovered, validated skill.
#[derive(Debug, Clone)]
pub struct Skill {
    pub name: String,
    pub description: String,
    /// The skill directory (the one containing `SKILL.md`). Bundled files are
    /// resolved relative to it.
    pub dir: PathBuf,
    /// `disable-model-invocation: true` — not advertised in the system
    /// prompt, still invocable via `/skill:<name>`.
    pub disable_model_invocation: bool,
}

impl Skill {
    pub fn skill_md_path(&self) -> PathBuf {
        self.dir.join("SKILL.md")
    }

    /// The skill's instructions: the `SKILL.md` body with the frontmatter
    /// stripped. `/skill:<name>` sends exactly this to the model, and it is
    /// also what the model itself gets when it `read`s the file after a
    /// catalog match — one body, two entry points.
    pub fn instructions(&self) -> Result<String, String> {
        let path = self.skill_md_path();
        let content = fs::read_to_string(&path)
            .map_err(|e| format!("could not read {}: {e}", path.display()))?;
        let body = split_frontmatter(&content)
            .map(|(_, body)| body)
            // No frontmatter cannot happen for a discovered skill, but a
            // hand-edited file that lost its fence still has usable body.
            .unwrap_or(content.as_str());
        Ok(body.trim().to_string())
    }
}

/// A force-loaded skill recovered from a transcript message: the skill name
/// and the full message body (instructions plus any arguments section) the
/// model receives. The TUI renders this as a compact card instead of a wall
/// of instructions in the chat.
#[derive(Debug, Clone, PartialEq)]
pub struct ForcedSkill {
    pub name: String,
    pub body: String,
}

/// Build the user message that force-loads a skill: a fixed marker line the
/// transcript recognizes, then the instructions verbatim, then the user's
/// arguments when given. The marker is the single owned place where the
/// force-load format is spelled out — the parser below and every display
/// path read it from here, never from a scattered copy.
pub fn build_force_load_message(name: &str, dir: &Path, instructions: &str, args: &str) -> String {
    let mut message = format!(
        "[The user force-loaded the skill `{name}` from {}. Follow its instructions.]\n\n{instructions}",
        dir.display()
    );
    if !args.is_empty() {
        message.push_str(&format!("\n\nArguments for this skill: {args}"));
    }
    message
}

/// Recover a force-loaded skill from a message built by
/// [`build_force_load_message`]. `None` for anything else — ordinary user
/// text never parses. Skill names are validated to lowercase letters, digits
/// and hyphens, so the first backtick always ends the name.
pub fn parse_forced_skill(text: &str) -> Option<ForcedSkill> {
    let rest = text.strip_prefix("[The user force-loaded the skill `")?;
    let (name, after_name) = rest.split_once('`')?;
    let body = after_name.split_once("]\n\n")?.1;
    Some(ForcedSkill {
        name: name.to_string(),
        body: body.to_string(),
    })
}

/// The discovery result: usable skills plus non-fatal warnings the caller
/// should surface (`notify::note`).
#[derive(Debug, Clone, Default)]
pub struct SkillSet {
    pub skills: Vec<Skill>,
    pub warnings: Vec<String>,
}

impl SkillSet {
    /// Skills the model may pick up on its own (advertised in the prompt).
    pub fn advertised(&self) -> impl Iterator<Item = &Skill> {
        self.skills
            .iter()
            .filter(|skill| !skill.disable_model_invocation)
    }

    /// Look a skill up by name for `/skill:<name>` (manual invocation also
    /// reaches `disable-model-invocation` skills).
    pub fn get(&self, name: &str) -> Option<&Skill> {
        self.skills.iter().find(|skill| skill.name == name)
    }
}

/// Extract the fields ravyra cares about from the frontmatter text (without
/// the fences). Only top-level keys count: an indented line is the body of a
/// nested map (`metadata:`) or a block scalar, never a key of its own.
fn frontmatter_fields(front: &str) -> (Option<String>, Option<String>, bool) {
    let lines: Vec<&str> = front.lines().collect();
    let mut name = None;
    let mut description = None;
    let mut disable_model_invocation = false;
    let mut index = 0;
    while index < lines.len() {
        let line = lines[index];
        index += 1;
        if line.starts_with([' ', '\t']) {
            continue; // nested map body or block-scalar continuation
        }
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        match key.trim() {
            "name" => name = key_value(&lines, &mut index, value.trim()),
            "description" => description = key_value(&lines, &mut index, value.trim()),
            "disable-model-invocation" => disable_model_invocation = value.trim() == "true",
            _ => {}
        }
    }
    (name, description, disable_model_invocation)
}

/// The value of a top-level key. A block scalar (`>` or `|`, with optional
/// chomping/indent indicators) — or an empty value — takes its content from
/// the following indented lines, joined with spaces; that is the shape
/// real-world skill files use for long descriptions, and the old parser read
/// the bare indicator `>` as the entire description. An inline value is the
/// text itself, unquoted when wrapped in matching quotes.
fn key_value(lines: &[&str], index: &mut usize, inline: &str) -> Option<String> {
    let block = inline.is_empty() || inline.starts_with('>') || inline.starts_with('|');
    if !block {
        return Some(unquote(inline).to_string());
    }
    let mut parts = Vec::new();
    while *index < lines.len() {
        let line = lines[*index];
        if line.trim().is_empty() {
            *index += 1;
            continue;
        }
        if !line.starts_with([' ', '\t']) {
            break;
        }
        parts.push(line.trim());
        *index += 1;
    }
    (!parts.is_empty()).then(|| parts.join(" "))
}

/// Strip one matching pair of surrounding quotes from a frontmatter value.
fn unquote(value: &str) -> &str {
    let bytes = value.as_bytes();
    if bytes.len() >= 2
        && ((bytes[0] == b'"' && bytes[bytes.len() - 1] == b'"')
            || (bytes[0] == b'\'' && bytes[bytes.len() - 1] == b'\''))
    {
        &value[1..value.len() - 1]
    } else {
        value
    }
}

/// Discover every skill under `~/.ravyra/skills` (`home` is the ravyra home),
/// creating the folder on first run if it does not exist.
/// Never fails: a folder that cannot be created or read contributes a warning,
/// not an error.
pub fn discover(home: &Path) -> SkillSet {
    let mut set = SkillSet::default();
    let root = home.join("skills");
    match fs::create_dir_all(&root) {
        Ok(()) => scan_root(&root, &mut set),
        Err(e) => set
            .warnings
            .push(format!("skills: cannot create {}: {e}", root.display())),
    }
    set
}

/// Recursively scan `root` for directories containing `SKILL.md`, adding each
/// valid skill to `set` (first name wins) or a warning otherwise.
fn scan_root(root: &Path, set: &mut SkillSet) {
    for skill_md in find_skill_files(root) {
        match parse_skill_file(&skill_md) {
            Ok(skill) => add_skill(skill, set),
            Err(warning) => set
                .warnings
                .push(format!("{warning} ({})", skill_md.display())),
        }
    }
}

/// Every `SKILL.md` under `root`, breadth-first and alphabetical within each
/// directory. Symlinked directories are not followed (a skill tree must not be
/// able to escape via a loop), and unreadable directories contribute nothing
/// rather than failing the scan.
///
/// The order is part of the contract, not an implementation detail: `add_skill`
/// keeps the first skill on a name collision, and a depth-first walk over
/// `read_dir` hands that decision to the filesystem's listing order — the same
/// tree could load the top-level skill or a nested copy depending on inode
/// layout, which is how this test went red on CI and green on a laptop.
/// Breadth-first makes "shallower wins" true; sorting makes two runs of one
/// tree agree.
fn find_skill_files(root: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut queue: VecDeque<PathBuf> = VecDeque::new();
    queue.push_back(root.to_path_buf());
    while let Some(dir) = queue.pop_front() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        let mut entries: Vec<_> = entries.flatten().collect();
        entries.sort_by_key(|entry| entry.file_name());
        for entry in entries {
            let path = entry.path();
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_dir() {
                queue.push_back(path);
            } else if file_type.is_file() && entry.file_name() == "SKILL.md" {
                found.push(path);
            }
        }
    }
    found
}

/// Parse and validate one `SKILL.md`. The `Err` payload is a human-readable
/// warning (the invariant violated + what was observed), ready to surface.
fn parse_skill_file(path: &Path) -> Result<Skill, String> {
    let content =
        fs::read_to_string(path).map_err(|e| format!("could not read skill file: {e}"))?;
    let (front, _) = split_frontmatter(&content)
        .ok_or_else(|| "no YAML frontmatter block (file must start with ---)".to_string())?;

    let (name, description, disable_model_invocation) = frontmatter_fields(front);

    let name = name.ok_or_else(|| "frontmatter is missing `name`".to_string())?;
    validate_name(&name).map_err(|e| format!("invalid skill name `{name}`: {e}"))?;
    let description =
        description.ok_or_else(|| "frontmatter is missing `description`".to_string())?;
    if description.chars().count() > 1024 {
        return Err(format!(
            "description exceeds 1024 characters ({} found)",
            description.chars().count()
        ));
    }

    let dir = path
        .parent()
        .ok_or_else(|| "SKILL.md has no parent directory".to_string())?;
    Ok(Skill {
        name,
        description,
        dir: dir.to_path_buf(),
        disable_model_invocation,
    })
}

/// Add a skill, keeping the first on a name collision and warning about the
/// loser. Both paths go into the warning: naming only the winner leaves the
/// user knowing a skill vanished but not which one to go delete.
fn add_skill(skill: Skill, set: &mut SkillSet) {
    if let Some(existing) = set.get(&skill.name) {
        set.warnings.push(format!(
            "skill `{}` skipped: a skill with that name is already loaded from {}; ignoring {}",
            skill.name,
            existing.dir.display(),
            skill.skill_md_path().display()
        ));
        return;
    }
    set.skills.push(skill);
}

/// Split leading `---` frontmatter from the body. Returns `None` when the
/// file does not open with a frontmatter block or never closes it.
fn split_frontmatter(content: &str) -> Option<(&str, &str)> {
    let rest = content.strip_prefix("---")?;
    let rest = match rest.strip_prefix("\r\n") {
        Some(r) => r,
        None => rest.strip_prefix('\n')?,
    };
    // frontmatter closes at a line that is exactly `---`
    let mut offset = 0;
    for line in rest.split('\n') {
        if line.trim_end() == "---" {
            let body_start = usize::min(offset + 4, rest.len()); // past the '---' + '\n'
            return Some((rest[..offset].trim_end(), &rest[body_start..]));
        }
        offset += line.len() + 1; // + the '\n' we split on
    }
    None
}

/// Agent Skills name rules: lowercase letters, digits and single hyphens, no
/// leading/trailing/consecutive hyphens, at most 64 characters.
fn validate_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("name is empty".to_string());
    }
    if name.chars().count() > 64 {
        return Err(format!(
            "name exceeds 64 characters ({} found)",
            name.chars().count()
        ));
    }
    if name.starts_with('-') || name.ends_with('-') || name.contains("--") {
        return Err("name has a leading, trailing or doubled hyphen".to_string());
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
    {
        return Err("name may only contain lowercase letters, digits and hyphens".to_string());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_root(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "ravyra-skills-test-{}-{}-{}",
            tag,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_skill(root: &Path, name: &str, description: &str, extra: &str) -> PathBuf {
        let dir = root.join(name);
        fs::create_dir_all(&dir).unwrap();
        let mut content = format!("---\nname: {name}\ndescription: {description}\n");
        if !extra.is_empty() {
            content.push_str(extra);
        }
        content.push_str("---\n\n# Instructions\n\nDo the thing.\n");
        fs::write(dir.join("SKILL.md"), content).unwrap();
        dir
    }

    #[test]
    fn force_load_message_round_trips_through_the_parser() {
        let dir = Path::new("/home/test/.ravyra/skills/godot");
        let message =
            build_force_load_message("godot", dir, "# Godot\n\nRun the editor.", "merge x");
        assert!(
            message.starts_with("[The user force-loaded the skill `godot`"),
            "marker line: {message}"
        );
        let parsed = parse_forced_skill(&message).expect("parses its own output");
        assert_eq!(parsed.name, "godot");
        assert_eq!(
            parsed.body,
            "# Godot\n\nRun the editor.\n\nArguments for this skill: merge x"
        );
    }

    #[test]
    fn force_load_message_without_args_omits_the_args_section() {
        let dir = Path::new("/skills/pdf-tools");
        let message = build_force_load_message("pdf-tools", dir, "Use pdftk.", "");
        assert!(
            !message.contains("Arguments for this skill"),
            "no args, no section: {message}"
        );
        let parsed = parse_forced_skill(&message).expect("parses");
        assert_eq!(parsed.body, "Use pdftk.");
    }

    #[test]
    fn parse_forced_skill_rejects_ordinary_messages() {
        assert!(parse_forced_skill("hello there").is_none());
        assert!(parse_forced_skill("TOOL_RESULT: {\"ok\":true}").is_none());
        // Marker-ish but malformed: no closing bracket separator.
        assert!(parse_forced_skill("[The user force-loaded the skill `x`").is_none());
    }

    #[test]
    fn frontmatter_splits_at_the_closing_fence() {
        let (front, body) = split_frontmatter("---\nname: x\n---\nbody here").unwrap();
        assert_eq!(front, "name: x");
        assert_eq!(body, "body here");
        assert!(split_frontmatter("no fence").is_none());
        assert!(split_frontmatter("---\nunclosed").is_none());
    }

    #[test]
    fn name_validation_follows_the_agent_skills_rules() {
        assert!(validate_name("pdf-tools").is_ok());
        assert!(validate_name("a1").is_ok());
        assert!(validate_name("PDF").is_err());
        assert!(validate_name("-lead").is_err());
        assert!(validate_name("trail-").is_err());
        assert!(validate_name("do--uble").is_err());
        assert!(validate_name(&"x".repeat(65)).is_err());
        assert!(validate_name("with space").is_err());
    }

    #[test]
    fn parse_accepts_valid_minimal_skill_and_reads_the_disable_flag() {
        let root = temp_root("parse");
        let dir = write_skill(&root, "pdf-tools", "Extract text from PDFs.", "");
        let skill = parse_skill_file(&dir.join("SKILL.md")).unwrap();
        assert_eq!(skill.name, "pdf-tools");
        assert!(!skill.disable_model_invocation);
        assert_eq!(skill.dir, dir);
        assert_eq!(skill.skill_md_path(), dir.join("SKILL.md"));

        let dir2 = write_skill(
            &root,
            "manual",
            "Only via command.",
            "disable-model-invocation: true\n",
        );
        let skill2 = parse_skill_file(&dir2.join("SKILL.md")).unwrap();
        assert!(skill2.disable_model_invocation);
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn parse_rejects_missing_name_description_and_bad_names() {
        let root = temp_root("reject");
        let dir = root.join("bad");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("SKILL.md"), "---\nname: Bad_Name\n---\n").unwrap();
        assert!(parse_skill_file(&dir.join("SKILL.md")).is_err());

        fs::write(
            dir.join("SKILL.md"),
            "---\nname: ok-name\n---\nbody without description\n",
        )
        .unwrap();
        assert!(parse_skill_file(&dir.join("SKILL.md")).is_err());
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn discovery_scans_the_skills_folder_recursively_and_reports_collisions() {
        let home = temp_root("discover");
        let skills = home.join("skills");

        write_skill(&skills, "top", "Top-level skill.", "");
        write_skill(
            &skills.join("nested").join("deeper"),
            "nested",
            "Found by recursion.",
            "",
        );
        // same name as `top` in another subdirectory — the first wins
        let clash_dir = skills.join("other").join("top");
        fs::create_dir_all(&clash_dir).unwrap();
        fs::write(
            clash_dir.join("SKILL.md"),
            "---\nname: top\ndescription: Colliding copy.\n---\n",
        )
        .unwrap();

        let set = discover(&home);
        assert_eq!(set.skills.len(), 2);
        assert_eq!(set.get("top").unwrap().description, "Top-level skill.");
        assert!(set.get("nested").is_some());
        assert_eq!(set.warnings.len(), 1);
        assert!(set.warnings[0].contains("top"));
        fs::remove_dir_all(&home).ok();
    }

    #[test]
    fn a_name_tie_inside_one_directory_is_broken_alphabetically() {
        // Depth is not the whole rule: two skills at the same level sharing a
        // name must resolve identically on every filesystem, so the scan sorts
        // each directory. `zzz` is written first on purpose — creation order
        // must not decide this.
        let home = temp_root("tiebreak");
        let skills = home.join("skills");
        for (dir_name, description) in [("zzz", "Written first."), ("aaa", "Written second.")] {
            let dir = skills.join(dir_name);
            fs::create_dir_all(&dir).unwrap();
            fs::write(
                dir.join("SKILL.md"),
                format!("---\nname: dup\ndescription: {description}\n---\n"),
            )
            .unwrap();
        }

        let set = discover(&home);
        assert_eq!(set.skills.len(), 1);
        assert_eq!(
            set.get("dup").unwrap().dir,
            skills.join("aaa"),
            "alphabetically first directory wins: {:?}",
            set.skills
        );
        assert_eq!(set.warnings.len(), 1);
        assert!(
            set.warnings[0].contains("zzz"),
            "names the copy that was dropped: {}",
            set.warnings[0]
        );
        fs::remove_dir_all(&home).ok();
    }

    #[test]
    fn a_missing_skills_folder_is_created_and_is_not_an_error() {
        let home = temp_root("missing");
        let set = discover(&home);
        assert!(set.skills.is_empty());
        assert!(set.warnings.is_empty());
        assert!(
            home.join("skills").is_dir(),
            "the folder is created on startup"
        );
        fs::remove_dir_all(&home).ok();
    }

    #[test]
    fn advertised_filters_out_manual_only_skills() {
        let home = temp_root("advertised");
        let skills = home.join("skills");
        write_skill(&skills, "auto", "Advertised.", "");
        write_skill(
            &skills.join("manual"),
            "manual",
            "Manual only.",
            "disable-model-invocation: true\n",
        );
        let set = discover(&home);
        assert_eq!(set.advertised().count(), 1);
        // manual invocation still resolves both
        assert!(set.get("manual").is_some());
        fs::remove_dir_all(&home).ok();
    }

    #[test]
    fn instructions_strip_frontmatter_and_keep_the_body() {
        let home = temp_root("instructions");
        let skills = home.join("skills");
        write_skill(&skills, "pdf-tools", "Does PDF things.", "");

        let set = discover(&home);
        let skill = set.get("pdf-tools").expect("skill");
        let body = skill.instructions().expect("instructions");
        assert_eq!(body.trim(), "# Instructions\n\nDo the thing.");
        fs::remove_dir_all(&home).ok();
    }

    #[test]
    fn instructions_name_the_file_when_it_vanished() {
        // A skill whose SKILL.md was removed between discovery and use must
        // fail with a path, not a panic.
        let home = temp_root("instructions-missing");
        let skills = home.join("skills");
        write_skill(&skills, "gone", "Gone.", "");
        let set = discover(&home);
        let skill = set.get("gone").expect("skill");
        fs::remove_file(skill.skill_md_path()).expect("remove SKILL.md");

        let error = skill.instructions().expect_err("must fail");
        assert!(error.contains("SKILL.md"), "names the file: {error}");
        fs::remove_dir_all(&home).ok();
    }

    #[test]
    fn folded_block_descriptions_and_nested_keys_parse() {
        // The real-world shape (pi's godot skill): a nested `metadata:` map
        // and a folded `description: >` block. The old parser read the bare
        // indicator `>` as the entire description, so the skill was
        // advertised with the text ">" and routed to nothing.
        let home = temp_root("folded");
        let dir = home.join("skills").join("godot");
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("SKILL.md"),
            "---\nname: godot\nmetadata:\n  author: someone\n  version: \"1.0\"\n\
             description: >\n  Develop, run, test, and ship games with Godot Engine 4.x\n\
             \x20 using GDScript, headless or not.\n---\n\n# Godot\n",
        )
        .unwrap();

        let set = discover(&home);
        let skill = set.get("godot").expect("godot skill");
        assert_eq!(
            skill.description,
            "Develop, run, test, and ship games with Godot Engine 4.x using GDScript, headless or not."
        );
        assert!(
            !skill.description.contains('>'),
            "no stray block indicator: {:?}",
            skill.description
        );
        fs::remove_dir_all(&home).ok();
    }

    #[test]
    fn quoted_inline_descriptions_are_unquoted() {
        let home = temp_root("quoted");
        let skills = home.join("skills");
        write_skill(&skills, "pdf-tools", "\"Does PDF things.\"", "");
        let set = discover(&home);
        let skill = set.get("pdf-tools").expect("skill");
        assert_eq!(skill.description, "Does PDF things.");
        fs::remove_dir_all(&home).ok();
    }
}
