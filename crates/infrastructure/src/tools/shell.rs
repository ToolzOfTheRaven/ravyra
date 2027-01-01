//! Platform shell runtime and command translation.
//!
//! The `bash` tool is intentionally named and shaped around a Unix shell, but
//! the harness can run on Windows too. This module is the compatibility layer:
//! it keeps the tool contract stable while isolating *how* a command is run
//! (program, arguments, quoting, cwd/pwd capture script, process-tree
//! termination) and *how* common Unix commands are mapped to Windows
//! equivalents.
//!
//! Hexagonal fit: tool dispatch/orchestration stays in `bash.rs`; this module is
//! an infrastructure-side adapter for the host operating system. No domain or
//! application code depends on platform shell details.

use anyhow::{Context, Result};
use std::path::Path;
#[cfg(windows)]
use std::process::Stdio;

/// A shell command prepared for the host platform.
#[derive(Clone, Debug)]
pub struct PreparedCommand {
    pub program: String,
    pub args: Vec<String>,
    pub display_name: &'static str,
}

/// Prepare the host shell program/args for executing `script`.
pub fn prepare(script: &str) -> PreparedCommand {
    #[cfg(windows)]
    {
        prepare_powershell("powershell.exe", script)
    }
    #[cfg(not(windows))]
    {
        // Test/compat override: lets us exercise the PowerShell path on Linux
        // when a real `pwsh` binary is available (used by tests; no-op otherwise).
        if let Ok(program) = std::env::var("RAVYRA_SHELL_PROGRAM") {
            if !program.is_empty() && program != "bash" {
                return prepare_powershell(&program, script);
            }
        }
        PreparedCommand {
            program: "bash".to_string(),
            args: vec!["-c".to_string(), script.to_string()],
            display_name: "bash",
        }
    }
}

fn prepare_powershell(program: &str, script: &str) -> PreparedCommand {
    PreparedCommand {
        program: program.to_string(),
        args: vec![
            "-NoProfile".to_string(),
            "-NonInteractive".to_string(),
            "-ExecutionPolicy".to_string(),
            "Bypass".to_string(),
            "-Command".to_string(),
            script.to_string(),
        ],
        display_name: "powershell",
    }
}

/// Translate a tool command into the host shell's expected syntax.
///
/// On Unix this is identity. On Windows we apply a conservative, rule-based
/// translation for common Unix commands so existing agent habits ("ls", "cat",
/// "pwd", "rm -rf", ...) work without changing the tool contract. Unknown
/// commands are passed through unchanged.
pub fn translate_command(command: &str) -> String {
    #[cfg(windows)]
    {
        translate_windows_command(command)
    }
    #[cfg(not(windows))]
    {
        // Test/compat override (see `prepare`).
        if std::env::var("RAVYRA_SHELL_PROGRAM")
            .ok()
            .as_deref()
            .is_some_and(|p| !p.is_empty() && p != "bash")
        {
            return translate_windows_command(command);
        }
        command.to_string()
    }
}

/// Quote a filesystem path/value for inclusion in the host shell script.
pub fn quote(value: &str) -> String {
    #[cfg(windows)]
    {
        quote_powershell(value)
    }
    #[cfg(not(windows))]
    {
        if std::env::var("RAVYRA_SHELL_PROGRAM")
            .ok()
            .as_deref()
            .is_some_and(|p| !p.is_empty() && p != "bash")
        {
            return quote_powershell(value);
        }
        quote_posix(value)
    }
}

/// Build the per-call script: persistent-cwd preamble, the command, and
/// (foreground only) a trailing pwd capture.
pub fn build_script(
    cwd: &str,
    workdir: &str,
    command: &str,
    pwd_file: Option<&Path>,
) -> Result<String> {
    #[cfg(windows)]
    {
        build_windows_script(cwd, workdir, command, pwd_file)
    }
    #[cfg(not(windows))]
    {
        if std::env::var("RAVYRA_SHELL_PROGRAM")
            .ok()
            .as_deref()
            .is_some_and(|p| !p.is_empty() && p != "bash")
        {
            return build_windows_script(cwd, workdir, command, pwd_file);
        }
        build_posix_script(cwd, workdir, command, pwd_file)
    }
}

/// Configure a std `Command` so its whole process tree can be terminated.
pub fn configure_process_group(command: &mut std::process::Command) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // CREATE_NEW_PROCESS_GROUP (0x00000200) lets us send CTRL_BREAK later;
        // it also keeps the child isolated from the console's ctrl-c.
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        command.creation_flags(CREATE_NEW_PROCESS_GROUP);
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = command;
    }
}

/// Configure a tokio `Command` so its whole process tree can be terminated.
pub fn configure_process_group_tokio(command: &mut tokio::process::Command) {
    #[cfg(unix)]
    {
        command.process_group(0);
    }
    #[cfg(windows)]
    {
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        command.creation_flags(CREATE_NEW_PROCESS_GROUP);
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = command;
    }
}

/// Kill a spawned child and its descendants.
pub fn kill_process_tree(child: &mut std::process::Child) {
    #[cfg(unix)]
    {
        let _ = signal_process_group(child.id() as i32, libc::SIGTERM);
        let _ = child.kill();
        let _ = child.wait();
    }
    #[cfg(windows)]
    {
        let pid = child.id();
        // /T kills the child tree, /F forces termination. This is available on
        // stock Windows and avoids adding a windows-sys dependency.
        let _ = std::process::Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        let _ = child.kill();
        let _ = child.wait();
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = child.kill();
        let _ = child.wait();
    }
}

/// Best-effort graceful stop for a tokio child tree (timeout/cancel path).
pub async fn terminate_process_tree_tokio(child: &mut tokio::process::Child) {
    #[cfg(unix)]
    {
        if let Some(pid) = child.id() {
            let _ = signal_process_group(pid as i32, libc::SIGTERM);
        }
    }
    #[cfg(windows)]
    {
        if let Some(pid) = child.id() {
            let _ = tokio::process::Command::new("taskkill")
                .args(["/PID", &pid.to_string(), "/T"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .await;
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = child;
    }
}

/// Force-kill a tokio child tree. Returns whether we consider the kill issued.
pub async fn kill_process_tree_tokio_hard(
    child: &mut tokio::process::Child,
) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        let Some(pid) = child.id() else {
            return Ok(());
        };
        match signal_process_group(pid as i32, libc::SIGKILL) {
            Ok(()) => Ok(()),
            Err(e) if e.raw_os_error() == Some(libc::ESRCH) => Ok(()),
            Err(e) => Err(e),
        }
    }
    #[cfg(windows)]
    {
        let Some(pid) = child.id() else {
            return Ok(());
        };
        let status = tokio::process::Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await?;
        if status.success() {
            Ok(())
        } else {
            // The process may already be gone; treat as best-effort.
            Ok(())
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = child;
        Ok(())
    }
}

#[cfg(unix)]
pub(crate) fn signal_process_group(pgid: i32, signal: libc::c_int) -> std::io::Result<()> {
    // SAFETY: `kill` is async-signal-safe and takes only plain integers; a
    // negative pgid signals the group, which is exactly the intent here.
    let rc = unsafe { libc::kill(-pgid, signal) };
    if rc == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

fn quote_posix(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

fn quote_powershell(s: &str) -> String {
    // Single quotes are literal in PowerShell; escape by doubling them.
    format!("'{}'", s.replace('\'', "''"))
}

fn build_posix_script(
    cwd: &str,
    workdir: &str,
    command: &str,
    pwd_file: Option<&Path>,
) -> Result<String> {
    let preamble = format!(
        "cd {} || cd {} || exit 127",
        quote_posix(cwd),
        quote_posix(workdir)
    );
    let mut script = format!("{preamble}\n{command}");
    if let Some(path) = pwd_file {
        let path = path
            .to_str()
            .context("the pwd capture path is not valid UTF-8")?;
        script.push_str(&format!(
            "\n__rc=$?; pwd > {} 2>/dev/null; exit $__rc",
            quote_posix(path)
        ));
    }
    Ok(script)
}

fn build_windows_script(
    cwd: &str,
    workdir: &str,
    command: &str,
    pwd_file: Option<&Path>,
) -> Result<String> {
    // Keep behavior aligned with Unix: prefer persistent cwd, fall back to
    // workdir, fail with exit 127 if neither works.
    let preamble = format!(
        "$ErrorActionPreference = 'Continue'; \
         try {{ Set-Location -LiteralPath {} }} catch {{ \
           try {{ Set-Location -LiteralPath {} }} catch {{ exit 127 }} \
         }}",
        quote_powershell(cwd),
        quote_powershell(workdir)
    );
    let mut script = format!("{preamble}\n{command}");
    if let Some(path) = pwd_file {
        let path = path
            .to_str()
            .context("the pwd capture path is not valid UTF-8")?;
        // Persist cwd like the Unix script does, even when the command failed.
        script.push_str(&format!(
            "\n$__rc = $LASTEXITCODE; \
             if ($null -eq $__rc) {{ $__rc = if ($?) {{ 0 }} else {{ 1 }} }}; \
             try {{ (Get-Location).Path | Out-File -LiteralPath {} -Encoding utf8 }} catch {{}}; \
             exit $__rc",
            quote_powershell(path)
        ));
    }
    Ok(script)
}

fn translate_windows_command(command: &str) -> String {
    // Split conservatively on command separators while preserving them.
    // This handles common agent output like "cd foo && ls -la && cat a.txt".
    let mut out = String::with_capacity(command.len() + 16);
    let mut token = String::new();
    let chars: Vec<char> = command.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        let next = chars.get(i + 1).copied();
        let is_sep = (c == '&' && next == Some('&'))
            || (c == '|' && next == Some('|'))
            || c == ';'
            || c == '\n';
        if is_sep {
            out.push_str(&translate_windows_segment(token.trim()));
            out.push(c);
            if (c == '&' || c == '|') && next == Some(c) {
                out.push(c);
                i += 2;
            } else {
                i += 1;
            }
            // Preserve a single following space for readability.
            if chars.get(i) == Some(&' ') {
                out.push(' ');
                i += 1;
            }
            token.clear();
            continue;
        }
        token.push(c);
        i += 1;
    }
    if !token.trim().is_empty() {
        out.push_str(&translate_windows_segment(token.trim()));
    } else if out.is_empty() {
        return command.to_string();
    }
    out
}

fn translate_windows_segment(segment: &str) -> String {
    if segment.is_empty() {
        return String::new();
    }
    let parts = split_shell_words(segment);
    if parts.is_empty() {
        return segment.to_string();
    }
    let cmd = parts[0].as_str();
    let rest = &parts[1..];
    match cmd {
        "pwd" => "(Get-Location).Path".to_string(),
        "ls" => translate_ls(rest),
        "cat" => {
            if rest.is_empty() {
                "Get-Content -Raw".to_string()
            } else {
                format!("Get-Content -Raw -- {}", join_args_ps(rest))
            }
        }
        "clear" => "Clear-Host".to_string(),
        "which" | "command" if cmd == "which" || rest.first().map(String::as_str) == Some("-v") => {
            let name = if cmd == "which" {
                rest.first()
            } else {
                rest.get(1)
            };
            match name {
                Some(name) => format!(
                    "Get-Command {} | Select-Object -ExpandProperty Source",
                    quote_powershell(name)
                ),
                None => segment.to_string(),
            }
        }
        "echo" => format!("Write-Output {}", join_args_ps(rest)),
        "mkdir" => translate_mkdir(rest),
        "rm" => translate_rm(rest),
        "cp" => format!("Copy-Item {}", join_args_ps(rest)),
        "mv" => format!("Move-Item {}", join_args_ps(rest)),
        "touch" => translate_touch(rest),
        "grep" => translate_grep(rest),
        "find" => translate_find(rest),
        "sleep" => translate_sleep(rest),
        "export" => translate_export(segment),
        "env" => "Get-ChildItem Env:".to_string(),
        "true" => "$true".to_string(),
        "false" => "$false; exit 1".to_string(),
        // Common git/cargo/python/curl commands are already cross-platform.
        _ => segment.to_string(),
    }
}

fn translate_ls(args: &[String]) -> String {
    let mut paths: Vec<String> = Vec::new();
    let mut all = false;
    let mut long = false;
    for arg in args {
        match arg.as_str() {
            "-a" | "-A" | "--all" | "-la" | "-al" => {
                all = true;
                if arg.contains('l') {
                    long = true;
                }
            }
            "-l" | "-ll" => long = true,
            s if s.starts_with('-') => {
                // Unknown flag: keep behavior predictable by passing through.
                return format!("ls {}", join_args_ps(args));
            }
            _ => paths.push(arg.clone()),
        }
    }
    let mut cmd = String::from("Get-ChildItem");
    if all {
        cmd.push_str(" -Force");
    }
    if !paths.is_empty() {
        cmd.push_str(" -- ");
        cmd.push_str(&join_args_ps(&paths));
    }
    if long {
        cmd.push_str(" | Format-Table -AutoSize Mode,Length,LastWriteTime,Name");
    }
    cmd
}

fn translate_mkdir(args: &[String]) -> String {
    let mut paths = Vec::new();
    let mut force = false;
    for arg in args {
        match arg.as_str() {
            "-p" | "-pP" => force = true,
            s if s.starts_with('-') => return format!("mkdir {}", join_args_ps(args)),
            _ => paths.push(arg.clone()),
        }
    }
    if paths.is_empty() {
        return "mkdir".to_string();
    }
    if force {
        format!(
            "{}",
            paths
                .iter()
                .map(|p| format!(
                    "New-Item -ItemType Directory -Force -Path {}",
                    quote_powershell(p)
                ))
                .collect::<Vec<_>>()
                .join("; ")
        )
    } else {
        format!("New-Item -ItemType Directory -- {}", join_args_ps(&paths))
    }
}

fn translate_rm(args: &[String]) -> String {
    let mut paths = Vec::new();
    let mut recurse = false;
    let mut force = false;
    for arg in args {
        match arg.as_str() {
            "-r" | "-R" | "-rf" | "-fr" | "-rfR" => {
                recurse = true;
                force = arg.contains('f');
            }
            "-f" => force = true,
            s if s.starts_with('-') => return format!("rm {}", join_args_ps(args)),
            _ => paths.push(arg.clone()),
        }
    }
    if paths.is_empty() {
        return "Remove-Item".to_string();
    }
    let mut cmd = String::from("Remove-Item");
    if recurse {
        cmd.push_str(" -Recurse");
    }
    if force {
        cmd.push_str(" -Force");
    }
    cmd.push_str(" -- ");
    cmd.push_str(&join_args_ps(&paths));
    cmd
}

fn translate_touch(args: &[String]) -> String {
    if args.is_empty() {
        return "New-Item -ItemType File".to_string();
    }
    args.iter()
        .map(|p| {
            format!(
                "if (Test-Path -LiteralPath {p}) {{ (Get-Item -LiteralPath {p}).LastWriteTime = Get-Date }} else {{ New-Item -ItemType File -Path {p} | Out-Null }}",
                p = quote_powershell(p)
            )
        })
        .collect::<Vec<_>>()
        .join("; ")
}

fn translate_grep(args: &[String]) -> String {
    // Common form: grep -R "pat" path
    if args.len() >= 2 {
        let mut recursive = false;
        let mut pattern = None;
        let mut paths = Vec::new();
        let mut i = 0;
        while i < args.len() {
            match args[i].as_str() {
                "-R" | "-r" | "-n" | "-Rn" | "-nR" => {
                    recursive = args[i].contains('r') || args[i].contains('R') || recursive;
                    i += 1;
                }
                s if s.starts_with('-') => return format!("grep {}", join_args_ps(args)),
                s => {
                    if pattern.is_none() {
                        pattern = Some(s.to_string());
                    } else {
                        paths.push(s.to_string());
                    }
                    i += 1;
                }
            }
        }
        if let Some(pattern) = pattern {
            let path = if paths.is_empty() {
                ".".to_string()
            } else {
                paths.join(",")
            };
            if recursive {
                return format!(
                    "Get-ChildItem -Recurse -File -Path {} | Select-String -Pattern {}",
                    quote_powershell(&path),
                    quote_powershell(&pattern)
                );
            }
            return format!(
                "Select-String -Path {} -Pattern {}",
                quote_powershell(&path),
                quote_powershell(&pattern)
            );
        }
    }
    format!("grep {}", join_args_ps(args))
}

fn translate_find(args: &[String]) -> String {
    // Common form: find . -name '*.rs'
    if args.len() >= 3 && args[1] == "-name" {
        return format!(
            "Get-ChildItem -Recurse -Path {} -Filter {}",
            quote_powershell(&args[0]),
            quote_powershell(&args[2])
        );
    }
    format!("find {}", join_args_ps(args))
}

fn translate_sleep(args: &[String]) -> String {
    if let Some(secs) = args.first() {
        if secs.chars().all(|c| c.is_ascii_digit()) {
            return format!("Start-Sleep -Seconds {secs}");
        }
    }
    format!("sleep {}", join_args_ps(args))
}

fn translate_export(segment: &str) -> String {
    // export NAME=value
    let rest = segment.trim_start_matches("export").trim();
    if let Some((name, value)) = rest.split_once('=') {
        let name = name.trim();
        if !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            return format!("$env:{} = {}", name, quote_powershell(value.trim()));
        }
    }
    segment.to_string()
}

fn split_shell_words(input: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut chars = input.chars().peekable();
    let mut quote: Option<char> = None;
    while let Some(c) = chars.next() {
        match quote {
            Some(q) => {
                if c == q {
                    quote = None;
                } else {
                    cur.push(c);
                }
            }
            None => match c {
                '\'' | '"' => quote = Some(c),
                c if c.is_whitespace() => {
                    if !cur.is_empty() {
                        out.push(std::mem::take(&mut cur));
                    }
                }
                _ => cur.push(c),
            },
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn join_args_ps(args: &[String]) -> String {
    args.iter()
        .map(|a| {
            if a.chars()
                .all(|c| c.is_ascii_alphanumeric() || "-_./\\:*?@=+,".contains(c))
            {
                a.clone()
            } else {
                quote_powershell(a)
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn translate_unix_identity_on_non_windows() {
        #[cfg(not(windows))]
        {
            let cmd = "ls -la && cat foo.txt";
            assert_eq!(translate_command(cmd), cmd);
        }
    }

    #[test]
    fn posix_quote_escapes_single_quotes() {
        assert_eq!(quote_posix("a'b"), "'a'\\''b'");
    }

    #[cfg(windows)]
    #[test]
    fn windows_translates_common_commands() {
        assert_eq!(translate_command("pwd"), "(Get-Location).Path");
        assert!(translate_command("ls -la").contains("Get-ChildItem"));
        assert!(translate_command("cat foo.txt").contains("Get-Content"));
        assert!(translate_command("rm -rf target").contains("Remove-Item"));
        assert!(translate_command("mkdir -p src/a").contains("New-Item"));
    }

    #[cfg(windows)]
    #[test]
    fn windows_preserves_separators() {
        let out = translate_command("cd src && ls -la; pwd");
        assert!(out.contains("&&"));
        assert!(out.contains(';'));
        assert!(out.contains("Get-ChildItem"));
        assert!(out.contains("(Get-Location).Path"));
    }

    #[test]
    fn powershell_translation_maps_common_commands() {
        // Pure translation checks (no pwsh binary needed).
        assert_eq!(translate_windows_command("pwd"), "(Get-Location).Path");
        let ls = translate_windows_command("ls -la src");
        assert!(ls.contains("Get-ChildItem"));
        assert!(ls.contains("-Force"));
        let cat = translate_windows_command("cat foo.txt");
        assert!(cat.contains("Get-Content"));
        let rm = translate_windows_command("rm -rf target");
        assert!(rm.contains("Remove-Item -Recurse -Force"));
        let mkdir = translate_windows_command("mkdir -p a/b");
        assert!(mkdir.contains("New-Item -ItemType Directory -Force"));
        let chained = translate_windows_command("cd src && ls && pwd");
        assert!(chained.contains("&&"));
        assert!(chained.contains("Get-ChildItem"));
        assert!(chained.contains("(Get-Location).Path"));
    }

    #[test]
    fn powershell_script_preserves_cwd_capture() {
        let script = build_windows_script(
            "/tmp/a",
            "/tmp/b",
            "Write-Output hi",
            Some(Path::new("/tmp/pwd.txt")),
        )
        .unwrap();
        assert!(script.contains("Set-Location -LiteralPath"));
        assert!(script.contains("Get-Location"));
        assert!(script.contains("Out-File -LiteralPath"));
        assert!(script.contains("Write-Output hi"));
    }

    #[tokio::test]
    #[ignore = "requires a pwsh binary (set RAVYRA_SHELL_PROGRAM=/path/to/pwsh)"]
    async fn pwsh_runtime_executes_translated_commands() {
        let _program = std::env::var("RAVYRA_SHELL_PROGRAM").expect("set RAVYRA_SHELL_PROGRAM");

        let dir = std::env::temp_dir().join(format!(
            "ravyra-pwsh-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let cwd = dir.to_string_lossy().to_string();
        let pwd_file = dir.join("pwd.txt");

        let translated = translate_command("pwd");
        let script = build_script(&cwd, &cwd, &translated, Some(&pwd_file)).unwrap();
        let prepared = prepare(&script);
        let out = tokio::process::Command::new(&prepared.program)
            .args(&prepared.args)
            .output()
            .await
            .unwrap();
        assert!(
            out.status.success(),
            "status={:?} stderr={}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            stdout.contains(&cwd) || !stdout.trim().is_empty(),
            "stdout={stdout}"
        );
        let captured = std::fs::read_to_string(&pwd_file).unwrap();
        assert!(
            captured
                .replace('\\', "/")
                .contains(&cwd.replace('\\', "/")),
            "captured cwd: {captured}"
        );

        // Chained translated commands.
        let cmd = translate_command("mkdir -p sub && cd sub && pwd");
        let pwd2 = dir.join("pwd2.txt");
        let script = build_script(&cwd, &cwd, &cmd, Some(&pwd2)).unwrap();
        let prepared = prepare(&script);
        let out = tokio::process::Command::new(&prepared.program)
            .args(&prepared.args)
            .output()
            .await
            .unwrap();
        assert!(
            out.status.success(),
            "status={:?} stderr={}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        );
        let captured = std::fs::read_to_string(&pwd2).unwrap();
        assert!(
            captured.replace('\\', "/").contains("/sub"),
            "captured cwd: {captured}"
        );
    }
}
