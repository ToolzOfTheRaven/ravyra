//! `ravyra update` — replace the running binary with the newest published
//! release, then start over as that version.
//!
//! # Network policy: the one direct connection
//!
//! Every other byte this harness sends leaves through Tor (`crate::net` and the
//! `internet` tool). The updater is the deliberate exception, and it is worth
//! saying why out loud rather than letting it read as a leak:
//!
//! - Bootstrapping a circuit takes tens of seconds and fails outright in
//!   Offline Mode, so `ravyra update` would be unusable exactly when someone is
//!   troubleshooting a broken install.
//! - GitHub rate-limits Tor exits, so the check would be flaky for reasons the
//!   user cannot act on.
//! - The payload is verified against the release's published `.sha256`, so the
//!   transport is not the only thing between the user and a bad binary.
//!
//! Plain HTTPS to `github.com`, and nothing else.
//!
//! Downloads go through `curl`/`wget` and checksums through `sha256sum`/
//! `shasum` rather than a crate: Cargo resolves offline here, and those are the
//! same tools `install.sh` already requires, so updating and installing cannot
//! drift apart.

use anyhow::{Context, Result, anyhow, bail};
use std::path::{Path, PathBuf};
use std::process::Command;

/// The word that turns `ravyra <word>` into a self-update.
pub const SUBCOMMAND: &str = "update";

/// Where releases are published.
const REPO: &str = "ToolzOfTheRaven/ravyra";

/// True when the first argument is the `update` subcommand.
///
/// Checked before clap sees the arguments, on purpose: `Cli` carries a
/// positional `message`, so `ravyra update` would otherwise parse as the prompt
/// "update" and boot the TUI. Intercepting here keeps that prompt reachable as
/// `ravyra "update"` while the bare word does the useful thing.
pub fn is_update_request(args: &[String]) -> bool {
    matches!(args.first(), Some(first) if first == SUBCOMMAND)
}

/// Which platform is this, and therefore which release asset do we want?
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Platform {
    pub arch: String,
    pub os: String,
}

impl Platform {
    /// Maps the host's vocabulary onto release asset names.
    ///
    /// `x86_64`/`aarch64` are how the releases spell it; `amd64`/`arm64` are
    /// what some kernels and macOS report for the same silicon.
    pub fn detect() -> Result<Self> {
        let os = match std::env::consts::OS {
            "linux" => "linux",
            "macos" => "macos",
            other => bail!("no ravyra release for the operating system '{other}'"),
        };

        let arch = match std::env::consts::ARCH {
            "x86" | "x86_64" => "x86_64",
            "aarch64" => "aarch64",
            other => bail!("no ravyra release for the architecture '{other}'"),
        };

        Ok(Self {
            arch: arch.to_string(),
            os: os.to_string(),
        })
    }

    pub fn asset_name(&self, tag: &str) -> String {
        format!("ravyra-{tag}-{}-{}", self.arch, self.os)
    }
}

/// Is `name` reachable on `PATH`? Checked by looking, not by spawning: this
/// runs on every update, and a probe process per candidate is wasteful.
fn command_exists(name: &str) -> bool {
    match std::env::var("PATH") {
        Ok(path) => std::env::split_paths(&path).any(|dir| dir.join(name).is_file()),
        Err(_) => false,
    }
}

/// The downloaders this supports, mirroring `install.sh`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fetcher {
    Curl,
    Wget,
}

fn fetcher() -> Result<Fetcher> {
    if command_exists("curl") {
        Ok(Fetcher::Curl)
    } else if command_exists("wget") {
        Ok(Fetcher::Wget)
    } else {
        bail!("`ravyra update` needs curl or wget on PATH to download the release")
    }
}

impl Fetcher {
    fn download(self, url: &str, dest: &Path) -> Result<()> {
        let status = match self {
            Fetcher::Curl => Command::new("curl")
                .args(["--fail", "--location", "--silent", "--show-error"])
                .arg("--output")
                .arg(dest)
                .arg(url)
                .status(),
            Fetcher::Wget => Command::new("wget")
                .args(["--quiet"])
                .arg(format!("--output-document={}", dest.display()))
                .arg(url)
                .status(),
        };

        match status {
            Ok(status) if status.success() => Ok(()),
            Ok(status) => bail!(
                "the downloader exited with {} for {url}",
                status.code().unwrap_or(-1)
            ),
            Err(err) => {
                Err(anyhow!(err)).with_context(|| format!("could not run the downloader for {url}"))
            }
        }
    }
}

/// The `Location` of an un-followed redirect, if curl can show us one.
///
/// `wget` cannot suppress redirects this cheaply, so it reports nothing here and
/// the caller falls back to the API.
fn redirect_location(url: &str) -> Option<String> {
    if !command_exists("curl") {
        return None;
    }

    let output = Command::new("curl")
        .args(["--silent", "--head", "--show-error", url])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }

    for line in String::from_utf8_lossy(&output.stdout).lines() {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        if name.trim().eq_ignore_ascii_case("location") {
            let target = value.trim();
            if !target.is_empty() {
                return Some(target.to_string());
            }
        }
    }
    None
}

/// Pulls the tag out of `/owner/repo/releases/tag/v1.2.3`.
fn tag_from_redirect(location: &str) -> Option<String> {
    let (_, tail) = location.rsplit_once("/releases/tag/")?;
    let tag = tail.trim().trim_end_matches('/');
    if tag.is_empty() {
        None
    } else {
        Some(tag.to_string())
    }
}

/// Where a release asset is downloaded from.
fn download_url(repo: &str, tag: &str, asset: &str) -> String {
    format!("https://github.com/{repo}/releases/download/{tag}/{asset}")
}

/// Which release should we install?
///
/// The `releases/latest` redirect answers without touching the API — and so
/// without its per-IP rate limit — with the API as the fallback for downloaders
/// that cannot show a redirect header.
pub fn resolve_latest_tag(repo: &str) -> Result<String> {
    let latest = format!("https://github.com/{repo}/releases/latest");

    if let Some(tag) = redirect_location(&latest)
        .as_deref()
        .and_then(tag_from_redirect)
    {
        return Ok(tag);
    }

    let staging = staging_dir()?;
    let json = staging.join("latest.json");
    fetcher()?.download(&latest, &json).with_context(|| {
        format!("could not reach {latest} — pin a version with `ravyra update --version TAG`")
    })?;

    let text = std::fs::read_to_string(&json).context("reading the release metadata")?;
    let value: serde_json::Value =
        serde_json::from_str(&text).context("parsing the release metadata")?;

    value
        .get("tag_name")
        .and_then(serde_json::Value::as_str)
        .map(str::to_string)
        .context("the releases page carried no tag_name — is the repository public?")
}

/// A scratch directory for this run, cleaned up when we are done with it.
fn staging_dir() -> Result<PathBuf> {
    let dir = std::env::temp_dir().join(format!("ravyra-update-{}", std::process::id()));
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    Ok(dir)
}

/// sha256 of a file, via whichever checksum tool exists.
///
/// `None` when the system has neither, which the caller treats as "cannot
/// verify" rather than "verified" — the difference is reported, not hidden.
fn sha256_of(path: &Path) -> Result<Option<String>> {
    for (tool, args) in [
        ("sha256sum", vec![String::new()]),
        ("shasum", vec!["-a".to_string(), "256".to_string()]),
    ] {
        if !command_exists(tool) {
            continue;
        }

        let mut command = Command::new(tool);
        command.arg(path);
        for arg in args {
            if !arg.is_empty() {
                command.arg(arg);
            }
        }

        if let Ok(output) = command.output()
            && output.status.success()
        {
            let text = String::from_utf8_lossy(&output.stdout);
            // "<hash>  <filename>" — the hash is the first field.
            if let Some(hash) = text.split_whitespace().next() {
                return Ok(Some(hash.to_string()));
            }
        }
    }

    Ok(None)
}

/// The hash the release published for `asset`, if it published one.
fn published_checksum(url: &str, staging: &Path) -> Result<Option<String>> {
    let sidecar = staging.join("asset.sha256");
    if fetcher()?
        .download(&format!("{url}.sha256"), &sidecar)
        .is_err()
    {
        return Ok(None);
    }

    let text = std::fs::read_to_string(&sidecar).context("reading the checksum file")?;
    Ok(text.split_whitespace().next().map(str::to_string))
}

/// Confirms the downloaded binary matches what the release published.
///
/// A mismatch is fatal: this is a binary that runs shell commands on the
/// user's behalf, so "something downloaded" is not good enough. A *missing*
/// checksum is only a warning — that is the publisher's gap, not a corrupted
/// download, and refusing to install over it would strand the user.
fn verify(asset: &Path, url: &str, staging: &Path) -> Result<()> {
    let want = match published_checksum(url, staging)? {
        Some(want) => want,
        None => {
            eprintln!("warning: no checksum published for this asset — skipping verification");
            return Ok(());
        }
    };

    let actual = match sha256_of(asset)? {
        Some(actual) => actual,
        None => {
            eprintln!("warning: no sha256sum/shasum on this system — skipping verification");
            return Ok(());
        }
    };

    if actual != want {
        bail!(
            "checksum mismatch for {}\n       want {want}\n       got  {actual}\n       \
             refusing to install a binary that does not match its release",
            asset
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default()
        );
    }

    println!("checksum ok");
    Ok(())
}

/// Moves `staged` onto `target`, replacing whatever is there.
///
/// A rename, not a write: Linux refuses to open a running executable for
/// writing (`ETXTBSY`), but renaming over the path is fine — the running process
/// keeps its old inode while the path picks up the new file. Staging beside the
/// target also keeps it on the same filesystem, so the rename cannot fail with
/// `EXDEV` halfway through.
fn replace_binary(target: &Path, staged: &Path) -> Result<()> {
    let sibling = target.with_file_name(format!(
        ".{}-{}.new",
        target
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| "ravyra".to_string()),
        std::process::id()
    ));

    match std::fs::rename(staged, &sibling) {
        Ok(()) => {}
        // The staging directory can live on another filesystem. Copy across and
        // keep the *final* step a rename, so replacing the binary is still
        // atomic rather than a half-written file at the target path.
        Err(err) if err.raw_os_error() == Some(libc::EXDEV) => {
            std::fs::copy(staged, &sibling)
                .with_context(|| format!("copying the download beside {}", target.display()))?;
        }
        Err(err) => {
            return Err(anyhow!(err))
                .with_context(|| format!("staging the download beside {}", target.display()));
        }
    }

    make_executable(&sibling)?;

    std::fs::rename(&sibling, target).with_context(|| {
        format!(
            "replacing {} — is it writable by you? (a root-owned install needs \
             `sudo ravyra update` or a reinstall with install.sh)",
            target.display()
        )
    })?;

    Ok(())
}

#[cfg(unix)]
fn make_executable(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let mut perms = std::fs::metadata(path)?.permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(path, perms)
        .with_context(|| format!("making {} executable", path.display()))
}

#[cfg(not(unix))]
fn make_executable(_path: &Path) -> Result<()> {
    Ok(())
}

/// The version this binary was built as, without the release `v` prefix.
fn running_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

/// Strips the release tag's `v` so tags and versions compare.
fn bare_version(tag: &str) -> &str {
    tag.strip_prefix('v').unwrap_or(tag)
}

/// The binary being updated: whatever this process was started as.
fn current_binary() -> Result<PathBuf> {
    std::env::current_exe().context("locating the running binary")
}

/// Downloads, verifies and installs the newest release, then starts over as it.
///
/// Returns the arguments the new process should be started with, so the caller
/// can exec it; `None` when there is nothing to do and the caller should just
/// carry on.
pub fn run(args: &[String], target: &Path) -> Result<Option<Vec<String>>> {
    let platform = Platform::detect()?;
    let tag = resolve_latest_tag(REPO)?;

    if bare_version(&tag) == running_version() {
        println!("already on the latest release ({tag})");
        return Ok(None);
    }

    println!(
        "updating ravyra {} -> {tag} for {} {}",
        running_version(),
        platform.arch,
        platform.os
    );

    let asset = platform.asset_name(&tag);
    let url = download_url(REPO, &tag, &asset);
    let staging = staging_dir()?;
    let staged = staging.join(&asset);

    fetcher()?.download(&url, &staged).with_context(|| {
        format!(
            "no release asset named {asset} — this platform may not have a build yet. \
             Build from source instead: cargo build --release"
        )
    })?;

    verify(&staged, &url, &staging)?;

    replace_binary(target, &staged)?;
    let _ = std::fs::remove_dir_all(&staging);

    println!("installed {tag} at {}", target.display());

    // Everything after `update` belongs to the new process, so `ravyra update
    // --base-url …` keeps working across the swap.
    Ok(Some(args.iter().skip(1).cloned().collect()))
}

/// Starts the freshly installed binary in place of this process.
///
/// `exec` rather than spawn-and-exit: the shell's job, the exit status and the
/// process id all stay the user's, which is what makes `ravyra update && …`
/// behave like any other command.
#[cfg(unix)]
pub fn exec_replaced(target: &Path, args: &[String]) -> Result<()> {
    use std::os::unix::process::CommandExt;

    let mut command = Command::new(target);
    command.args(args);

    let err = command.exec();
    Err(anyhow!(err)).with_context(|| {
        format!(
            "the binary was replaced, but starting {} failed",
            target.display()
        )
    })
}

/// Non-unix hosts have no in-place exec; report the install and let the caller
/// exit so the user can start the new version themselves.
#[cfg(not(unix))]
pub fn exec_replaced(target: &Path, _args: &[String]) -> Result<()> {
    println!(
        "restart ravyra to run the new version at {}",
        target.display()
    );
    Ok(())
}

/// The whole `ravyra update` flow: install the newest release, then become it.
///
/// Returns normally only when there was nothing to do; after a successful swap
/// this process has been replaced and never comes back.
pub fn main_entry(args: &[String]) -> Result<()> {
    // Resolved *before* anything replaces it, and that ordering is the whole
    // point: on Linux `current_exe()` reads /proc/self/exe, which follows the
    // inode this process is running from. Once the swap unlinks that inode the
    // same call reports "… (deleted)" and exec fails with ENOENT. Capture the
    // path while it is still valid — a real update taught me this the hard way.
    let target = current_binary()?;
    match run(args, &target)? {
        None => Ok(()),
        Some(new_args) => exec_replaced(&target, &new_args),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn update_is_only_the_first_word() {
        let args = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();

        assert!(is_update_request(&args(&["update"])));
        assert!(is_update_request(&args(&[
            "update",
            "--base-url",
            "http://x"
        ])));

        // A prompt that merely mentions it is still a prompt.
        assert!(!is_update_request(&args(&["update the readme"])));
        assert!(!is_update_request(&args(&["what is update"])));
        assert!(!is_update_request(&args(&[
            "--base-url",
            "http://x",
            "update"
        ])));
        assert!(!is_update_request(&[]));
    }

    #[test]
    fn asset_names_carry_arch_and_os() {
        let platform = Platform {
            arch: "x86_64".into(),
            os: "linux".into(),
        };
        assert_eq!(platform.asset_name("v0.1.8"), "ravyra-v0.1.8-x86_64-linux");
    }

    /// Every leg of the release matrix, spelled the way the workflow spells it.
    ///
    /// `release.yml` and `install.sh` each build or resolve these names
    /// independently, so a platform that builds but is named differently here
    /// would install as "this platform may not have a build yet". This is the
    /// list that has to move whenever the matrix does.
    ///
    /// Linux only: the macOS legs are gone from `release.yml`. `Platform::detect`
    /// still maps a macOS host to the word `macos` so the failure names the
    /// platform instead of saying "unsupported operating system" — the asset then
    /// resolves to nothing and the user is sent to `cargo build --release`.
    #[test]
    fn every_shipped_platform_resolves_to_its_asset() {
        let cases = [
            ("x86_64", "linux", "ravyra-v0.3.0-x86_64-linux"),
            ("aarch64", "linux", "ravyra-v0.3.0-aarch64-linux"),
        ];

        for (arch, os, expected) in cases {
            let platform = Platform {
                arch: arch.into(),
                os: os.into(),
            };
            assert_eq!(platform.asset_name("v0.3.0"), expected, "{arch}-{os}");
        }
    }

    #[test]
    fn tag_comes_out_of_a_redirect() {
        assert_eq!(
            tag_from_redirect("/ToolzOfTheRaven/ravyra/releases/tag/v0.1.8"),
            Some("v0.1.8".to_string())
        );
        // Absolute and trailing-slash variants both appear in the wild.
        assert_eq!(
            tag_from_redirect("https://github.com/o/r/releases/tag/v1.0.0/"),
            Some("v1.0.0".to_string())
        );
        assert_eq!(tag_from_redirect("/o/r/releases/latest"), None);
        assert_eq!(tag_from_redirect("nonsense"), None);
    }

    #[test]
    fn download_urls_point_at_the_asset() {
        assert_eq!(
            download_url("o/r", "v1.2.3", "ravyra-v1.2.3-x86_64-linux"),
            "https://github.com/o/r/releases/download/v1.2.3/ravyra-v1.2.3-x86_64-linux"
        );
    }

    #[test]
    fn version_comparison_ignores_the_v_prefix() {
        assert_eq!(bare_version("v0.1.8"), "0.1.8");
        assert_eq!(bare_version("0.1.8"), "0.1.8");
        // The two spellings of a version must compare equal; comparing against
        // `running_version()` would make the test depend on the version being
        // built, which is exactly what broke when the binary became 0.1.9.
        assert_eq!(bare_version("v0.1.9"), bare_version("0.1.9"));
    }

    #[test]
    fn replace_binary_swaps_the_target_and_keeps_it_executable() {
        // A distinct directory name: every test in a run shares this process id,
        // so colliding with the sha256 test's scratch dir would be a race.
        let dir = std::env::temp_dir().join(format!("ravyra-replace-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();

        let target = dir.join("ravyra");
        let staged = dir.join("staged");
        std::fs::write(&target, b"old binary").unwrap();
        std::fs::write(&staged, b"new binary").unwrap();

        replace_binary(&target, &staged).expect("replace_binary failed");

        // The target holds the new bytes ...
        assert_eq!(std::fs::read(&target).unwrap(), b"new binary");

        // ... is executable, or the swap installed something unusable ...
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&target).unwrap().permissions().mode();
            assert_eq!(mode & 0o111, 0o111, "the replacement is not executable");
        }

        // ... and no staging file is left littering the install directory.
        assert!(!staged.exists(), "the staged file was left behind");
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| n.ends_with(".new"))
            .collect();
        assert!(leftovers.is_empty(), "staging leftovers: {leftovers:?}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sha256_of_a_known_file() {
        let dir = std::env::temp_dir().join(format!("ravyra-update-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("empty");
        std::fs::write(&path, b"").unwrap();

        // The sha256 of the empty input, which every implementation agrees on.
        let expected = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
        match sha256_of(&path) {
            Ok(Some(actual)) => assert_eq!(actual, expected),
            // No checksum tool on this machine: nothing to compare against.
            Ok(None) => {}
            Err(err) => panic!("sha256_of failed: {err}"),
        }

        let _ = std::fs::remove_dir_all(&dir);
    }
}
