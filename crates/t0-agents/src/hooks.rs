use anyhow::{Context, Result};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::collections::HashSet;
use std::fmt;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;
use t0_core::{T0Config, expand_tilde};

const T0_MANAGED_KEY: &str = "_t0_managed";
const CLAUDE_EVENTS: &[&str] = &[
    "PreToolUse",
    "PostToolUse",
    "PermissionRequest",
    "Notification",
    "Stop",
];
const CODEX_EVENTS: &[&str] = &["UserPromptSubmit", "PermissionRequest", "Stop"];
const AGY_EVENTS: &[&str] = &["BeforeAgent", "PreToolUse", "AfterAgent", "Stop"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentState {
    Working,
    WaitingApproval,
    WaitingQuestion,
    Idle,
    Done,
    Error,
}

impl AgentState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Working => "working",
            Self::WaitingApproval => "waiting_approval",
            Self::WaitingQuestion => "waiting_question",
            Self::Idle => "idle",
            Self::Done => "done",
            Self::Error => "error",
        }
    }

    pub fn from_str_lossy(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "working" => Self::Working,
            "waiting_approval" => Self::WaitingApproval,
            "waiting_question" => Self::WaitingQuestion,
            "idle" => Self::Idle,
            "done" => Self::Done,
            "error" => Self::Error,
            _ => Self::Idle,
        }
    }
}

impl fmt::Display for AgentState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HookEnvelope {
    pub provider: String,
    pub profile: Option<String>,
    pub pane_id: Option<String>,
    pub cwd: Option<String>,
    pub event_type: Option<String>,
    pub state: AgentState,
    pub reason: Option<String>,
    #[serde(default)]
    pub session_file: Option<String>,
    pub payload: Value,
}

fn extract_session_file(payload: &Value) -> Option<String> {
    str_field(
        payload,
        &["transcript_path", "session_file", "session_path"],
    )
    .map(str::to_string)
}

fn str_field<'a>(payload: &'a Value, keys: &[&str]) -> Option<&'a str> {
    for key in keys {
        if let Some(s) = payload.get(*key).and_then(Value::as_str) {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                return Some(trimmed);
            }
        }
    }
    None
}

fn is_question_tool(tool_name: &str) -> bool {
    let lower = tool_name.to_ascii_lowercase();
    lower == "askuserquestion"
        || lower == "ask_user_question"
        || lower == "ask_user"
        || lower == "request_user_input"
}

fn payload_has_error(payload: &Value) -> bool {
    if payload.get("is_error").and_then(Value::as_bool) == Some(true) {
        return true;
    }
    if let Some(err) = payload.get("error") {
        if let Some(s) = err.as_str() {
            return !s.trim().is_empty();
        }
        if err.is_object() || err.as_bool() == Some(true) {
            return true;
        }
    }
    if let Some(reason) = str_field(payload, &["stop_reason", "stopReason"]) {
        let lower = reason.to_ascii_lowercase();
        if lower.contains("error") || lower.contains("fail") {
            return true;
        }
    }
    false
}

/// Normalizes provider-specific hook payloads into a uniform `(AgentState, Option<reason>)`.
pub fn normalize_hook_event(provider: &str, payload: &Value) -> (AgentState, Option<String>) {
    let provider_norm = provider.trim().to_ascii_lowercase();
    let event = str_field(
        payload,
        &[
            "hook_event_name",
            "hookEventName",
            "event_type",
            "event",
            "type",
        ],
    )
    .unwrap_or("");
    let event_lower = event.to_ascii_lowercase();
    let tool = str_field(payload, &["tool_name", "toolName", "tool"]);
    let message = str_field(payload, &["message", "reason", "prompt", "error"]);
    let notif_type = str_field(payload, &["notification_type", "notificationType"])
        .map(|s| s.to_ascii_lowercase());

    match provider_norm.as_str() {
        "claude" => match event_lower.as_str() {
            "pretooluse" | "pre_tool_use" => {
                if let Some(t) = tool
                    && is_question_tool(t)
                {
                    let detail = payload
                        .get("tool_input")
                        .and_then(|ti| str_field(ti, &["question", "prompt"]))
                        .or(message)
                        .unwrap_or(t);
                    return (AgentState::WaitingQuestion, Some(detail.to_string()));
                }
                (
                    AgentState::Working,
                    tool.map(|t| format!("tool:{t}"))
                        .or_else(|| Some("pre_tool_use".into())),
                )
            }
            "posttooluse" | "post_tool_use" => {
                if payload_has_error(payload) {
                    (
                        AgentState::Error,
                        message
                            .or(tool)
                            .map(str::to_string)
                            .or_else(|| Some("tool_error".into())),
                    )
                } else {
                    (
                        AgentState::Working,
                        tool.map(|t| format!("tool:{t}"))
                            .or_else(|| Some("post_tool_use".into())),
                    )
                }
            }
            "permissionrequest" | "permission_request" => (
                AgentState::WaitingApproval,
                tool.map(|t| format!("approve:{t}"))
                    .or_else(|| message.map(str::to_string))
                    .or_else(|| Some("permission_request".into())),
            ),
            "notification" => {
                let nt = notif_type.as_deref().unwrap_or("");
                let msg_lower = message.unwrap_or("").to_ascii_lowercase();
                if nt.contains("permission")
                    || msg_lower.contains("permission")
                    || msg_lower.contains("approve")
                    || msg_lower.contains("approval")
                {
                    (
                        AgentState::WaitingApproval,
                        message.map(str::to_string).or_else(|| notif_type.clone()),
                    )
                } else if nt.contains("idle") {
                    (AgentState::Idle, message.map(str::to_string))
                } else {
                    (
                        AgentState::WaitingQuestion,
                        message.map(str::to_string).or(notif_type),
                    )
                }
            }
            "userpromptsubmit" | "user_prompt_submit" => {
                (AgentState::Working, Some("user_prompt".into()))
            }
            "stop" | "subagentstop" | "subagent_stop" => {
                if payload_has_error(payload) {
                    (
                        AgentState::Error,
                        message
                            .or_else(|| str_field(payload, &["stop_reason", "stopReason"]))
                            .map(str::to_string),
                    )
                } else {
                    (
                        AgentState::Done,
                        str_field(payload, &["stop_reason", "stopReason"])
                            .or(message)
                            .map(str::to_string),
                    )
                }
            }
            _ => normalize_generic_event(&event_lower, tool, message, payload),
        },
        "codex" => match event_lower.as_str() {
            "user_prompt_submit" | "userpromptsubmit" | "turn_start" | "pre_tool_use"
            | "pretooluse" => {
                if let Some(t) = tool
                    && is_question_tool(t)
                {
                    return (
                        AgentState::WaitingQuestion,
                        message.or(Some(t)).map(str::to_string),
                    );
                }
                (
                    AgentState::Working,
                    tool.map(|t| format!("tool:{t}"))
                        .or_else(|| message.map(str::to_string))
                        .or_else(|| Some("working".into())),
                )
            }
            "permission_request"
            | "permissionrequest"
            | "approval_required"
            | "exec_approval_request" => (
                AgentState::WaitingApproval,
                tool.map(|t| format!("approve:{t}"))
                    .or_else(|| message.map(str::to_string))
                    .or_else(|| Some("permission_request".into())),
            ),
            "question" | "ask_user" | "input_required" | "waiting_question" => (
                AgentState::WaitingQuestion,
                message
                    .map(str::to_string)
                    .or_else(|| Some("question".into())),
            ),
            "stop" | "agent-turn-complete" | "turn_complete" => {
                if payload_has_error(payload) {
                    (AgentState::Error, message.map(str::to_string))
                } else {
                    (AgentState::Done, message.map(str::to_string))
                }
            }
            "interrupt" | "interrupted" | "cancelled" => (
                AgentState::Idle,
                message
                    .map(str::to_string)
                    .or_else(|| Some("interrupted".into())),
            ),
            "error" | "failed" => (AgentState::Error, message.map(str::to_string)),
            _ => normalize_generic_event(&event_lower, tool, message, payload),
        },
        "agy" | "antigravity" | "gemini" => match event_lower.as_str() {
            "beforeagent" | "before_agent" => (
                AgentState::Working,
                message
                    .map(str::to_string)
                    .or_else(|| Some("before_agent".into())),
            ),
            "pretooluse" | "pre_tool_use" | "beforetool" | "before_tool" => {
                if let Some(t) = tool
                    && is_question_tool(t)
                {
                    return (
                        AgentState::WaitingQuestion,
                        message.or(Some(t)).map(str::to_string),
                    );
                }
                (
                    AgentState::Working,
                    tool.map(|t| format!("tool:{t}"))
                        .or_else(|| Some("pre_tool_use".into())),
                )
            }
            "permissionrequest" | "permission_request" => (
                AgentState::WaitingApproval,
                tool.map(|t| format!("approve:{t}"))
                    .or_else(|| message.map(str::to_string)),
            ),
            "afteragent" | "after_agent" => {
                if payload_has_error(payload) {
                    (AgentState::Error, message.map(str::to_string))
                } else {
                    (
                        AgentState::Idle,
                        message
                            .map(str::to_string)
                            .or_else(|| Some("after_agent".into())),
                    )
                }
            }
            "stop" => {
                if payload_has_error(payload) {
                    (AgentState::Error, message.map(str::to_string))
                } else {
                    (AgentState::Done, message.map(str::to_string))
                }
            }
            "error" => (AgentState::Error, message.map(str::to_string)),
            _ => normalize_generic_event(&event_lower, tool, message, payload),
        },
        _ => normalize_generic_event(&event_lower, tool, message, payload),
    }
}

fn normalize_generic_event(
    event_lower: &str,
    tool: Option<&str>,
    message: Option<&str>,
    payload: &Value,
) -> (AgentState, Option<String>) {
    if payload_has_error(payload) || event_lower.contains("error") {
        return (AgentState::Error, message.map(str::to_string));
    }
    if event_lower.contains("permission") || event_lower.contains("approval") {
        return (
            AgentState::WaitingApproval,
            tool.or(message).map(str::to_string),
        );
    }
    if event_lower.contains("question") || tool.map(is_question_tool).unwrap_or(false) {
        return (
            AgentState::WaitingQuestion,
            message.or(tool).map(str::to_string),
        );
    }
    if event_lower.contains("stop") || event_lower.contains("complete") {
        return (AgentState::Done, message.map(str::to_string));
    }
    if event_lower.contains("idle") || event_lower.contains("interrupt") {
        return (AgentState::Idle, message.map(str::to_string));
    }
    (
        AgentState::Working,
        tool.map(|t| format!("tool:{t}"))
            .or_else(|| message.map(str::to_string)),
    )
}

fn detect_pane_id() -> Option<String> {
    for var in ["WEZTERM_PANE", "KITTY_WINDOW_ID", "TMUX_PANE", "WT_SESSION"] {
        if let Ok(v) = std::env::var(var) {
            let trimmed = v.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

fn detect_profile_name(provider: &str) -> Option<String> {
    if let Ok(v) = std::env::var("T0_PROFILE") {
        let trimmed = v.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }
    let home_var = match provider.to_ascii_lowercase().as_str() {
        "codex" => std::env::var("CODEX_HOME").ok(),
        "claude" => std::env::var("CLAUDE_CONFIG_DIR").ok(),
        _ => std::env::var("CODEX_HOME")
            .ok()
            .or_else(|| std::env::var("CLAUDE_CONFIG_DIR").ok()),
    };
    if let Some(path_str) = home_var {
        let p = Path::new(path_str.trim());
        if let Some(dir_name) = p.file_name().and_then(|s| s.to_str()) {
            if let Some(suffix) = dir_name.strip_prefix(".codex_") {
                return Some(format!("codex-{suffix}"));
            }
            if let Some(suffix) = dir_name.strip_prefix(".claude_") {
                return Some(format!("claude-{suffix}"));
            }
            if dir_name == ".codex" {
                return Some("codex".into());
            }
            if dir_name == ".claude" {
                return Some("claude".into());
            }
            return Some(dir_name.to_string());
        }
    }
    None
}

/// Hook stdin entrypoint (`t0 hook <provider>`).
/// Security & Zero-Harness invariants:
/// - Caps stdin read to `max_bytes` to prevent memory DoS.
/// - Posts normalized state to `endpoint_url` with strict 25ms timeout.
/// - NEVER writes anything to stdout (would corrupt `PreToolUse` hook protocols).
/// - Always returns `Ok(())` even if the local daemon is down or stdin is malformed.
pub fn handle_hook_stdin(provider: &str, endpoint_url: &str, max_bytes: usize) -> Result<()> {
    // Reserve headroom for envelope metadata so serialized JSON stays within the server 256 KiB limit.
    const ENVELOPE_HEADROOM: usize = 8 * 1024;
    let cap = max_bytes.min(256 * 1024 - ENVELOPE_HEADROOM);
    let mut buf = Vec::with_capacity(cap.min(4096));
    let _ = std::io::stdin()
        .take((cap + 1) as u64)
        .read_to_end(&mut buf);
    if buf.len() > cap {
        // Oversized input: drop instead of posting truncated or empty `{}` state.
        return Ok(());
    }

    let payload: Value = if buf.is_empty() {
        json!({})
    } else {
        let Ok(parsed) = serde_json::from_slice(&buf) else {
            return Ok(());
        };
        parsed
    };

    let event_type = str_field(
        &payload,
        &[
            "hook_event_name",
            "hookEventName",
            "event_type",
            "event",
            "type",
        ],
    )
    .map(str::to_string);
    let (state, reason) = normalize_hook_event(provider, &payload);
    let cwd = str_field(&payload, &["cwd", "working_directory"])
        .map(str::to_string)
        .or_else(|| {
            std::env::current_dir()
                .ok()
                .map(|p| p.to_string_lossy().to_string())
        });

    let session_file = extract_session_file(&payload);

    let envelope = HookEnvelope {
        provider: provider.to_ascii_lowercase(),
        profile: detect_profile_name(provider),
        pane_id: detect_pane_id(),
        cwd,
        event_type,
        state,
        reason,
        session_file,
        payload,
    };

    if let Ok(client) = reqwest::blocking::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_millis(25))
        .connect_timeout(Duration::from_millis(20))
        .build()
    {
        let _ = client.post(endpoint_url).json(&envelope).send();
    }

    Ok(())
}

// -------------------------------------------------------------------------
// Idempotent hook installer / uninstaller
// -------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct HookTarget {
    provider: String,
    file_path: PathBuf,
    events: &'static [&'static str],
}

fn collect_hook_targets(cfg: &T0Config) -> Vec<HookTarget> {
    let mut seen = HashSet::new();
    let mut targets = Vec::new();

    for profile in &cfg.profiles {
        let Some(ref raw_home) = profile.home else {
            continue;
        };
        let home_path = expand_tilde(raw_home);
        let provider = profile.provider.to_ascii_lowercase();
        let (file_path, events): (PathBuf, &'static [&'static str]) = match provider.as_str() {
            "claude" => (home_path.join("settings.json"), CLAUDE_EVENTS),
            "codex" => (home_path.join("hooks.json"), CODEX_EVENTS),
            "agy" | "antigravity" | "gemini" => (home_path.join("settings.json"), AGY_EVENTS),
            _ => continue,
        };
        if seen.insert(file_path.clone()) {
            targets.push(HookTarget {
                provider,
                file_path,
                events,
            });
        }
    }

    targets
}

fn format_hook_command(t0_exe: &Path, provider: &str) -> String {
    let exe = t0_exe.to_string_lossy();
    let escaped = exe.replace('"', "\\\"");
    format!("\"{escaped}\" hook {provider}")
}

fn is_t0_command(cmd: &str) -> bool {
    let trimmed = cmd.trim();
    // Narrow exact legacy match: avoid stripping unrelated user commands that merely mention "t0 hook".
    let lower = trimmed.to_ascii_lowercase();
    let suffix_match = |p: &str| {
        lower == format!("t0 hook {p}")
            || lower == format!("t0.exe hook {p}")
            || lower.ends_with(&format!("/t0\" hook {p}"))
            || lower.ends_with(&format!("\\t0\" hook {p}"))
            || lower.ends_with(&format!("\\t0.exe\" hook {p}"))
            || lower.ends_with(&format!("/t0 hook {p}"))
            || lower.ends_with(&format!("\\t0 hook {p}"))
            || lower.ends_with(&format!("\\t0.exe hook {p}"))
            || lower == format!("\"t0\" hook {p}")
            || lower == format!("\"t0.exe\" hook {p}")
    };
    suffix_match("claude") || suffix_match("codex") || suffix_match("agy")
}

fn is_t0_managed_entry(val: &Value) -> bool {
    if val.get(T0_MANAGED_KEY).and_then(Value::as_bool) == Some(true) {
        return true;
    }
    if let Some(cmd) = val.get("command").and_then(Value::as_str)
        && is_t0_command(cmd)
    {
        return true;
    }
    if let Some(inner) = val.get("hooks").and_then(Value::as_array)
        && !inner.is_empty()
        && inner.iter().all(is_t0_managed_entry)
    {
        return true;
    }
    false
}

fn build_t0_hook_entry(provider: &str, t0_exe: &Path) -> Value {
    let cmd = format_hook_command(t0_exe, provider);
    json!({
        "matcher": "*",
        "_t0_managed": true,
        "hooks": [
            {
                "type": "command",
                "command": cmd,
                "_t0_managed": true
            }
        ]
    })
}

fn ensure_first_backup(path: &Path) -> Result<Option<PathBuf>> {
    if let Ok(meta) = fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() {
            anyhow::bail!(
                "refusing to back up symlinked hook config {}",
                path.display()
            );
        }
    } else {
        return Ok(None);
    }
    let Some(parent) = path.parent() else {
        return Ok(None);
    };
    let Some(file_name) = path.file_name().and_then(|s| s.to_str()) else {
        return Ok(None);
    };
    let prefix = format!("{file_name}.");
    if let Ok(entries) = fs::read_dir(parent) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with(&prefix) && name.ends_with(".t0.bak") {
                return Ok(None);
            }
        }
    }
    let ts = Utc::now().format("%Y%m%dT%H%M%SZ");
    let backup = parent.join(format!("{file_name}.{ts}.t0.bak"));
    fs::copy(path, &backup)
        .with_context(|| format!("creating hook backup {}", backup.display()))?;
    Ok(Some(backup))
}

fn write_json_atomic(path: &Path, value: &Value) -> Result<()> {
    use std::io::Write;

    if let Ok(meta) = fs::symlink_metadata(path)
        && meta.file_type().is_symlink()
    {
        anyhow::bail!(
            "refusing to overwrite symlinked hook config {}",
            path.display()
        );
    }
    let existing_perms = fs::symlink_metadata(path).ok().map(|m| m.permissions());

    let parent = path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("hook path has no parent: {}", path.display()))?;
    fs::create_dir_all(parent)
        .with_context(|| format!("creating directory {}", parent.display()))?;

    let serialized = serde_json::to_string_pretty(value).context("serializing hook config JSON")?;
    let body = format!("{serialized}\n");
    let fname = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("hooks.json");
    let tmp = parent.join(format!(
        ".{fname}.t0.{}-{}.tmp",
        std::process::id(),
        Utc::now().timestamp_nanos_opt().unwrap_or(0)
    ));
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp)
        .with_context(|| format!("creating temp hook file {}", tmp.display()))?;
    if let Err(err) = f.write_all(body.as_bytes()).and_then(|()| f.sync_all()) {
        drop(f);
        let _ = fs::remove_file(&tmp);
        return Err(err).with_context(|| format!("writing temp hook file {}", tmp.display()));
    }
    drop(f);
    if let Some(perms) = existing_perms {
        let _ = fs::set_permissions(&tmp, perms);
    }
    if let Err(err) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(err).with_context(|| format!("replacing hook file {}", path.display()));
    }
    Ok(())
}

fn read_json_object(path: &Path) -> Result<Map<String, Value>> {
    if !path.exists() {
        return Ok(Map::new());
    }
    let raw = fs::read_to_string(path)
        .with_context(|| format!("reading existing hook config {}", path.display()))?;
    if raw.trim().is_empty() {
        return Ok(Map::new());
    }
    let val: Value = serde_json::from_str(&raw)
        .with_context(|| format!("parsing JSON in {}", path.display()))?;
    match val {
        Value::Object(map) => Ok(map),
        _ => anyhow::bail!("expected JSON object in {}", path.display()),
    }
}

/// Idempotently installs `t0 hook <provider>` entries into each configured Claude/Codex/Antigravity profile.
/// Creates a timestamped `.t0.bak` backup before first write and preserves all pre-existing hooks.
pub fn install_hooks(cfg: &T0Config, t0_exe: &Path) -> Result<Vec<String>> {
    let mut actions = Vec::new();
    for target in collect_hook_targets(cfg) {
        let mut root = read_json_object(&target.file_path)?;
        let hooks_val = root
            .entry("hooks".to_string())
            .or_insert_with(|| Value::Object(Map::new()));
        if !hooks_val.is_object() {
            anyhow::bail!(
                "refusing to overwrite non-object 'hooks' field in {}",
                target.file_path.display()
            );
        }
        let Some(hooks_obj) = hooks_val.as_object_mut() else {
            continue;
        };

        let desired = build_t0_hook_entry(&target.provider, t0_exe);
        let mut changed = !target.file_path.exists();

        for &event in target.events {
            let arr_val = hooks_obj
                .entry(event.to_string())
                .or_insert_with(|| Value::Array(Vec::new()));
            if !arr_val.is_array() {
                anyhow::bail!(
                    "refusing to overwrite non-array hook event '{event}' in {}",
                    target.file_path.display()
                );
            }
            let Some(arr) = arr_val.as_array_mut() else {
                continue;
            };

            let original = arr.clone();
            arr.retain(|entry| !is_t0_managed_entry(entry));
            arr.push(desired.clone());
            if *arr != original {
                changed = true;
            }
        }

        if changed {
            if let Some(bak) = ensure_first_backup(&target.file_path)? {
                actions.push(format!("backup: {}", bak.display()));
            }
            write_json_atomic(&target.file_path, &Value::Object(root))?;
            actions.push(format!(
                "installed {} hooks in {}",
                target.provider,
                target.file_path.display()
            ));
        } else {
            actions.push(format!(
                "unchanged {} hooks in {}",
                target.provider,
                target.file_path.display()
            ));
        }
    }
    Ok(actions)
}

/// Surgically removes ONLY `t0`-managed hook entries while keeping all pre-existing hooks intact.
pub fn uninstall_hooks(cfg: &T0Config) -> Result<Vec<String>> {
    let mut actions = Vec::new();
    for target in collect_hook_targets(cfg) {
        if !target.file_path.exists() {
            continue;
        }
        let mut root = read_json_object(&target.file_path)?;
        let mut changed = false;

        if let Some(hooks_obj) = root.get_mut("hooks").and_then(Value::as_object_mut) {
            let mut empty_events = Vec::new();
            for (event, val) in hooks_obj.iter_mut() {
                let Some(arr) = val.as_array_mut() else {
                    continue;
                };
                let before_len = arr.len();
                let mut cleaned = Vec::with_capacity(arr.len());
                for mut entry in arr.drain(..) {
                    if is_t0_managed_entry(&entry) {
                        changed = true;
                        continue;
                    }
                    // Also handle mixed matcher objects where a user hook and t0 hook share an inner array.
                    if let Some(inner) = entry.get_mut("hooks").and_then(Value::as_array_mut) {
                        let inner_before = inner.len();
                        inner.retain(|h| !is_t0_managed_entry(h));
                        if inner.len() != inner_before {
                            changed = true;
                        }
                    }
                    cleaned.push(entry);
                }
                if cleaned.len() != before_len {
                    changed = true;
                }
                *arr = cleaned;
                if arr.is_empty() {
                    empty_events.push(event.clone());
                }
            }
            for ev in empty_events {
                hooks_obj.remove(&ev);
            }
        }

        if changed {
            write_json_atomic(&target.file_path, &Value::Object(root))?;
            actions.push(format!(
                "uninstalled {} hooks from {}",
                target.provider,
                target.file_path.display()
            ));
        }
    }
    Ok(actions)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use t0_core::{GeneralConfig, HooksConfig, ProfileConfig, ServerConfig};

    fn make_temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "t0-agents-hooks-{label}-{}-{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn test_hooks_install_uninstall_preserves_existing_hooks_and_is_idempotent() {
        let root = make_temp_dir("idempotent");
        let claude_home = root.join(".claude_test");
        let codex_home = root.join(".codex_test");
        fs::create_dir_all(&claude_home).unwrap();
        fs::create_dir_all(&codex_home).unwrap();

        let claude_settings = claude_home.join("settings.json");
        let codex_hooks = codex_home.join("hooks.json");

        let pre_claude = json!({
            "theme": "dark",
            "hooks": {
                "PreToolUse": [
                    {
                        "matcher": "Bash",
                        "hooks": [
                            { "type": "command", "command": "orca-hook pre-tool" }
                        ]
                    }
                ]
            }
        });
        fs::write(
            &claude_settings,
            serde_json::to_string_pretty(&pre_claude).unwrap(),
        )
        .unwrap();

        let pre_codex = json!({
            "hooks": {
                "Stop": [
                    {
                        "matcher": "*",
                        "hooks": [
                            { "type": "command", "command": "codex-desktop-notify" }
                        ]
                    }
                ]
            }
        });
        fs::write(
            &codex_hooks,
            serde_json::to_string_pretty(&pre_codex).unwrap(),
        )
        .unwrap();

        let cfg = T0Config {
            general: GeneralConfig::default(),
            server: ServerConfig::default(),
            hooks: HooksConfig {
                enabled: true,
                notify: Default::default(),
            },
            telegram: Default::default(),
            hosts: BTreeMap::new(),
            projects: Vec::new(),
            profiles: vec![
                ProfileConfig {
                    key: "1".into(),
                    group: "CLAUDE".into(),
                    name: "claude".into(),
                    provider: "claude".into(),
                    shell_command: "claude".into(),
                    spawn_args: vec!["claude".into()],
                    home: Some(claude_home.to_string_lossy().to_string()),
                    env: BTreeMap::new(),
                    access_mode: Default::default(),
                    billing_mode: Default::default(),
                    daily_token_budget: None,
                },
                ProfileConfig {
                    key: "2".into(),
                    group: "CODEX".into(),
                    name: "codex".into(),
                    provider: "codex".into(),
                    shell_command: "codex".into(),
                    spawn_args: vec!["codex".into()],
                    home: Some(codex_home.to_string_lossy().to_string()),
                    env: BTreeMap::new(),
                    access_mode: Default::default(),
                    billing_mode: Default::default(),
                    daily_token_budget: None,
                },
            ],
            shells: Vec::new(),
        };

        let exe = Path::new("C:/bin/t0.exe");
        install_hooks(&cfg, exe).expect("first install");
        install_hooks(&cfg, exe).expect("second idempotent install");

        // Verify backups were created exactly once per pre-existing file.
        let claude_backups: Vec<_> = fs::read_dir(&claude_home)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().ends_with(".t0.bak"))
            .collect();
        let codex_backups: Vec<_> = fs::read_dir(&codex_home)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().ends_with(".t0.bak"))
            .collect();
        assert_eq!(claude_backups.len(), 1);
        assert_eq!(codex_backups.len(), 1);

        // Verify Claude settings still have theme + Orca hook + exactly ONE t0 hook on PreToolUse.
        let installed_claude: Value =
            serde_json::from_str(&fs::read_to_string(&claude_settings).unwrap()).unwrap();
        assert_eq!(installed_claude["theme"], "dark");
        let pre_tool_arr = installed_claude["hooks"]["PreToolUse"].as_array().unwrap();
        assert_eq!(pre_tool_arr.len(), 2);
        assert_eq!(pre_tool_arr[0]["hooks"][0]["command"], "orca-hook pre-tool");
        assert_eq!(pre_tool_arr[1]["_t0_managed"], true);

        // Verify Codex hooks still have desktop notify + exactly ONE t0 hook on Stop.
        let installed_codex: Value =
            serde_json::from_str(&fs::read_to_string(&codex_hooks).unwrap()).unwrap();
        let stop_arr = installed_codex["hooks"]["Stop"].as_array().unwrap();
        assert_eq!(stop_arr.len(), 2);
        assert_eq!(stop_arr[0]["hooks"][0]["command"], "codex-desktop-notify");
        assert_eq!(stop_arr[1]["_t0_managed"], true);

        // Uninstall must remove ONLY t0 entries and keep pre-existing hooks intact.
        uninstall_hooks(&cfg).expect("uninstall");

        let after_claude: Value =
            serde_json::from_str(&fs::read_to_string(&claude_settings).unwrap()).unwrap();
        assert_eq!(after_claude["theme"], "dark");
        let after_pre_tool = after_claude["hooks"]["PreToolUse"].as_array().unwrap();
        assert_eq!(after_pre_tool.len(), 1);
        assert_eq!(
            after_pre_tool[0]["hooks"][0]["command"],
            "orca-hook pre-tool"
        );
        assert!(after_claude["hooks"].get("Stop").is_none());

        let after_codex: Value =
            serde_json::from_str(&fs::read_to_string(&codex_hooks).unwrap()).unwrap();
        let after_stop = after_codex["hooks"]["Stop"].as_array().unwrap();
        assert_eq!(after_stop.len(), 1);
        assert_eq!(after_stop[0]["hooks"][0]["command"], "codex-desktop-notify");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_hook_normalization_distinguishes_approval_vs_question_vs_working() {
        let (st, _) = normalize_hook_event(
            "claude",
            &json!({"hook_event_name": "PermissionRequest", "tool_name": "Bash"}),
        );
        assert_eq!(st, AgentState::WaitingApproval);

        let (st, reason) = normalize_hook_event(
            "claude",
            &json!({
                "hook_event_name": "PreToolUse",
                "tool_name": "AskUserQuestion",
                "tool_input": { "question": "Proceed with deploy?" }
            }),
        );
        assert_eq!(st, AgentState::WaitingQuestion);
        assert_eq!(reason.as_deref(), Some("Proceed with deploy?"));

        let (st, _) = normalize_hook_event(
            "claude",
            &json!({"hook_event_name": "PreToolUse", "tool_name": "Read"}),
        );
        assert_eq!(st, AgentState::Working);

        let (st, _) = normalize_hook_event("claude", &json!({"hook_event_name": "Stop"}));
        assert_eq!(st, AgentState::Done);

        let (st, _) = normalize_hook_event(
            "codex",
            &json!({"event": "permission_request", "tool_name": "shell"}),
        );
        assert_eq!(st, AgentState::WaitingApproval);

        let (st, _) = normalize_hook_event("codex", &json!({"event": "user_prompt_submit"}));
        assert_eq!(st, AgentState::Working);

        let (st, _) = normalize_hook_event("codex", &json!({"event": "interrupt"}));
        assert_eq!(st, AgentState::Idle);

        let (st, _) = normalize_hook_event("agy", &json!({"hook_event_name": "BeforeAgent"}));
        assert_eq!(st, AgentState::Working);

        let (st, _) = normalize_hook_event("agy", &json!({"hook_event_name": "AfterAgent"}));
        assert_eq!(st, AgentState::Idle);
    }

    #[test]
    fn test_hook_envelope_session_file_backwards_compat_and_extraction() {
        // Legacy JSON without `session_file` deserializes cleanly to `None`.
        let legacy_json = json!({
            "provider": "claude",
            "profile": "claude",
            "pane_id": "1",
            "cwd": "/repo",
            "event_type": "PreToolUse",
            "state": "working",
            "reason": "tool:Read",
            "payload": { "hook_event_name": "PreToolUse" }
        });
        let legacy_env: HookEnvelope =
            serde_json::from_value(legacy_json).expect("deserialize legacy HookEnvelope");
        assert_eq!(legacy_env.session_file, None);

        // Payload extraction prefers `transcript_path` and falls back to `session_file` / `session_path`.
        let payload = json!({
            "hook_event_name": "PreToolUse",
            "transcript_path": "C:/Users/demo/.claude/projects/app/abc.jsonl"
        });
        assert_eq!(
            extract_session_file(&payload).as_deref(),
            Some("C:/Users/demo/.claude/projects/app/abc.jsonl")
        );
        assert_eq!(
            extract_session_file(&json!({ "session_file": " /tmp/s.jsonl " })).as_deref(),
            Some("/tmp/s.jsonl")
        );
        assert_eq!(
            extract_session_file(&json!({ "session_path": "/tmp/p.jsonl" })).as_deref(),
            Some("/tmp/p.jsonl")
        );
        assert_eq!(
            extract_session_file(&json!({ "transcript_path": "   " })),
            None
        );
    }
}
