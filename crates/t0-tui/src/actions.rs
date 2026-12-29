use anyhow::{Context, Result, anyhow, bail};
use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};
use t0_agents::{TranscriptEntry, read_transcript_file_confined};
use t0_core::{AccessMode, ProfileConfig, T0Config, expand_tilde};
use t0_orch::{OrchEngine, diff_worktree};
use t0_store::Store;
use t0_terminal::TerminalBackend;
use t0_terminal::launch::{ForceLayout, launch_in_work_area_structured};

const DEFAULT_CMD_MAX_BYTES: usize = 64 * 1024;

/// Safe quote-aware argv tokenizer.
/// Supports single quotes, double quotes, and backslash escapes outside single quotes.
/// Rejects unclosed quotes, trailing escapes, and control characters.
pub fn split_argv(input: &str) -> Result<Vec<String>> {
    if input.chars().any(|c| c.is_control()) {
        bail!("command contains control characters");
    }

    let mut args = Vec::new();
    let mut cur = String::new();
    let mut in_token = false;
    let mut in_single = false;
    let mut in_double = false;
    let mut chars = input.chars().peekable();

    while let Some(c) = chars.next() {
        if in_single {
            if c == '\'' {
                in_single = false;
            } else {
                cur.push(c);
            }
            continue;
        }

        if in_double {
            match c {
                '"' => in_double = false,
                '\\' => match chars.peek().copied() {
                    Some('"' | '\\') => {
                        if let Some(next) = chars.next() {
                            cur.push(next);
                        }
                    }
                    Some(_) => cur.push('\\'),
                    None => bail!("trailing backslash inside double quotes"),
                },
                _ => cur.push(c),
            }
            continue;
        }

        match c {
            ' ' => {
                if in_token {
                    args.push(std::mem::take(&mut cur));
                    in_token = false;
                }
            }
            '\'' => {
                in_single = true;
                in_token = true;
            }
            '"' => {
                in_double = true;
                in_token = true;
            }
            '\\' => match chars.next() {
                Some(next) => {
                    cur.push(next);
                    in_token = true;
                }
                None => bail!("trailing backslash escape"),
            },
            _ => {
                cur.push(c);
                in_token = true;
            }
        }
    }

    if in_single || in_double {
        bail!("unclosed quote in command");
    }
    if in_token {
        args.push(cur);
    }

    Ok(args)
}

fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> (String, bool) {
    if s.len() <= max_bytes {
        return (s.to_string(), false);
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    (s[..end].to_string(), true)
}

fn spawn_bounded_reader<R: Read + Send + 'static>(
    mut reader: R,
    cap: usize,
) -> mpsc::Receiver<Vec<u8>> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut out = Vec::new();
        let mut buf = [0u8; 4096];
        loop {
            match reader.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if out.len() < cap {
                        let take = (cap - out.len()).min(n);
                        out.extend_from_slice(&buf[..take]);
                    }
                }
            }
        }
        let _ = tx.send(out);
    });
    rx
}

fn combine_streams(stdout_bytes: &[u8], stderr_bytes: &[u8], max_bytes: usize) -> String {
    let stdout = String::from_utf8_lossy(stdout_bytes);
    let stderr = String::from_utf8_lossy(stderr_bytes);
    let combined = match (stdout.trim_end().is_empty(), stderr.trim_end().is_empty()) {
        (true, true) => String::new(),
        (false, true) => stdout.into_owned(),
        (true, false) => stderr.into_owned(),
        (false, false) => format!("{}\n{}", stdout.trim_end(), stderr),
    };
    let marker = "\n... [truncated]";
    if combined.len() <= max_bytes {
        return combined;
    }
    if max_bytes <= marker.len() {
        return truncate_utf8_bytes(&combined, max_bytes).0;
    }
    let (prefix, _) = truncate_utf8_bytes(&combined, max_bytes - marker.len());
    format!("{prefix}{marker}")
}

/// Spawns `program` directly via argv (no shell), waits up to `timeout_secs` polling every 25ms,
/// kills the child on timeout, and returns `(success, output)` safely truncated at a UTF-8 char boundary.
pub fn run_command_bounded(
    program: &str,
    args: &[String],
    cwd: &Path,
    timeout_secs: u64,
    max_bytes: usize,
) -> Result<(bool, String)> {
    run_command_bounded_with_cancel(program, args, cwd, timeout_secs, max_bytes, None)
}

/// Like `run_command_bounded`, but kills the child process promptly when `cancel` turns `true`.
pub fn run_command_bounded_with_cancel(
    program: &str,
    args: &[String],
    cwd: &Path,
    timeout_secs: u64,
    max_bytes: usize,
    cancel: Option<&AtomicBool>,
) -> Result<(bool, String)> {
    if program.trim().is_empty() || program.contains('\0') {
        bail!("invalid program name");
    }
    if !cwd.is_dir() {
        bail!("working directory does not exist: {}", cwd.display());
    }
    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        bail!("cancelled");
    }

    let mut child = Command::new(program)
        .args(args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("spawning '{program}'"))?;

    let read_cap = max_bytes.saturating_add(4096);
    let stdout_rx = child
        .stdout
        .take()
        .map(|s| spawn_bounded_reader(s, read_cap));
    let stderr_rx = child
        .stderr
        .take()
        .map(|s| spawn_bounded_reader(s, read_cap));

    let deadline = Instant::now() + Duration::from_secs(timeout_secs.max(1));
    let mut timed_out = false;
    let mut cancelled = false;
    let status = loop {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            cancelled = true;
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        match child.try_wait()? {
            Some(st) => break Some(st),
            None => {
                if Instant::now() >= deadline {
                    timed_out = true;
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                thread::sleep(Duration::from_millis(25));
            }
        }
    };

    if cancelled {
        bail!("cancelled");
    }

    // Bound reader waits so a grandchild holding an inherited pipe handle cannot freeze the TUI.
    let reader_deadline = Instant::now()
        + if timed_out {
            Duration::from_millis(250)
        } else {
            Duration::from_millis(1000)
        };
    let recv_bounded = |rx: Option<mpsc::Receiver<Vec<u8>>>| -> Vec<u8> {
        let Some(rx) = rx else {
            return Vec::new();
        };
        let wait = reader_deadline.saturating_duration_since(Instant::now());
        rx.recv_timeout(wait).unwrap_or_default()
    };
    let stdout_bytes = recv_bounded(stdout_rx);
    let stderr_bytes = recv_bounded(stderr_rx);
    let output = combine_streams(&stdout_bytes, &stderr_bytes, max_bytes);

    if timed_out {
        let raw = if output.trim().is_empty() {
            format!("Command timed out after {timeout_secs}s")
        } else {
            let prefix = format!("Command timed out after {timeout_secs}s\n");
            let remain = max_bytes.saturating_sub(prefix.len());
            let (tail, _) = truncate_utf8_bytes(&output, remain);
            format!("{prefix}{tail}")
        };
        let (msg, _) = truncate_utf8_bytes(&raw, max_bytes);
        return Ok((false, msg));
    }

    let ok = status.is_some_and(|s| s.success());
    Ok((ok, output))
}

fn is_value_flag(tok: &str) -> bool {
    matches!(tok, "--config" | "-c" | "--host")
}

fn is_inline_value_flag(tok: &str) -> bool {
    tok.starts_with("--config=") || tok.starts_with("-c=") || tok.starts_with("--host=")
}

fn find_subcommand(args: &[String]) -> Option<&str> {
    let mut i = 0;
    while i < args.len() {
        let tok = args[i].as_str();
        if is_value_flag(tok) {
            i += 2;
            continue;
        }
        if is_inline_value_flag(tok) || tok.starts_with('-') {
            i += 1;
            continue;
        }
        return Some(tok);
    }
    None
}

fn has_help_or_version(args: &[String]) -> bool {
    let mut i = 0;
    while i < args.len() {
        let tok = args[i].as_str();
        if is_value_flag(tok) {
            i += 2;
            continue;
        }
        if is_inline_value_flag(tok) {
            i += 1;
            continue;
        }
        if matches!(tok, "--help" | "-h" | "--version" | "-V") {
            return true;
        }
        i += 1;
    }
    false
}

fn has_config_flag(args: &[String]) -> bool {
    let mut i = 0;
    while i < args.len() {
        let tok = args[i].as_str();
        if tok == "--config"
            || tok == "-c"
            || tok.starts_with("--config=")
            || tok.starts_with("-c=")
        {
            return true;
        }
        if tok == "--host" {
            i += 2;
            continue;
        }
        i += 1;
    }
    false
}

pub(crate) fn validate_t0_subcommand_args(args: &[String]) -> Result<()> {
    if args.is_empty() {
        bail!("empty t0 subcommand");
    }

    if let Some(sub) = find_subcommand(args) {
        let lower = sub.to_ascii_lowercase();
        if matches!(lower.as_str(), "ui" | "daemon" | "mcp" | "pair") {
            bail!(
                "refusing to run '{lower}' inside t0 TUI (interactive/blocking or secret-bearing subcommand not allowed in generic CLI output)"
            );
        }
        return Ok(());
    }

    if !has_help_or_version(args) {
        bail!(
            "refusing to run flags-only t0 invocation inside TUI (provide a subcommand, --help, or --version)"
        );
    }
    Ok(())
}

/// Runs a non-interactive `t0` subcommand via `std::env::current_exe()`.
/// Rejects `ui`, `daemon`, `mcp`, `pair`, and flags-only invocations that would default to `ui`.
pub fn run_t0_subcommand(
    args: &[String],
    cwd: &Path,
    config_path: Option<&Path>,
) -> Result<(bool, String)> {
    run_t0_subcommand_with_cancel(args, cwd, config_path, None)
}

pub fn run_t0_subcommand_with_cancel(
    args: &[String],
    cwd: &Path,
    config_path: Option<&Path>,
    cancel: Option<&AtomicBool>,
) -> Result<(bool, String)> {
    validate_t0_subcommand_args(args)?;

    let mut full_args = Vec::with_capacity(args.len() + 2);
    if let Some(cfg_path) = config_path
        && !has_config_flag(args)
    {
        full_args.push("--config".to_string());
        full_args.push(cfg_path.to_string_lossy().to_string());
    }
    full_args.extend(args.iter().cloned());

    let exe = std::env::current_exe().context("locating current t0 executable")?;
    run_command_bounded_with_cancel(
        &exe.to_string_lossy(),
        &full_args,
        cwd,
        25,
        DEFAULT_CMD_MAX_BYTES,
        cancel,
    )
}

/// Runs a user-initiated `!<cmd>` via the OS shell with a 20s timeout and 64 KiB cap.
pub fn run_shell_command(cmd: &str, cwd: &Path) -> Result<(bool, String)> {
    run_shell_command_with_cancel(cmd, cwd, None)
}

pub fn run_shell_command_with_cancel(
    cmd: &str,
    cwd: &Path,
    cancel: Option<&AtomicBool>,
) -> Result<(bool, String)> {
    let trimmed = cmd.trim();
    if trimmed.is_empty() {
        bail!("empty shell command");
    }
    if trimmed.contains('\0') {
        bail!("shell command must not contain NUL bytes");
    }

    #[cfg(windows)]
    {
        let args = vec![
            "-NoProfile".to_string(),
            "-Command".to_string(),
            trimmed.to_string(),
        ];
        match run_command_bounded_with_cancel("pwsh", &args, cwd, 20, DEFAULT_CMD_MAX_BYTES, cancel)
        {
            Ok(res) => Ok(res),
            Err(e) if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) => Err(e),
            Err(_) => run_command_bounded_with_cancel(
                "powershell",
                &args,
                cwd,
                20,
                DEFAULT_CMD_MAX_BYTES,
                cancel,
            ),
        }
    }
    #[cfg(not(windows))]
    {
        let args = vec!["-lc".to_string(), trimmed.to_string()];
        run_command_bounded_with_cancel("sh", &args, cwd, 20, DEFAULT_CMD_MAX_BYTES, cancel)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchProfileResult {
    pub status: String,
    pub pane_id: Option<String>,
}

/// Launches a profile or shell into the terminal work area, returning structured status and pane ID.
pub fn launch_profile_structured(
    backend: &dyn TerminalBackend,
    work_dir: &Path,
    workdir_changed: &mut bool,
    label: &str,
    shell_command: &str,
    spawn_args: &[String],
    layout: ForceLayout,
) -> Result<LaunchProfileResult> {
    let outcome = launch_in_work_area_structured(
        backend,
        work_dir,
        workdir_changed,
        label,
        shell_command,
        spawn_args,
        layout,
    )?;
    Ok(LaunchProfileResult {
        status: outcome.status,
        pane_id: outcome.pane_id,
    })
}

fn format_transcript_entries(entries: Vec<TranscriptEntry>) -> Vec<String> {
    let mut lines = Vec::new();
    for entry in entries {
        match entry {
            TranscriptEntry::User { text } => {
                for (idx, line) in text.lines().enumerate() {
                    if idx == 0 {
                        lines.push(format!("you > {line}"));
                    } else {
                        lines.push(format!("      {line}"));
                    }
                }
            }
            TranscriptEntry::Assistant { text } => {
                for (idx, line) in text.lines().enumerate() {
                    if idx == 0 {
                        lines.push(format!("ai  > {line}"));
                    } else {
                        lines.push(format!("      {line}"));
                    }
                }
            }
            TranscriptEntry::ToolCall {
                name, summary, ok, ..
            } => {
                let tag = if ok { "ok" } else { "err" };
                lines.push(format!("[{tag}] {name}: {summary}"));
            }
            TranscriptEntry::Question { text, options } => {
                if options.is_empty() {
                    lines.push(format!("[?] {text}"));
                } else {
                    lines.push(format!("[?] {text} ({})", options.join(" | ")));
                }
            }
        }
    }
    lines
}

/// Loads confined chat transcript lines for `pane_id`.
/// Confines `session_file` reads strictly to the matched profile's configured `home` directory.
/// Fails closed (never falls back to profile-wide recent transcripts) when no `session_file` is mapped.
pub fn load_pane_chat(store: Option<&Store>, cfg: &T0Config, pane_id: &str) -> Vec<String> {
    let no_session = || vec!["No session file mapped to this pane yet.".to_string()];
    let Some(store) = store else {
        return no_session();
    };
    let Ok(states) = store.list_pane_states() else {
        return no_session();
    };
    let Some(state) = states.into_iter().find(|s| s.pane_id == pane_id) else {
        return no_session();
    };

    let matched_profile = state.profile.as_deref().and_then(|name| {
        cfg.profiles
            .iter()
            .find(|p| p.name.eq_ignore_ascii_case(name))
    });

    let Some(profile) = matched_profile else {
        return no_session();
    };
    let Some(ref home_raw) = profile.home else {
        return no_session();
    };
    let profile_home = expand_tilde(home_raw);

    let Some(sf) = state
        .session_file
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return no_session();
    };

    let provider = state
        .provider
        .as_deref()
        .unwrap_or(profile.provider.as_str());
    let allowed_roots = vec![profile_home];
    match read_transcript_file_confined(Path::new(sf), &allowed_roots, provider, 40) {
        Ok(entries) => format_transcript_entries(entries),
        Err(_) => Vec::new(),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffPayload {
    pub status_short: String,
    pub diff: String,
    pub truncated: bool,
}

/// Loads structured git status + diff for a dispatch's worktree (capped at 32 KiB)
/// without mixing truncation banners into the raw unified diff text.
pub fn load_dispatch_diff_payload(store: Option<&Store>, dispatch_id: &str) -> Result<DiffPayload> {
    let store = store.ok_or_else(|| anyhow!("store is unavailable"))?;
    let dispatch = store
        .get_dispatch(dispatch_id)?
        .ok_or_else(|| anyhow!("dispatch '{dispatch_id}' not found"))?;
    let wt = dispatch
        .worktree_path
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("dispatch '{dispatch_id}' has no worktree"))?;

    let diff = diff_worktree(Path::new(wt), 32 * 1024)?;
    Ok(DiffPayload {
        status_short: diff.status_short,
        diff: diff.diff,
        truncated: diff.truncated,
    })
}

/// Loads git status + diff for a dispatch's worktree (capped at 32 KiB).
pub fn load_dispatch_diff(store: Option<&Store>, dispatch_id: &str) -> Result<String> {
    let payload = load_dispatch_diff_payload(store, dispatch_id)?;
    let mut out = String::new();
    if !payload.status_short.trim().is_empty() {
        out.push_str(&payload.status_short);
        out.push_str("\n\n");
    }
    if !payload.diff.trim().is_empty() {
        out.push_str(&payload.diff);
    } else if out.is_empty() {
        out.push_str("(clean worktree — no uncommitted diff)");
    }
    if payload.truncated {
        out.push_str("\n... [diff truncated at 32 KiB]");
    }
    Ok(out)
}

/// Replies to an exact unconsumed `ask` message ID in `run_id` and wakes the worker pane if running.
pub fn orch_reply_ask_by_id(
    store: &Store,
    backend: &dyn TerminalBackend,
    run_id: &str,
    ask_id: i64,
    body: &str,
) -> Result<String> {
    let body_trimmed = body.trim();
    if body_trimmed.is_empty() {
        bail!("reply message cannot be empty");
    }
    let ask = store
        .list_messages(run_id, false)?
        .into_iter()
        .find(|m| m.id == ask_id && m.kind == "ask" && !m.consumed)
        .ok_or_else(|| anyhow!("ask #{ask_id} is not open in run '{run_id}'"))?;

    let engine = OrchEngine::new(store, backend);
    let (msg_id, woke) =
        engine.reply_and_wake(run_id, ask.task_id.as_deref(), ask.id, body_trimmed, true)?;
    if woke {
        Ok(format!("Replied #{msg_id} to ask #{} (woke)", ask.id))
    } else {
        Ok(format!("Replied #{msg_id} to ask #{}", ask.id))
    }
}

/// Replies to the latest unconsumed `ask` in `run_id` and wakes the worker pane if running.
pub fn orch_reply_latest_ask(
    store: &Store,
    backend: &dyn TerminalBackend,
    run_id: &str,
    body: &str,
) -> Result<String> {
    let ask = store
        .list_messages(run_id, true)?
        .into_iter()
        .rfind(|m| m.kind == "ask")
        .ok_or_else(|| anyhow!("no open ask in run '{run_id}'"))?;
    orch_reply_ask_by_id(store, backend, run_id, ask.id, body)
}

/// Resolves an open decision gate via `OrchEngine::gate_resolve`.
pub fn orch_resolve_open_gate(
    store: &Store,
    backend: &dyn TerminalBackend,
    gate_id: &str,
    resolution: &str,
) -> Result<String> {
    let engine = OrchEngine::new(store, backend);
    engine.gate_resolve(gate_id, resolution)?;
    Ok(format!("Gate '{gate_id}' resolved: {resolution}"))
}

/// Fans out ready tasks in `run_id` via `OrchEngine::fanout_ready`.
pub fn orch_fanout_current(
    store: &Store,
    backend: &dyn TerminalBackend,
    run_id: &str,
    profile: &ProfileConfig,
    repo_root: &Path,
    access_mode: AccessMode,
    max_workers: usize,
) -> Result<String> {
    let engine = OrchEngine::new(store, backend);
    let spawned = engine.fanout_ready(
        run_id,
        profile,
        repo_root,
        true,
        max_workers,
        Some(access_mode),
        None,
        None,
        1800,
    )?;
    Ok(format!("Fanout spawned {} worker(s)", spawned.len()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_argv_handles_quotes_escapes_and_rejects_bad_input() {
        assert_eq!(
            split_argv(r#"orch tasks --run "run one" --spec 'a b' foo\ bar"#).unwrap(),
            vec![
                "orch", "tasks", "--run", "run one", "--spec", "a b", "foo bar"
            ]
        );
        assert_eq!(
            split_argv(r#"chat "C:\Users\me\foo" --empty """#).unwrap(),
            vec!["chat", r"C:\Users\me\foo", "--empty", ""]
        );
        assert_eq!(
            split_argv(r#"say "hello \"world\"""#).unwrap(),
            vec!["say", r#"hello "world""#]
        );
        assert!(split_argv("unclosed 'quote").is_err());
        assert!(split_argv("unclosed \"quote").is_err());
        assert!(split_argv("trailing\\").is_err());
        assert!(split_argv("bad\nline").is_err());
    }

    #[test]
    fn run_t0_subcommand_refuses_interactive_and_flags_only_invocations() {
        let cwd = std::env::temp_dir();
        for blocked in ["ui", "daemon", "mcp", "pair", "UI", "PAIR"] {
            let err = run_t0_subcommand(&[blocked.to_string()], &cwd, None).unwrap_err();
            assert!(
                err.to_string().contains("refusing to run"),
                "unexpected error for {blocked}: {err}"
            );
        }
        for args in [
            vec!["--config".into(), "foo.toml".into(), "daemon".into()],
            vec!["-c".into(), "foo.toml".into(), "ui".into()],
            vec!["--config".into(), "foo.toml".into()],
            vec!["--config=foo.toml".into()],
            vec!["--config".into(), "--help".into()],
        ] {
            let err = run_t0_subcommand(&args, &cwd, None).unwrap_err();
            assert!(
                err.to_string().contains("refusing to run"),
                "expected refusal for {args:?}: {err}"
            );
        }

        for allowed in [
            vec!["--help".into()],
            vec!["-h".into()],
            vec!["--version".into()],
            vec!["-V".into()],
            vec!["info".into()],
        ] {
            assert!(
                validate_t0_subcommand_args(&allowed).is_ok(),
                "expected {allowed:?} to be allowed"
            );
        }
        let (ok, out) = run_t0_subcommand(&["--help".into()], &cwd, None).unwrap();
        assert!(ok, "expected --help invocation to succeed: {out}");
    }

    #[test]
    fn run_command_bounded_truncates_utf8_and_kills_on_timeout() {
        let cwd = std::env::temp_dir();

        // 1. UTF-8 truncation boundary test (multi-byte chars).
        #[cfg(windows)]
        let (prog, args) = (
            "pwsh",
            vec![
                "-NoProfile".into(),
                "-Command".into(),
                "[Console]::OutputEncoding = [System.Text.Encoding]::UTF8; Write-Output ('é' * 80)"
                    .into(),
            ],
        );
        #[cfg(not(windows))]
        let (prog, args) = (
            "sh",
            vec![
                "-c".into(),
                "printf 'éééééééééééééééééééééééééééééééééééééééé'".into(),
            ],
        );

        let res = run_command_bounded(prog, &args, &cwd, 10, 32);
        #[cfg(windows)]
        let res = match res {
            Ok(v) => Ok(v),
            Err(_) => {
                let ps_args = vec![
                    "-NoProfile".into(),
                    "-Command".into(),
                    "Write-Output ('é' * 80)".into(),
                ];
                run_command_bounded("powershell", &ps_args, &cwd, 10, 32)
            }
        };
        let (ok, out) = res.unwrap();
        assert!(ok, "bounded command failed: {out}");
        assert!(
            out.len() <= 32,
            "output exceeded cap ({} > 32): {out}",
            out.len()
        );
        assert!(
            out.contains("truncated"),
            "expected truncation marker: {out}"
        );

        // 2. Timeout kills child cleanly within bounded elapsed time and respects max_bytes.
        #[cfg(windows)]
        let (t_prog, t_args) = (
            "powershell",
            vec![
                "-NoProfile".into(),
                "-Command".into(),
                "Start-Sleep -Seconds 10".into(),
            ],
        );
        #[cfg(not(windows))]
        let (t_prog, t_args) = ("sh", vec!["-c".into(), "sleep 10".into()]);

        let start = Instant::now();
        let (t_ok, t_out) = run_command_bounded(t_prog, &t_args, &cwd, 1, 12).unwrap();
        let elapsed = start.elapsed();
        assert!(!t_ok);
        assert!(
            elapsed < Duration::from_secs(5),
            "timeout took too long ({elapsed:?})"
        );
        assert!(
            t_out.len() <= 12,
            "timeout output exceeded max_bytes ({} > 12): {t_out}",
            t_out.len()
        );
        assert!(
            t_out.starts_with("Command"),
            "expected truncated timeout msg: {t_out}"
        );

        // 3. Cancellation flag kills a long-running subprocess promptly.
        let cancel = std::sync::Arc::new(AtomicBool::new(false));
        let cancel_trigger = std::sync::Arc::clone(&cancel);
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(120));
            cancel_trigger.store(true, Ordering::Relaxed);
        });
        let cancel_start = Instant::now();
        let cancel_err =
            run_command_bounded_with_cancel(t_prog, &t_args, &cwd, 30, 128, Some(&cancel))
                .unwrap_err();
        assert!(cancel_err.to_string().contains("cancelled"));
        assert!(
            cancel_start.elapsed() < Duration::from_secs(3),
            "cancellation took too long: {:?}",
            cancel_start.elapsed()
        );
    }

    #[test]
    fn load_pane_chat_fails_closed_without_session_file_and_enforces_confinement() {
        use std::collections::BTreeMap;
        use t0_core::{GeneralConfig, HooksConfig, LaunchMode, ServerConfig};

        let base = std::env::temp_dir().join(format!("t0-actions-chat-{}", std::process::id()));
        let claude_home = base.join("claude-home");
        let outside = base.join("outside");
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(claude_home.join("projects").join("p")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();

        let recent_in_home = claude_home.join("projects").join("p").join("recent.jsonl");
        std::fs::write(
            &recent_in_home,
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"SECRET_RECENT"}]}}"#,
        )
        .unwrap();
        let outside_file = outside.join("secret.jsonl");
        std::fs::write(
            &outside_file,
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"SECRET_OUTSIDE"}]}}"#,
        )
        .unwrap();

        let cfg = T0Config {
            general: GeneralConfig {
                terminal: "mock".into(),
                default_mode: LaunchMode::Work,
                default_access_mode: AccessMode::Supervised,
                db_path: ":memory:".into(),
                enforce_quota_guardrails: true,
            },
            server: ServerConfig::default(),
            hooks: HooksConfig::default(),
            telegram: Default::default(),
            hosts: BTreeMap::new(),
            profiles: Vec::from([ProfileConfig {
                key: "1".into(),
                group: "CLAUDE".into(),
                name: "claude-work".into(),
                provider: "claude".into(),
                shell_command: "claude".into(),
                spawn_args: vec!["claude".into()],
                home: Some(claude_home.to_string_lossy().to_string()),
                env: BTreeMap::new(),
                access_mode: AccessMode::Supervised,
                billing_mode: t0_core::BillingMode::Auto,
                daily_token_budget: None,
            }]),
            shells: Vec::new(),
            projects: Vec::new(),
        };

        let store = Store::open_in_memory().unwrap();
        // Pane with no session_file must NOT fall back to recent_in_home.
        store
            .upsert_pane_state(
                "1",
                Some("claude-work"),
                Some("claude"),
                None,
                "working",
                None,
                None,
            )
            .unwrap();
        let lines = load_pane_chat(Some(&store), &cfg, "1");
        assert_eq!(lines, vec!["No session file mapped to this pane yet."]);

        // Pane with session_file outside profile.home must fail confinement.
        store
            .upsert_pane_state(
                "2",
                Some("claude-work"),
                Some("claude"),
                None,
                "working",
                None,
                Some(&outside_file.to_string_lossy()),
            )
            .unwrap();
        assert!(load_pane_chat(Some(&store), &cfg, "2").is_empty());

        let _ = std::fs::remove_dir_all(&base);
    }
}
