//! Working-directory branch detection, and the throttle that keeps the status
//! bar honest about it.

use std::path::Path;
use std::time::Duration;
use std::time::Instant;

use super::App;

/// How long a detected branch is trusted before it is read again.
///
/// The bar redraws at ~30 fps and detection shells out to `git`, so reading it
/// per frame would spawn a process sixty times a second to answer a question
/// that changes about once an hour. A second is quick enough that a rename
/// reads as live, and cheap enough to run for the life of the session.
const REFRESH_INTERVAL: Duration = Duration::from_secs(1);

/// Current git branch of a directory, if it is a repo with a checkout.
pub(super) fn detect_git_branch(workdir: &Path) -> Option<String> {
    let output = std::process::Command::new("git")
        .args(["rev-parse", "--abbrev-ref", "HEAD"])
        .current_dir(workdir)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let branch = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (!branch.is_empty()).then_some(branch)
}

impl App {
    /// Read the branch now, restart the throttle clock, and report whether the
    /// label moved.
    ///
    /// The turn boundary calls this directly: a message sent is the moment the
    /// user is looking at the bar, so the label should not be a second behind.
    pub(super) fn resync_git_branch(&mut self) -> bool {
        self.git_branch_checked = Instant::now();
        let current = detect_git_branch(&self.workdir);
        let changed = current != self.git_branch;
        self.git_branch = current;
        changed
    }

    /// Re-read the branch once the throttle allows, reporting whether the label
    /// changed so the render loop can mark the frame dirty.
    ///
    /// A branch moves outside the TUI without announcing itself — a rename in
    /// another terminal, a checkout from a script, a tool call this session made
    /// — and the loop hears nothing about any of them. Without this the bar keeps
    /// naming the branch that was current when the session started.
    pub fn refresh_git_branch(&mut self) -> bool {
        if self.git_branch_checked.elapsed() < REFRESH_INTERVAL {
            return false;
        }
        self.resync_git_branch()
    }
}

#[cfg(test)]
mod tests {
    use super::App;
    use std::path::Path;
    use std::path::PathBuf;

    /// Run a git command in `repo`, failing the test loudly if it will not run.
    fn git(repo: &Path, args: &[&str]) {
        let run = std::process::Command::new("git")
            .args(args)
            .current_dir(repo)
            .output()
            .expect("git available");
        assert!(
            run.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&run.stderr)
        );
    }

    /// A throwaway repo sitting on `main`, torn down by the caller.
    fn repo_on_main(tag: &str) -> PathBuf {
        let repo = std::env::temp_dir().join(format!("ravyra-branch-test-{tag}"));
        let _ = std::fs::remove_dir_all(&repo);
        std::fs::create_dir_all(&repo).expect("temp repo dir");
        git(&repo, &["init", "-q", "."]);
        git(&repo, &["symbolic-ref", "HEAD", "refs/heads/main"]);
        git(
            &repo,
            &[
                "-c",
                "user.email=test@example.com",
                "-c",
                "user.name=test",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "init",
            ],
        );
        repo
    }

    fn app_in(repo: &Path) -> App {
        App::new(
            "test-model".to_string(),
            "http://127.0.0.1:8080/v1".to_string(),
            ravyra_infrastructure::models::ThinkingMode::Off,
            repo.to_path_buf(),
            PathBuf::from("/tmp/.ravyra"),
            None,
        )
    }

    /// The reported bug: a branch renamed mid-session has to reach the bar.
    #[test]
    fn a_renamed_branch_is_picked_up() {
        let repo = repo_on_main("rename");
        let mut app = app_in(&repo);
        assert_eq!(app.git_branch.as_deref(), Some("main"));

        git(&repo, &["branch", "-m", "main", "feature"]);

        assert!(app.resync_git_branch(), "the rename went unnoticed");
        assert_eq!(app.git_branch.as_deref(), Some("feature"));

        let _ = std::fs::remove_dir_all(&repo);
    }

    /// The throttle is what makes an always-on refresh affordable: a resync
    /// restarts the clock, so the next loop tick must stay quiet.
    #[test]
    fn the_throttle_holds_the_refresh_back() {
        let repo = repo_on_main("throttle");
        let mut app = app_in(&repo);

        app.resync_git_branch();
        assert!(!app.refresh_git_branch(), "refreshed inside the interval");

        let _ = std::fs::remove_dir_all(&repo);
    }

    /// A directory that is not a repo must read as "no branch", not as an error
    /// or a stale name carried over from somewhere else.
    #[test]
    fn a_plain_directory_has_no_branch() {
        let dir =
            std::env::temp_dir().join(format!("ravyra-branch-test-plain-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");

        let mut app = app_in(&dir);
        assert_eq!(app.git_branch, None);
        assert!(
            !app.resync_git_branch(),
            "nothing changed, so nothing moved"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
