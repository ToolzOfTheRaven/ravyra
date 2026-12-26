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
//! Skills are global: they live under `~/.ravyra/skills/` and nowhere else.
//! The folder is scanned recursively for directories containing `SKILL.md`.
//! Malformed files and skills without a description are skipped with a
//! warning, never fatal: one broken skill must not take the harness down.
//! Name collisions keep the first discovered skill.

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

/// Every `SKILL.md` under `root`, recursing into subdirectories. Symlinked
/// directories are not followed (a skill tree must not be able to escape via a
/// loop), and unreadable directories contribute nothing rather than failing
/// the scan.
fn find_skill_files(root: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(_) => continue,
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_dir() {
                stack.push(path);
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

    let mut name = None;
    let mut description = None;
    let mut disable_model_invocation = false;
    for line in front.lines() {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim();
        match key.trim() {
            "name" if !value.is_empty() => name = Some(value.to_string()),
            "description" if !value.is_empty() => description = Some(value.to_string()),
            "disable-model-invocation" => disable_model_invocation = value == "true",
            _ => {}
        }
    }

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
/// loser.
fn add_skill(skill: Skill, set: &mut SkillSet) {
    if let Some(existing) = set.get(&skill.name) {
        set.warnings.push(format!(
            "skill `{}` skipped: a skill with that name is already loaded (from {})",
            skill.name,
            existing.dir.display()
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
}
