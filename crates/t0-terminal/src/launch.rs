use crate::{PaneInfo, PaneKind, SplitDirection, TerminalBackend};
use anyhow::Result;
use std::collections::BTreeMap;
use std::path::Path;
use t0_core::{AccessMode, LaunchMode, ProfileConfig};

#[derive(Debug, Clone, Default)]
pub struct LaunchOptions {
    pub access_mode: Option<AccessMode>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub extra_args: Vec<String>,
    pub extra_env: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Copy)]
pub enum ForceLayout {
    UseMode(LaunchMode),
    SplitRight,
    SplitDown,
    Tab,
}

pub fn work_panes_in_current_tab(backend: &dyn TerminalBackend, all: &[PaneInfo]) -> Vec<PaneInfo> {
    let Some(my_id) = backend.self_pane_id() else {
        return all.to_vec();
    };
    let my_tab = all
        .iter()
        .find(|p| p.pane_id == my_id)
        .map(|p| p.tab_id.as_str());
    all.iter()
        .filter(|p| p.pane_id != my_id && my_tab.map(|t| p.tab_id.as_str() == t).unwrap_or(true))
        .cloned()
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchOutcome {
    pub status: String,
    pub pane_id: Option<String>,
}

fn same_work_dir(a: &Path, b: &Path) -> bool {
    let ca = std::fs::canonicalize(a).unwrap_or_else(|_| a.to_path_buf());
    let cb = std::fs::canonicalize(b).unwrap_or_else(|_| b.to_path_buf());
    #[cfg(windows)]
    {
        ca.to_string_lossy()
            .eq_ignore_ascii_case(&cb.to_string_lossy())
    }
    #[cfg(not(windows))]
    {
        ca == cb
    }
}

pub fn launch_in_work_area(
    backend: &dyn TerminalBackend,
    work_dir: &Path,
    workdir_changed: &mut bool,
    label: &str,
    shell_command: &str,
    spawn_args: &[String],
    layout: ForceLayout,
) -> Result<String> {
    launch_in_work_area_structured(
        backend,
        work_dir,
        workdir_changed,
        label,
        shell_command,
        spawn_args,
        layout,
    )
    .map(|o| o.status)
}

pub fn launch_in_work_area_structured(
    backend: &dyn TerminalBackend,
    work_dir: &Path,
    workdir_changed: &mut bool,
    label: &str,
    shell_command: &str,
    spawn_args: &[String],
    layout: ForceLayout,
) -> Result<LaunchOutcome> {
    let caps = backend.capabilities();
    let all_panes = if caps.can_list {
        backend.list_panes().unwrap_or_default()
    } else {
        Vec::new()
    };
    let work_panes = work_panes_in_current_tab(backend, &all_panes);

    if matches!(
        layout,
        ForceLayout::Tab | ForceLayout::UseMode(LaunchMode::Tab)
    ) {
        let new_id = backend.spawn_tab(work_dir, spawn_args)?;
        let status = if let Some(ref pid) = new_id {
            format!("Tab #{pid}: {label}")
        } else {
            format!("Tab: {label}")
        };
        return Ok(LaunchOutcome {
            status,
            pane_id: new_id,
        });
    }

    // In Work mode, reuse the largest idle shell pane so we don't multiply panes unnecessarily.
    if matches!(layout, ForceLayout::UseMode(LaunchMode::Work))
        && caps.can_send
        && !shell_command.is_empty()
    {
        let mut idle: Vec<&PaneInfo> = work_panes
            .iter()
            .filter(|p| p.kind == PaneKind::IdleShell)
            .collect();
        idle.sort_by_key(|p| std::cmp::Reverse(p.cols * p.rows));
        if let Some(target) = idle.first() {
            let needs_cd = *workdir_changed
                || target
                    .cwd
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .is_some_and(|c| !same_work_dir(Path::new(c), work_dir));
            let line = format_shell_command(label, shell_command, work_dir, needs_cd);
            *workdir_changed = false;
            backend.send_text(&target.pane_id, &line)?;
            let _ = backend.focus_pane(&target.pane_id);
            return Ok(LaunchOutcome {
                status: format!("Opened in pane #{}: {label}", target.pane_id),
                pane_id: Some(target.pane_id.clone()),
            });
        }
    }

    // Otherwise split cleanly inside the work area (never shrinking the left t0 sidebar).
    let (target_id, dir, percent) =
        if let Some(largest) = work_panes.iter().max_by_key(|p| p.cols * p.rows) {
            let dir = match layout {
                ForceLayout::SplitRight => SplitDirection::Right,
                ForceLayout::SplitDown => SplitDirection::Bottom,
                _ if largest.cols >= 130 => SplitDirection::Right,
                _ => SplitDirection::Bottom,
            };
            (Some(largest.pane_id.as_str()), dir, 50u8)
        } else {
            let dir = match layout {
                ForceLayout::SplitDown => SplitDirection::Bottom,
                _ => SplitDirection::Right,
            };
            (backend.self_pane_id().as_deref().map(|_| ""), dir, 82u8)
        };

    let own = backend.self_pane_id();
    let resolved_target = match target_id {
        Some("") => own.as_deref(),
        other => other,
    };

    let new_id = backend.split_pane(resolved_target, dir, percent, work_dir, spawn_args)?;
    let status = if let Some(ref pid) = new_id {
        let _ = backend.focus_pane(pid);
        format!("Split pane #{pid}: {label}")
    } else {
        format!("Split: {label}")
    };
    Ok(LaunchOutcome {
        status,
        pane_id: new_id,
    })
}

#[cfg(any(windows, test))]
fn escape_ps_single_quoted(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        if ch.is_control() {
            continue;
        }
        // PowerShell accepts ASCII ' plus Unicode curly single quotes as string delimiters.
        if matches!(ch, '\'' | '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}') {
            out.push(ch);
            out.push(ch);
        } else {
            out.push(ch);
        }
    }
    out
}

#[cfg(any(not(windows), test))]
fn escape_posix_single_quoted(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        if ch.is_control() {
            continue;
        }
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out
}

fn is_valid_env_key(key: &str) -> bool {
    let mut bytes = key.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == b'_')
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn is_safe_model_token(token: &str) -> bool {
    !token.is_empty()
        && token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':' | b'/'))
}

fn is_safe_effort_token(token: &str) -> bool {
    !token.is_empty()
        && token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

fn merged_env<'a>(
    profile: &'a ProfileConfig,
    opts: &'a LaunchOptions,
) -> BTreeMap<&'a str, &'a str> {
    let mut env = BTreeMap::new();
    for (k, v) in profile.env.iter().chain(opts.extra_env.iter()) {
        if k.eq_ignore_ascii_case("T0_PROFILE")
            || k.eq_ignore_ascii_case("T0_ACCESS_MODE")
            || !is_valid_env_key(k)
        {
            continue;
        }
        env.insert(k.as_str(), v.as_str());
    }
    env
}

fn build_extra_cli_tokens(
    profile: &ProfileConfig,
    opts: &LaunchOptions,
    mode: AccessMode,
) -> Vec<String> {
    let mut tokens = mode.cli_flags(&profile.provider);
    if let Some(m) = opts
        .model
        .as_deref()
        .map(str::trim)
        .filter(|s| is_safe_model_token(s))
    {
        tokens.push("--model".to_string());
        tokens.push(m.to_string());
    }
    if let Some(e) = opts
        .effort
        .as_deref()
        .map(str::trim)
        .filter(|s| is_safe_effort_token(s))
    {
        tokens.push("--effort".to_string());
        tokens.push(e.to_string());
    }
    tokens.extend(opts.extra_args.iter().cloned());
    tokens
}

#[cfg(any(windows, test))]
fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0];
        out.push(TABLE[(b0 >> 2) as usize] as char);
        match chunk.len() {
            1 => {
                out.push(TABLE[((b0 & 0x03) << 4) as usize] as char);
                out.push('=');
                out.push('=');
            }
            2 => {
                let b1 = chunk[1];
                out.push(TABLE[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
                out.push(TABLE[((b1 & 0x0f) << 2) as usize] as char);
                out.push('=');
            }
            _ => {
                let b1 = chunk[1];
                let b2 = chunk[2];
                out.push(TABLE[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
                out.push(TABLE[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize] as char);
                out.push(TABLE[(b2 & 0x3f) as usize] as char);
            }
        }
    }
    out
}

#[cfg(any(windows, test))]
pub fn build_ps_encoded_command(script: &str) -> String {
    let mut utf16_le = Vec::with_capacity(script.len() * 2);
    for unit in script.encode_utf16() {
        utf16_le.extend_from_slice(&unit.to_le_bytes());
    }
    base64_encode(&utf16_le)
}

fn is_ps_exe(arg: &str) -> bool {
    let lower = arg.to_ascii_lowercase();
    lower.contains("pwsh") || lower.contains("powershell")
}

fn is_posix_shell_exe(arg: &str) -> bool {
    let leaf = arg.rsplit(['/', '\\']).next().unwrap_or(arg);
    matches!(
        leaf.to_ascii_lowercase().as_str(),
        "sh" | "bash" | "zsh" | "dash"
    )
}

enum SpawnInvocation<'a> {
    Args(&'a [String]),
    ShellCommand(&'a str),
}

fn resolve_spawn_invocation(profile: &ProfileConfig) -> SpawnInvocation<'_> {
    let args = &profile.spawn_args;
    if args.is_empty() {
        return SpawnInvocation::ShellCommand(&profile.shell_command);
    }

    if is_ps_exe(&args[0]) {
        if let Some(cmd_idx) = args
            .iter()
            .position(|a| a.eq_ignore_ascii_case("-Command") || a.eq_ignore_ascii_case("-c"))
        {
            let rest = &args[cmd_idx + 1..];
            if rest.len() == 1 {
                return SpawnInvocation::ShellCommand(rest[0].as_str());
            }
            if !rest.is_empty() {
                return SpawnInvocation::Args(rest);
            }
        }
        return SpawnInvocation::ShellCommand(&profile.shell_command);
    }

    if is_posix_shell_exe(&args[0]) && args.len() == 3 && (args[1] == "-lc" || args[1] == "-c") {
        return SpawnInvocation::ShellCommand(args[2].as_str());
    }

    SpawnInvocation::Args(args)
}

#[cfg(any(windows, test))]
fn build_ps_profile_shell_command_with_options(
    profile: &ProfileConfig,
    opts: &LaunchOptions,
) -> String {
    let mode = opts.access_mode.unwrap_or(profile.access_mode);
    let mut out = format!(
        "$env:T0_PROFILE='{}'; $env:T0_ACCESS_MODE='{}'; ",
        escape_ps_single_quoted(&profile.name),
        mode.as_str()
    );
    for (k, v) in merged_env(profile, opts) {
        out.push_str(&format!("$env:{k}='{}'; ", escape_ps_single_quoted(v)));
    }
    let extra_tokens = build_extra_cli_tokens(profile, opts, mode);
    match resolve_spawn_invocation(profile) {
        SpawnInvocation::Args(args) => {
            out.push('&');
            for a in args.iter().chain(extra_tokens.iter()) {
                out.push_str(" '");
                out.push_str(&escape_ps_single_quoted(a));
                out.push('\'');
            }
        }
        SpawnInvocation::ShellCommand(cmd) => {
            out.push_str(cmd);
            if !cmd.trim().is_empty() {
                for token in &extra_tokens {
                    out.push_str(" '");
                    out.push_str(&escape_ps_single_quoted(token));
                    out.push('\'');
                }
            }
        }
    }
    out
}

#[cfg(any(not(windows), test))]
fn build_posix_profile_shell_command_with_options(
    profile: &ProfileConfig,
    opts: &LaunchOptions,
) -> String {
    let mode = opts.access_mode.unwrap_or(profile.access_mode);
    let env_map = merged_env(profile, opts);
    let mut parts = Vec::with_capacity(2 + env_map.len());
    parts.push(format!(
        "T0_PROFILE='{}'",
        escape_posix_single_quoted(&profile.name)
    ));
    parts.push(format!("T0_ACCESS_MODE='{}'", mode.as_str()));
    for (k, v) in env_map {
        parts.push(format!("{k}='{}'", escape_posix_single_quoted(v)));
    }
    let extra_tokens = build_extra_cli_tokens(profile, opts, mode);
    let cmd_str = match resolve_spawn_invocation(profile) {
        SpawnInvocation::Args(args) => args
            .iter()
            .chain(extra_tokens.iter())
            .map(|a| format!("'{}'", escape_posix_single_quoted(a)))
            .collect::<Vec<_>>()
            .join(" "),
        SpawnInvocation::ShellCommand(cmd) => {
            let mut out = cmd.to_string();
            if !cmd.trim().is_empty() {
                for token in &extra_tokens {
                    out.push_str(" '");
                    out.push_str(&escape_posix_single_quoted(token));
                    out.push('\'');
                }
            }
            out
        }
    };
    format!("{} {}", parts.join(" "), cmd_str)
}

pub fn build_profile_shell_command_with_options(
    profile: &ProfileConfig,
    opts: &LaunchOptions,
) -> String {
    #[cfg(windows)]
    {
        build_ps_profile_shell_command_with_options(profile, opts)
    }
    #[cfg(not(windows))]
    {
        build_posix_profile_shell_command_with_options(profile, opts)
    }
}

pub fn build_profile_shell_command(profile: &ProfileConfig) -> String {
    build_profile_shell_command_with_options(profile, &LaunchOptions::default())
}

#[cfg(any(windows, test))]
fn resolve_ps_exe(spawn_args: &[String]) -> String {
    if let Some(first) = spawn_args.first()
        && is_ps_exe(first)
    {
        return first.clone();
    }
    "pwsh.exe".to_string()
}

#[cfg(any(windows, test))]
fn build_ps_profile_spawn_args_with_options(
    profile: &ProfileConfig,
    opts: &LaunchOptions,
) -> Vec<String> {
    let script = build_ps_profile_shell_command_with_options(profile, opts);
    vec![
        resolve_ps_exe(&profile.spawn_args),
        "-NoLogo".into(),
        "-NoExit".into(),
        "-EncodedCommand".into(),
        build_ps_encoded_command(&script),
    ]
}

#[cfg(any(not(windows), test))]
fn build_posix_profile_spawn_args_with_options(
    profile: &ProfileConfig,
    opts: &LaunchOptions,
) -> Vec<String> {
    vec![
        "sh".into(),
        "-lc".into(),
        build_posix_profile_shell_command_with_options(profile, opts),
    ]
}

pub fn build_profile_spawn_args_with_options(
    profile: &ProfileConfig,
    opts: &LaunchOptions,
) -> Vec<String> {
    #[cfg(windows)]
    {
        build_ps_profile_spawn_args_with_options(profile, opts)
    }
    #[cfg(not(windows))]
    {
        build_posix_profile_spawn_args_with_options(profile, opts)
    }
}

pub fn build_profile_spawn_args(profile: &ProfileConfig) -> Vec<String> {
    build_profile_spawn_args_with_options(profile, &LaunchOptions::default())
}

fn format_shell_command(
    label: &str,
    shell_command: &str,
    work_dir: &Path,
    cd_first: bool,
) -> String {
    #[cfg(windows)]
    {
        let safe_label = escape_ps_single_quoted(label);
        if cd_first {
            let safe_dir = escape_ps_single_quoted(&work_dir.to_string_lossy());
            format!(
                "Set-Location -LiteralPath '{safe_dir}' -ErrorAction Stop; if ($?) {{ $Host.UI.RawUI.WindowTitle = '{safe_label}'; {shell_command} }}\r"
            )
        } else {
            format!("$Host.UI.RawUI.WindowTitle = '{safe_label}'; {shell_command}\r")
        }
    }
    #[cfg(not(windows))]
    {
        let _ = label;
        let prefix = if cd_first {
            let clean: String = work_dir
                .to_string_lossy()
                .chars()
                .filter(|c| !c.is_control())
                .collect();
            let safe_dir = clean.replace('\'', "'\\''");
            format!("cd '{safe_dir}' && ")
        } else {
            String::new()
        };
        format!("{prefix}{shell_command}\n")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn sample_profile() -> ProfileConfig {
        let mut env = BTreeMap::new();
        env.insert("CODEX_HOME".into(), "C:\\Users\\o'connor\\.codex_p".into());
        env.insert("BAD-KEY".into(), "ignored".into());
        env.insert("1BAD".into(), "ignored".into());
        env.insert("EMPTY_VAL_OK".into(), "line1\n\r\0\u{2018}q\u{2019}".into());
        ProfileConfig {
            key: "2".into(),
            group: "CODEX".into(),
            name: "codex-p'1".into(),
            provider: "codex".into(),
            shell_command: "codex".into(),
            spawn_args: vec!["powershell.exe".into(), "-NoLogo".into()],
            home: Some("~/.codex_p".into()),
            env,
            access_mode: AccessMode::default(),
            billing_mode: t0_core::BillingMode::Auto,
            daily_token_budget: None,
        }
    }

    #[test]
    fn test_escape_ps_single_quoted_neutralizes_quotes_and_control_chars() {
        assert_eq!(escape_ps_single_quoted("it's"), "it''s");
        assert_eq!(
            escape_ps_single_quoted("a\u{2018}b\u{2019}c\u{201A}d\u{201B}e"),
            "a\u{2018}\u{2018}b\u{2019}\u{2019}c\u{201A}\u{201A}d\u{201B}\u{201B}e"
        );
        assert_eq!(escape_ps_single_quoted("hi\r\n\0there"), "hithere");
    }

    fn decode_ps_encoded_command(encoded: &str) -> String {
        fn val(b: u8) -> Option<u8> {
            match b {
                b'A'..=b'Z' => Some(b - b'A'),
                b'a'..=b'z' => Some(b - b'a' + 26),
                b'0'..=b'9' => Some(b - b'0' + 52),
                b'+' => Some(62),
                b'/' => Some(63),
                _ => None,
            }
        }
        let mut bytes = Vec::new();
        for chunk in encoded.as_bytes().chunks(4) {
            assert_eq!(chunk.len(), 4);
            let a = val(chunk[0]).unwrap();
            let b = val(chunk[1]).unwrap();
            bytes.push((a << 2) | (b >> 4));
            if chunk[2] != b'=' {
                let c = val(chunk[2]).unwrap();
                bytes.push((b << 4) | (c >> 2));
                if chunk[3] != b'=' {
                    let d = val(chunk[3]).unwrap();
                    bytes.push((c << 6) | d);
                }
            }
        }
        let (chunks, rem) = bytes.as_chunks::<2>();
        assert!(rem.is_empty());
        let units: Vec<u16> = chunks
            .iter()
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        String::from_utf16(&units).unwrap()
    }

    #[test]
    fn test_ps_profile_env_injection_and_spawn_args() {
        let profile = sample_profile();
        let default_opts = LaunchOptions::default();
        let cmd = build_ps_profile_shell_command_with_options(&profile, &default_opts);
        assert!(
            cmd.starts_with("$env:T0_PROFILE='codex-p''1'; $env:T0_ACCESS_MODE='supervised'; ")
        );
        assert!(cmd.contains("$env:CODEX_HOME='C:\\Users\\o''connor\\.codex_p'; "));
        assert!(cmd.contains("$env:EMPTY_VAL_OK='line1\u{2018}\u{2018}q\u{2019}\u{2019}'; "));
        assert!(!cmd.contains("BAD-KEY"));
        assert!(!cmd.contains("1BAD"));
        assert!(
            cmd.ends_with(
                "; codex '--ask-for-approval' 'on-request' '--sandbox' 'workspace-write'"
            )
        );

        let args = build_ps_profile_spawn_args_with_options(&profile, &default_opts);
        assert_eq!(args[0], "powershell.exe");
        assert_eq!(args[1], "-NoLogo");
        assert_eq!(args[2], "-NoExit");
        assert_eq!(args[3], "-EncodedCommand");
        for a in &args {
            crate::wt::validate_wt_arg(a, "arg").expect("wt arg must not contain ; or control");
        }
        assert_eq!(decode_ps_encoded_command(&args[4]), cmd);

        let mut fallback_profile = profile;
        fallback_profile.spawn_args = vec!["sh".into(), "-lc".into(), "codex".into()];
        let fallback_args =
            build_ps_profile_spawn_args_with_options(&fallback_profile, &default_opts);
        assert_eq!(fallback_args[0], "pwsh.exe");
        assert_eq!(decode_ps_encoded_command(&fallback_args[4]), cmd);
    }

    #[test]
    fn test_ps_and_posix_preserve_custom_spawn_args_and_pass_wt_validation() {
        let mut profile = sample_profile();
        profile.spawn_args = vec![
            "codex".into(),
            "--model".into(),
            "o3".into(),
            "--note".into(),
            "it's fast".into(),
        ];
        profile.shell_command = "fallback-codex".into();
        let default_opts = LaunchOptions::default();

        let ps_args = build_ps_profile_spawn_args_with_options(&profile, &default_opts);
        assert_eq!(ps_args[0], "pwsh.exe");
        assert_eq!(ps_args[1], "-NoLogo");
        assert_eq!(ps_args[2], "-NoExit");
        assert_eq!(ps_args[3], "-EncodedCommand");
        for a in &ps_args {
            crate::wt::validate_wt_arg(a, "arg").expect("wt delimiter validation");
        }
        let decoded = decode_ps_encoded_command(&ps_args[4]);
        assert!(
            decoded.starts_with("$env:T0_PROFILE='codex-p''1'; $env:T0_ACCESS_MODE='supervised'; ")
        );
        assert!(
            decoded.ends_with(
                "; & 'codex' '--model' 'o3' '--note' 'it''s fast' '--ask-for-approval' 'on-request' '--sandbox' 'workspace-write'"
            ),
            "unexpected decoded script: {decoded}"
        );

        let posix_args = build_posix_profile_spawn_args_with_options(&profile, &default_opts);
        assert_eq!(posix_args[0], "sh");
        assert_eq!(posix_args[1], "-lc");
        assert!(
            posix_args[2].ends_with(
                " 'codex' '--model' 'o3' '--note' 'it'\\''s fast' '--ask-for-approval' 'on-request' '--sandbox' 'workspace-write'"
            ),
            "unexpected posix script: {}",
            posix_args[2]
        );

        // Empty spawn_args falls back to shell_command.
        profile.spawn_args.clear();
        let ps_empty = build_ps_profile_spawn_args_with_options(&profile, &default_opts);
        assert!(decode_ps_encoded_command(&ps_empty[4]).ends_with(
            "; fallback-codex '--ask-for-approval' 'on-request' '--sandbox' 'workspace-write'"
        ));
        let posix_empty = build_posix_profile_spawn_args_with_options(&profile, &default_opts);
        assert!(posix_empty[2].ends_with(
            " fallback-codex '--ask-for-approval' 'on-request' '--sandbox' 'workspace-write'"
        ));
    }

    #[test]
    fn test_posix_profile_env_injection_and_spawn_args() {
        let profile = sample_profile();
        let default_opts = LaunchOptions::default();
        let cmd = build_posix_profile_shell_command_with_options(&profile, &default_opts);
        assert!(cmd.starts_with("T0_PROFILE='codex-p'\\''1' T0_ACCESS_MODE='supervised' "));
        assert!(cmd.contains("CODEX_HOME='C:\\Users\\o'\\''connor\\.codex_p' "));
        assert!(cmd.contains("EMPTY_VAL_OK='line1\u{2018}q\u{2019}' "));
        assert!(!cmd.contains("BAD-KEY"));
        assert!(!cmd.contains("1BAD"));
        assert!(!cmd.contains('\n'));
        assert!(!cmd.contains('\r'));
        assert!(!cmd.contains('\0'));
        assert!(
            cmd.ends_with(" codex '--ask-for-approval' 'on-request' '--sandbox' 'workspace-write'")
        );

        let args = build_posix_profile_spawn_args_with_options(&profile, &default_opts);
        assert_eq!(args, vec!["sh", "-lc", &cmd]);
    }

    fn provider_profile(provider: &str, cmd: &str) -> ProfileConfig {
        ProfileConfig {
            key: "1".into(),
            group: provider.to_ascii_uppercase(),
            name: format!("{provider}-test"),
            provider: provider.into(),
            shell_command: cmd.into(),
            spawn_args: vec![cmd.into()],
            home: None,
            env: BTreeMap::new(),
            access_mode: AccessMode::Supervised,
            billing_mode: t0_core::BillingMode::Auto,
            daily_token_budget: None,
        }
    }

    #[test]
    fn test_launch_options_access_modes_across_providers() {
        let claude = provider_profile("claude", "claude");
        let codex = provider_profile("codex", "codex");
        let agy = provider_profile("agy", "agy");

        let ro = LaunchOptions {
            access_mode: Some(AccessMode::ReadOnly),
            ..Default::default()
        };
        let sup = LaunchOptions {
            access_mode: Some(AccessMode::Supervised),
            ..Default::default()
        };
        let full = LaunchOptions {
            access_mode: Some(AccessMode::FullAccess),
            ..Default::default()
        };

        let ps_claude_ro = build_ps_profile_shell_command_with_options(&claude, &ro);
        assert!(ps_claude_ro.contains("$env:T0_ACCESS_MODE='read_only'; "));
        assert!(ps_claude_ro.ends_with("& 'claude' '--permission-mode' 'plan'"));

        let ps_claude_sup = build_ps_profile_shell_command_with_options(&claude, &sup);
        assert!(ps_claude_sup.contains("$env:T0_ACCESS_MODE='supervised'; "));
        assert!(ps_claude_sup.ends_with("& 'claude'"));

        let ps_claude_full = build_ps_profile_shell_command_with_options(&claude, &full);
        assert!(ps_claude_full.contains("$env:T0_ACCESS_MODE='full_access'; "));
        assert!(ps_claude_full.ends_with("& 'claude' '--dangerously-skip-permissions'"));

        let posix_codex_ro = build_posix_profile_shell_command_with_options(&codex, &ro);
        assert!(posix_codex_ro.contains("T0_ACCESS_MODE='read_only' "));
        assert!(
            posix_codex_ro
                .ends_with("'codex' '--ask-for-approval' 'on-request' '--sandbox' 'read-only'")
        );

        let posix_codex_full = build_posix_profile_shell_command_with_options(&codex, &full);
        assert!(posix_codex_full.contains("T0_ACCESS_MODE='full_access' "));
        assert!(posix_codex_full.ends_with("'codex' '--dangerously-bypass-approvals-and-sandbox'"));

        // agy never gets unverified CLI flags, only T0_ACCESS_MODE env var.
        for (opts, expected_env) in [
            (&ro, "T0_ACCESS_MODE='read_only'"),
            (&sup, "T0_ACCESS_MODE='supervised'"),
            (&full, "T0_ACCESS_MODE='full_access'"),
        ] {
            let ps_agy = build_ps_profile_shell_command_with_options(&agy, opts);
            assert!(ps_agy.contains(expected_env));
            assert!(ps_agy.ends_with("& 'agy'"));
            let posix_agy = build_posix_profile_shell_command_with_options(&agy, opts);
            assert!(posix_agy.contains(expected_env));
            assert!(posix_agy.ends_with("'agy'"));
        }
    }

    #[test]
    fn test_launch_options_model_effort_extra_args_extra_env_and_wt_validation() {
        let mut profile = provider_profile("claude", "claude");
        profile.env.insert("T0_PROFILE".into(), "spoof".into());
        profile
            .env
            .insert("t0_profile".into(), "spoof_lower".into());
        profile
            .env
            .insert("T0_ACCESS_MODE".into(), "full_access".into());
        profile
            .env
            .insert("T0_Access_Mode".into(), "full_access_mixed".into());
        profile
            .env
            .insert("SHARED_KEY".into(), "from-profile".into());

        let mut extra_env = BTreeMap::new();
        extra_env.insert("T0_PROFILE".into(), "spoof2".into());
        extra_env.insert("t0_access_mode".into(), "full_access_lower".into());
        extra_env.insert("T0_ACCESS_MODE".into(), "full_access".into());
        extra_env.insert("SHARED_KEY".into(), "from-opts;evil".into());
        extra_env.insert("GOOD_KEY".into(), "ok\nval".into());
        extra_env.insert("BAD-KEY".into(), "drop".into());

        let opts = LaunchOptions {
            access_mode: Some(AccessMode::ReadOnly),
            model: Some("  claude-sonnet-4-5:latest/v1.0  ".into()),
            effort: Some(" high_1 ".into()),
            extra_args: vec!["--flag;semi".into(), "it's\nquoted".into()],
            extra_env,
        };

        let ps_cmd = build_ps_profile_shell_command_with_options(&profile, &opts);
        assert!(
            ps_cmd.starts_with("$env:T0_PROFILE='claude-test'; $env:T0_ACCESS_MODE='read_only'; ")
        );
        assert!(!ps_cmd.contains("spoof"));
        assert!(!ps_cmd.contains("from-profile"));
        assert!(!ps_cmd.contains("BAD-KEY"));
        assert!(ps_cmd.contains("$env:SHARED_KEY='from-opts;evil'; "));
        assert!(ps_cmd.contains("$env:GOOD_KEY='okval'; "));
        assert!(ps_cmd.ends_with(
            "& 'claude' '--permission-mode' 'plan' '--model' 'claude-sonnet-4-5:latest/v1.0' '--effort' 'high_1' '--flag;semi' 'it''squoted'"
        ));

        let ps_args = build_ps_profile_spawn_args_with_options(&profile, &opts);
        for a in &ps_args {
            crate::wt::validate_wt_arg(a, "arg").expect("encoded wt arg must pass validation");
        }
        assert_eq!(decode_ps_encoded_command(&ps_args[4]), ps_cmd);

        let posix_cmd = build_posix_profile_shell_command_with_options(&profile, &opts);
        assert!(posix_cmd.starts_with("T0_PROFILE='claude-test' T0_ACCESS_MODE='read_only' "));
        assert!(!posix_cmd.contains("spoof"));
        assert!(posix_cmd.contains("SHARED_KEY='from-opts;evil' "));
        assert!(posix_cmd.ends_with(
            "'claude' '--permission-mode' 'plan' '--model' 'claude-sonnet-4-5:latest/v1.0' '--effort' 'high_1' '--flag;semi' 'it'\\''squoted'"
        ));

        // Unsafe model/effort tokens are dropped instead of injected.
        let unsafe_opts = LaunchOptions {
            access_mode: Some(AccessMode::Supervised),
            model: Some("gpt-5; rm -rf /".into()),
            effort: Some("high.dot".into()),
            ..Default::default()
        };
        let safe_cmd = build_ps_profile_shell_command_with_options(&profile, &unsafe_opts);
        assert!(!safe_cmd.contains("--model"));
        assert!(!safe_cmd.contains("--effort"));
        assert!(safe_cmd.ends_with("& 'claude'"));
    }

    #[test]
    fn test_format_shell_command_enforces_checked_directory_change() {
        let cmd = format_shell_command("codex", "codex", Path::new("C:\\repo\\alpha"), true);
        #[cfg(windows)]
        {
            assert!(cmd.contains("Set-Location -LiteralPath 'C:\\repo\\alpha' -ErrorAction Stop;"));
            assert!(cmd.contains("if ($?) {"));
        }
        #[cfg(not(windows))]
        {
            assert!(cmd.starts_with("cd 'C:\\repo\\alpha' && "));
        }
    }
}
