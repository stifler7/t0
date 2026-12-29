use anyhow::{Result, anyhow};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;
use t0_agents::{
    GuardrailDecision, HookEnvelope, QuotaStatus, compute_usage_analytics,
    evaluate_profile_guardrail_for_config, evaluate_quota_guardrail, fetch_live_quotas,
    normalize_hook_event, read_recent_transcript, read_transcript_file_confined,
    recommend_next_profile_guarded, scan_all_profiles,
};
use t0_bots::{
    BotPersona, TelegramBridge, TelegramCommand, TelegramConfig, authorize_sender,
    default_bots_dir, discover_bots, parse_callback_data, parse_telegram_command,
    send_webhook_notification, validate_bot_name, validate_webhook_url,
};
use t0_core::{AccessMode, ProfileConfig, T0Config, expand_tilde};
use t0_orch::OrchEngine;
use t0_server::{
    DaemonBridge, ServerState, cwd_project_leaf, load_or_create_token, pairing_url,
    profiles_to_json, render_pairing_qr, resolve_bind_addr, serve,
};
use t0_store::Store;
use t0_terminal::launch::{LaunchOptions, build_profile_spawn_args_with_options};
use t0_terminal::{SplitDirection, TerminalBackend};

pub struct FullDaemonBridge {
    backend: Arc<dyn TerminalBackend>,
    store: Arc<Store>,
    config: T0Config,
}

impl FullDaemonBridge {
    pub fn new(backend: Arc<dyn TerminalBackend>, store: Arc<Store>, config: T0Config) -> Self {
        Self {
            backend,
            store,
            config,
        }
    }

    fn approval_seq_for_pane(&self, pane_id: &str, allow: bool) -> &'static str {
        if let Ok(states) = self.store.list_pane_states()
            && let Some(st) = states.into_iter().find(|s| s.pane_id == pane_id)
            && st.provider.as_deref() == Some("claude")
        {
            return if allow { "1\r" } else { "n\r" };
        }
        if cfg!(windows) {
            if allow { "y\r" } else { "n\r" }
        } else if allow {
            "y\n"
        } else {
            "n\n"
        }
    }

    fn resolve_profile(&self, profile: &str) -> Result<ProfileConfig> {
        self.config
            .profiles
            .iter()
            .find(|p| p.name.eq_ignore_ascii_case(profile) || p.key == profile)
            .cloned()
            .ok_or_else(|| anyhow!("unknown profile '{profile}'"))
    }

    pub(crate) fn check_profile_guardrail(
        &self,
        profile: &ProfileConfig,
        is_automated_bot: bool,
        ignore_quota: bool,
    ) -> Result<Option<String>> {
        enforce_profile_guardrail(
            &self.config,
            &self.store,
            profile,
            is_automated_bot,
            ignore_quota,
        )
    }

    pub fn execute_bot(
        &self,
        name: &str,
        trigger: &str,
        slot_key: Option<&str>,
        trigger_message: Option<&str>,
    ) -> Result<Value> {
        self.execute_bot_capped(name, trigger, slot_key, trigger_message, None)
    }

    pub fn execute_bot_with_quota(
        &self,
        name: &str,
        trigger: &str,
        slot_key: Option<&str>,
        trigger_message: Option<&str>,
        ignore_quota: bool,
    ) -> Result<Value> {
        self.execute_bot_in_dir_capped_opts(
            &default_bots_dir(),
            name,
            trigger,
            slot_key,
            trigger_message,
            None,
            ignore_quota,
        )
    }

    pub fn execute_bot_capped(
        &self,
        name: &str,
        trigger: &str,
        slot_key: Option<&str>,
        trigger_message: Option<&str>,
        ceiling: Option<AccessMode>,
    ) -> Result<Value> {
        self.execute_bot_in_dir_capped(
            &default_bots_dir(),
            name,
            trigger,
            slot_key,
            trigger_message,
            ceiling,
        )
    }

    #[cfg(test)]
    pub(crate) fn execute_bot_in_dir(
        &self,
        bots_dir: &Path,
        name: &str,
        trigger: &str,
        slot_key: Option<&str>,
        trigger_message: Option<&str>,
    ) -> Result<Value> {
        self.execute_bot_in_dir_capped(bots_dir, name, trigger, slot_key, trigger_message, None)
    }

    pub(crate) fn execute_bot_in_dir_capped(
        &self,
        bots_dir: &Path,
        name: &str,
        trigger: &str,
        slot_key: Option<&str>,
        trigger_message: Option<&str>,
        ceiling: Option<AccessMode>,
    ) -> Result<Value> {
        self.execute_bot_in_dir_capped_opts(
            bots_dir,
            name,
            trigger,
            slot_key,
            trigger_message,
            ceiling,
            false,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn execute_bot_in_dir_capped_opts(
        &self,
        bots_dir: &Path,
        name: &str,
        trigger: &str,
        slot_key: Option<&str>,
        trigger_message: Option<&str>,
        ceiling: Option<AccessMode>,
        ignore_quota: bool,
    ) -> Result<Value> {
        validate_bot_name(name)?;
        let bots = discover_bots(bots_dir)?;
        let bot = bots
            .into_iter()
            .find(|b| b.config.name == name)
            .ok_or_else(|| anyhow!("bot '{name}' not found"))?;

        if trigger == "cron" && !bot.config.enabled {
            return Ok(json!({
                "skipped": true,
                "bot": name,
                "reason": "bot disabled"
            }));
        }

        let explicit_mode = match bot
            .config
            .access_mode
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(raw) => Some(AccessMode::from_str(raw)?),
            None => None,
        };
        let base_mode = explicit_mode.unwrap_or(self.config.general.default_access_mode);
        let access_mode = if let Some(ceil) = ceiling {
            let capped = base_mode.cap(ceil);
            if capped != base_mode {
                return Err(anyhow!(
                    "access denied: bot '{}' access mode '{}' exceeds MCP ceiling '{}'",
                    bot.config.name,
                    base_mode,
                    ceil
                ));
            }
            capped
        } else {
            base_mode
        };

        if let Ok(prof) = self.resolve_profile(&bot.config.profile)
            && let Err(err) = self.check_profile_guardrail(&prof, true, ignore_quota)
        {
            if trigger == "cron" {
                let reason = truncate_utf8_owned(&err.to_string(), 1024);
                let Some(run_id) = self.store.claim_bot_run(name, trigger, slot_key)? else {
                    return Ok(json!({
                        "skipped": true,
                        "bot": name,
                        "reason": "slot already claimed"
                    }));
                };
                self.store
                    .finish_bot_run(run_id, "skipped", None, Some(&reason))?;
                return Ok(json!({
                    "bot_run_id": run_id,
                    "bot": name,
                    "status": "skipped",
                    "skipped": true,
                    "reason": reason,
                }));
            }
            return Err(err);
        }

        let Some(run_id) = self.store.claim_bot_run(name, trigger, slot_key)? else {
            return Ok(json!({
                "skipped": true,
                "bot": name,
                "reason": "slot already claimed"
            }));
        };

        let precheck_ok = match bot.run_precheck() {
            Ok(ok) => ok,
            Err(err) => {
                let msg = truncate_utf8_owned(&err.to_string(), 1024);
                let _ = self
                    .store
                    .finish_bot_run(run_id, "failed", None, Some(&msg));
                return Err(err);
            }
        };
        if !precheck_ok {
            let reason = "precheck returned empty/nonzero";
            self.store
                .finish_bot_run(run_id, "skipped", None, Some(reason))?;
            return Ok(json!({
                "bot_run_id": run_id,
                "bot": name,
                "status": "skipped",
                "skipped": true,
                "reason": reason,
            }));
        }

        let prof = match self.resolve_profile(&bot.config.profile) {
            Ok(p) => p,
            Err(err) => {
                let msg = truncate_utf8_owned(&err.to_string(), 1024);
                let _ = self
                    .store
                    .finish_bot_run(run_id, "failed", None, Some(&msg));
                return Err(err);
            }
        };

        let cwd = bot.resolved_cwd();
        if !cwd.is_dir() {
            let msg = format!("bot cwd does not exist: {}", cwd.display());
            let _ = self
                .store
                .finish_bot_run(run_id, "failed", None, Some(&msg));
            return Err(anyhow!(msg));
        }

        let prompt = bot.build_prompt(trigger_message);

        if bot.config.headless {
            let (program, mut base_args) = resolve_headless_argv(&prof);
            base_args.extend(access_mode.cli_flags(&prof.provider));
            match prof.provider.trim().to_ascii_lowercase().as_str() {
                "claude" => {
                    base_args.push("-p".to_string());
                    base_args.push(prompt.clone());
                }
                "codex" => {
                    base_args.push("exec".to_string());
                    base_args.push(prompt.clone());
                }
                _ => {
                    base_args.push(prompt.clone());
                }
            }

            let mut cmd = std::process::Command::new(&program);
            cmd.args(&base_args)
                .current_dir(&cwd)
                .envs(&prof.env)
                .env("T0_PROFILE", &prof.name)
                .env("T0_ACCESS_MODE", access_mode.as_str());
            scrub_daemon_secret_env(&mut cmd, &self.config);

            let output = match cmd.output() {
                Ok(out) => out,
                Err(err) => {
                    let msg = format!("failed to run headless bot '{name}' ({program}): {err}");
                    let _ = self
                        .store
                        .finish_bot_run(run_id, "failed", None, Some(&msg));
                    return Err(anyhow!(msg));
                }
            };

            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            let combined = match (stdout.trim().is_empty(), stderr.trim().is_empty()) {
                (true, true) => format!("exit {}", output.status),
                (false, true) => stdout.trim().to_string(),
                (true, false) => stderr.trim().to_string(),
                (false, false) => format!("{}\n{}", stdout.trim(), stderr.trim()),
            };
            let summary = truncate_utf8_owned(&combined, 2048);
            let status = if output.status.success() {
                "completed"
            } else {
                "failed"
            };
            self.store
                .finish_bot_run(run_id, status, None, Some(&summary))?;

            return Ok(json!({
                "bot_run_id": run_id,
                "triggered": bot.config.name,
                "profile": prof.name,
                "headless": true,
                "status": status,
                "summary": summary,
                "cwd": cwd.to_string_lossy(),
            }));
        }

        // Pane mode: spawn into a split pane using LaunchOptions + send single-line prompt
        let launch_opts = LaunchOptions {
            access_mode: Some(access_mode),
            ..Default::default()
        };
        let spawn_args = build_profile_spawn_args_with_options(&prof, &launch_opts);
        let pane_id =
            match self
                .backend
                .split_pane(None, SplitDirection::Right, 50, &cwd, &spawn_args)
            {
                Ok(Some(pid)) => pid,
                Ok(None) => {
                    let msg = "terminal backend did not return a pane_id for bot";
                    let _ = self.store.finish_bot_run(run_id, "failed", None, Some(msg));
                    return Err(anyhow!(msg));
                }
                Err(err) => {
                    let msg = truncate_utf8_owned(&err.to_string(), 1024);
                    let _ = self
                        .store
                        .finish_bot_run(run_id, "failed", None, Some(&msg));
                    return Err(err);
                }
            };

        let line_end = if cfg!(windows) { "\r" } else { "\n" };
        if let Err(err) = self
            .backend
            .send_text(&pane_id, &format!("{prompt}{line_end}"))
        {
            let msg = truncate_utf8_owned(&err.to_string(), 1024);
            let _ = self
                .store
                .finish_bot_run(run_id, "failed", Some(&pane_id), Some(&msg));
            return Err(err);
        }

        let summary = format!("dispatched to pane #{pane_id}");
        self.store
            .finish_bot_run(run_id, "running", Some(&pane_id), Some(&summary))?;

        Ok(json!({
            "bot_run_id": run_id,
            "triggered": bot.config.name,
            "profile": prof.name,
            "headless": false,
            "status": "running",
            "pane_id": pane_id,
            "cwd": cwd.to_string_lossy(),
        }))
    }

    fn has_pending_approval(&self, pane_id: &str) -> bool {
        self.store
            .list_pane_states()
            .unwrap_or_default()
            .into_iter()
            .any(|s| s.pane_id == pane_id && s.state == "waiting_approval")
    }
}

fn scrub_daemon_secret_env(cmd: &mut std::process::Command, cfg: &T0Config) {
    for key in [
        "T0_TELEGRAM_BOT_TOKEN",
        "T0_NOTIFY_WEBHOOK_URL",
        "T0_HOST_TOKEN",
        cfg.telegram.bot_token_env.as_str(),
        cfg.hooks.notify.webhook_url_env.as_str(),
    ] {
        if !key.trim().is_empty() {
            cmd.env_remove(key);
        }
    }
    for host in cfg.hosts.values() {
        if !host.token_env.trim().is_empty() {
            cmd.env_remove(&host.token_env);
        }
    }
}

fn resolve_headless_argv(prof: &ProfileConfig) -> (String, Vec<String>) {
    let args = &prof.spawn_args;
    if !args.is_empty() {
        let first_lower = args[0].to_ascii_lowercase();
        let is_shell_wrapper = first_lower.contains("pwsh")
            || first_lower.contains("powershell")
            || matches!(
                args[0]
                    .rsplit(['/', '\\'])
                    .next()
                    .unwrap_or("")
                    .to_ascii_lowercase()
                    .as_str(),
                "sh" | "bash" | "zsh" | "dash"
            );
        if !is_shell_wrapper {
            return (args[0].clone(), args[1..].to_vec());
        }
    }
    let tokens: Vec<String> = prof
        .shell_command
        .split_whitespace()
        .map(str::to_string)
        .collect();
    if let Some((prog, rest)) = tokens.split_first() {
        return (prog.clone(), rest.to_vec());
    }
    (prof.provider.clone(), Vec::new())
}

fn truncate_utf8_owned(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_string()
}

fn sanitize_single_line(raw: &str) -> String {
    raw.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn resolve_safe_dir(raw_opt: Option<&str>, label: &str) -> Result<PathBuf> {
    match raw_opt {
        Some(raw) => {
            if raw.contains(';') || raw.starts_with('-') || raw.chars().any(char::is_control) {
                return Err(anyhow!("invalid {label} path"));
            }
            let p = expand_tilde(raw);
            if !p.is_dir() {
                return Err(anyhow!("invalid {label}: directory does not exist"));
            }
            Ok(p)
        }
        None => Ok(std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))),
    }
}

#[derive(Debug)]
pub(crate) struct GuardrailPauseError(pub String);

impl std::fmt::Display for GuardrailPauseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "guardrail pause: {}", self.0)
    }
}

impl std::error::Error for GuardrailPauseError {}

pub(crate) fn is_guardrail_pause_error(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| cause.is::<GuardrailPauseError>())
}

/// Refreshes local incremental usage logs, fails closed on scan/version/rebuild errors, and
/// evaluates shared-home-aware quota + daily-token guardrails before automated or CLI launches.
pub(crate) fn enforce_profile_guardrail(
    cfg: &T0Config,
    store: &Store,
    profile: &ProfileConfig,
    is_automated_bot: bool,
    ignore_quota: bool,
) -> Result<Option<String>> {
    if profile.daily_token_budget.is_some()
        && profile
            .home
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .is_none()
    {
        eprintln!(
            "t0 guardrail warning [{}]: daily_token_budget is set without a configured home directory; scanned usage will not accumulate for this profile",
            profile.name
        );
    }

    if let Err(err) = scan_all_profiles(cfg, store) {
        let msg = err.to_string();
        let is_version_refusal =
            msg.contains("usage_accounting_version") || msg.contains("usage accounting downgrade");
        if is_version_refusal
            || (cfg.general.enforce_quota_guardrails && profile.daily_token_budget.is_some())
        {
            return Err(anyhow!(
                "guardrail check failed: incremental usage scan failed: {err}"
            ));
        }
        eprintln!(
            "t0 guardrail warning [{}]: incremental usage scan failed: {err}",
            profile.name
        );
    }

    match store.get_meta("usage_rebuild_complete") {
        Ok(Some(val)) if val.trim() == "0" => {
            return Err(anyhow!(
                "guardrail check failed: usage accounting rebuild is incomplete"
            ));
        }
        Ok(_) => {}
        Err(err) => {
            return Err(anyhow!(
                "guardrail check failed: failed to read usage_rebuild_complete metadata: {err}"
            ));
        }
    }

    let now = chrono::Utc::now().timestamp();
    let quotas: Vec<QuotaStatus> = store
        .latest_quotas()?
        .into_iter()
        .map(|r| QuotaStatus {
            profile: r.profile,
            provider: r.provider,
            window_name: r.window_name,
            used_percent: r.used_percent,
            reset_at: r.reset_at,
            source: r.source,
            guardrail: evaluate_quota_guardrail(r.used_percent),
            stale: now.saturating_sub(r.recorded_at) > 15 * 60,
        })
        .collect();

    let today = chrono::Utc::now().format("%Y-%m-%d").to_string();
    let daily = store.list_usage_daily(14)?;
    let mut today_tokens_by_profile: HashMap<&str, u64> = HashMap::new();
    for rec in &daily {
        if rec.day == today {
            let input = rec.input_tokens.max(0) as u64;
            let output = rec.output_tokens.max(0) as u64;
            let cache_write = rec.cache_write_tokens.max(0) as u64;
            let fresh = input.saturating_add(output).saturating_add(cache_write);
            let entry = today_tokens_by_profile
                .entry(rec.profile.as_str())
                .or_insert(0);
            *entry = entry.saturating_add(fresh);
        }
    }

    match evaluate_profile_guardrail_for_config(
        cfg,
        profile,
        &quotas,
        &today_tokens_by_profile,
        is_automated_bot,
    ) {
        GuardrailDecision::Allow => Ok(None),
        GuardrailDecision::Warn(reason) => {
            eprintln!("t0 guardrail warning [{}]: {reason}", profile.name);
            Ok(Some(reason))
        }
        GuardrailDecision::Pause(reason) => {
            if ignore_quota {
                eprintln!(
                    "t0 guardrail warning (ignored via --ignore-quota) [{}]: {reason}",
                    profile.name
                );
                Ok(Some(reason))
            } else {
                Err(anyhow::Error::new(GuardrailPauseError(reason)))
            }
        }
    }
}

impl DaemonBridge for FullDaemonBridge {
    fn list_panes(&self) -> Result<Vec<Value>> {
        let panes = self.backend.list_panes().unwrap_or_default();
        let caps = self.backend.capabilities();
        let saved: HashMap<String, _> = self
            .store
            .list_pane_states()
            .unwrap_or_default()
            .into_iter()
            .map(|s| (s.pane_id.clone(), s))
            .collect();

        let mut out = Vec::with_capacity(panes.len());
        for pane in panes {
            let saved_state = saved.get(&pane.pane_id);
            let status = if let Some(s) = saved_state {
                match s.state.as_str() {
                    "waiting_approval" => "APPR",
                    "waiting_question" => "ASK",
                    "working" => "WORK",
                    "done" => "DONE",
                    "error" => "ERR",
                    _ => "IDLE",
                }
            } else {
                match &pane.kind {
                    t0_terminal::PaneKind::Agent(_) => "WORK",
                    _ => "IDLE",
                }
            };
            let mut val = serde_json::to_value(&pane)?;
            if let Some(obj) = val.as_object_mut() {
                obj.insert("status".into(), json!(status));
                obj.insert(
                    "project".into(),
                    json!(cwd_project_leaf(pane.cwd.as_deref())),
                );
                obj.insert("can_read".into(), json!(caps.can_read));
                obj.insert("can_send".into(), json!(caps.can_send));
                if let Some(s) = saved_state {
                    obj.insert("profile".into(), json!(s.profile));
                    obj.insert("provider".into(), json!(s.provider));
                    obj.insert("reason".into(), json!(s.reason));
                }
            }
            out.push(val);
        }
        Ok(out)
    }

    fn list_profiles(&self) -> Result<Value> {
        Ok(profiles_to_json(&self.config))
    }

    fn get_pane_text(&self, pane_id: &str, lines: Option<i32>, escapes: bool) -> Result<String> {
        if !self.backend.capabilities().can_read {
            return Err(anyhow!(
                "unsupported: backend '{}' does not support get-text",
                self.backend.name()
            ));
        }
        let start_line = lines.map(|n| -n.clamp(1, 5000));
        self.backend.get_text(pane_id, start_line, escapes)
    }

    fn send_pane_text(&self, pane_id: &str, text: &str) -> Result<()> {
        if !self.backend.capabilities().can_send {
            return Err(anyhow!(
                "unsupported: backend '{}' does not support send-text",
                self.backend.name()
            ));
        }
        self.backend.send_text(pane_id, text)
    }

    fn approve_pane(&self, pane_id: &str, allow: bool) -> Result<()> {
        let seq = self.approval_seq_for_pane(pane_id, allow);
        self.send_pane_text(pane_id, seq)?;
        let _ = self.store.upsert_pane_state(
            pane_id,
            None,
            None,
            None,
            if allow { "working" } else { "idle" },
            None,
            None,
        );
        Ok(())
    }

    fn spawn_profile(&self, profile: &str, workdir: Option<&str>) -> Result<Value> {
        self.spawn_profile_with_options(profile, workdir, None, None)
    }

    fn spawn_profile_with_options(
        &self,
        profile: &str,
        workdir: Option<&str>,
        access_mode: Option<AccessMode>,
        model: Option<&str>,
    ) -> Result<Value> {
        let prof = self.resolve_profile(profile)?;
        let cwd = resolve_safe_dir(workdir, "workdir")?;
        let effective_mode = access_mode.unwrap_or(prof.access_mode);
        let opts = LaunchOptions {
            access_mode: Some(effective_mode),
            model: model.map(str::to_string),
            ..Default::default()
        };
        let spawn_args = build_profile_spawn_args_with_options(&prof, &opts);
        let pane_id =
            self.backend
                .split_pane(None, SplitDirection::Right, 50, &cwd, &spawn_args)?;

        Ok(json!({
            "profile": prof.name,
            "provider": prof.provider,
            "access_mode": effective_mode.as_str(),
            "cwd": cwd.to_string_lossy(),
            "pane_id": pane_id,
        }))
    }

    fn deny_pane_with_reason(&self, pane_id: &str, reason: Option<&str>) -> Result<()> {
        let seq = self.approval_seq_for_pane(pane_id, false);
        self.send_pane_text(pane_id, seq)?;
        if let Some(r) = reason {
            let clean = sanitize_single_line(r.trim());
            if !clean.is_empty() {
                let line_end = if cfg!(windows) { "\r" } else { "\n" };
                let _ = self.send_pane_text(pane_id, &format!("Reason: {clean}{line_end}"));
            }
        }
        let _ = self.store.upsert_pane_state(
            pane_id,
            None,
            None,
            None,
            "idle",
            reason.map(str::trim).filter(|s| !s.is_empty()),
            None,
        );
        Ok(())
    }

    fn get_chat(&self, pane_id: &str) -> Result<Value> {
        let saved = self
            .store
            .list_pane_states()
            .unwrap_or_default()
            .into_iter()
            .find(|s| s.pane_id == pane_id);

        let matched_profile = saved
            .as_ref()
            .and_then(|s| s.profile.as_deref())
            .and_then(|name| {
                self.config
                    .profiles
                    .iter()
                    .find(|p| p.name.eq_ignore_ascii_case(name))
            });

        if let Some(ref st) = saved
            && let Some(sf) = st
                .session_file
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        {
            let profile_name = st
                .profile
                .as_deref()
                .or_else(|| matched_profile.map(|p| p.name.as_str()));
            let Some(prof) = matched_profile else {
                return Ok(json!({
                    "pane_id": pane_id,
                    "profile": profile_name,
                    "messages": [],
                    "note": "Session profile is unconfigured; cannot verify transcript confinement.",
                }));
            };
            let Some(ref home_raw) = prof.home else {
                return Ok(json!({
                    "pane_id": pane_id,
                    "profile": prof.name.as_str(),
                    "messages": [],
                    "note": "Mapped profile has no configured home directory; cannot read session transcript.",
                }));
            };
            let provider = st.provider.as_deref().unwrap_or(prof.provider.as_str());
            let allowed_roots = vec![expand_tilde(home_raw)];
            return match read_transcript_file_confined(Path::new(sf), &allowed_roots, provider, 40)
            {
                Ok(messages) => Ok(json!({
                    "pane_id": pane_id,
                    "profile": prof.name.as_str(),
                    "messages": messages,
                })),
                Err(_) => Ok(json!({
                    "pane_id": pane_id,
                    "profile": prof.name.as_str(),
                    "messages": [],
                    "note": "Session transcript is outside profile home or unreadable.",
                })),
            };
        }

        if let Some(prof) = matched_profile
            && let Some(ref home_raw) = prof.home
        {
            let home = expand_tilde(home_raw);
            let messages = read_recent_transcript(&home, &prof.provider, 40).unwrap_or_default();
            return Ok(json!({
                "pane_id": pane_id,
                "profile": prof.name.as_str(),
                "messages": messages,
            }));
        }

        Ok(json!({
            "pane_id": pane_id,
            "profile": null,
            "messages": [],
            "note": "No session mapped to this pane yet.",
        }))
    }

    fn get_usage(&self) -> Result<Value> {
        let summary = scan_all_profiles(&self.config, &self.store)?;
        let quotas = fetch_live_quotas(&self.config, &self.store);
        let daily = self.store.list_usage_daily(14)?;
        let analytics = compute_usage_analytics(&self.config, &daily, &quotas);
        let recommended_by_provider: serde_json::Map<String, Value> = ["codex", "claude", "agy"]
            .iter()
            .filter_map(|prov| {
                recommend_next_profile_guarded(
                    prov,
                    &self.config.profiles,
                    &quotas,
                    &analytics.profiles,
                )
                .map(|p| ((*prov).to_string(), json!(p.name)))
            })
            .collect();

        Ok(json!({
            "summary": summary,
            "profiles": quotas,
            "daily": daily,
            "recommended_profiles": recommended_by_provider,
            "analytics": analytics,
        }))
    }

    fn get_orch(&self) -> Result<Value> {
        let (runs, tasks, dispatches, messages, gates) = self.store.orch_snapshot()?;
        Ok(json!({
            "runs": runs,
            "tasks": tasks,
            "dispatches": dispatches,
            "messages": messages,
            "gates": gates,
        }))
    }

    fn reply_orch(
        &self,
        run_id: &str,
        task_id: Option<&str>,
        reply_to: i64,
        body: &str,
    ) -> Result<Value> {
        let id = self
            .store
            .reply_to_ask_atomic(run_id, task_id, reply_to, body)?;
        Ok(json!({ "ok": true, "message_id": id }))
    }

    fn resolve_gate(&self, gate_id: &str, resolution: &str) -> Result<Value> {
        let gate = self.store.resolve_gate(gate_id, resolution)?;
        Ok(json!({ "ok": true, "gate": gate }))
    }

    fn spawn_orch_worker(
        &self,
        task_id: &str,
        profile: &str,
        repo: Option<&str>,
        worktree: bool,
    ) -> Result<Value> {
        self.spawn_orch_worker_with_options(task_id, profile, repo, worktree, None, None, None)
    }

    fn spawn_orch_worker_with_options(
        &self,
        task_id: &str,
        profile: &str,
        repo: Option<&str>,
        worktree: bool,
        access_mode: Option<AccessMode>,
        model: Option<&str>,
        effort: Option<&str>,
    ) -> Result<Value> {
        let prof = self.resolve_profile(profile)?;
        self.check_profile_guardrail(&prof, false, false)?;
        let repo_root = resolve_safe_dir(repo, "repo")?;
        let res = OrchEngine::new(&self.store, self.backend.as_ref()).spawn_worker(
            &t0_orch::SpawnWorkerRequest {
                task_id: task_id.to_string(),
                profile: prof,
                repo_root,
                use_worktree: worktree,
                lease_secs: 1800,
                split_dir: Some(SplitDirection::Right),
                access_mode,
                model: model.map(str::to_string),
                effort: effort.map(str::to_string),
                parent_dispatch_id: None,
            },
        )?;
        Ok(serde_json::to_value(res)?)
    }

    fn spawn_orch_worker_capped(
        &self,
        task_id: &str,
        profile: &str,
        repo: Option<&str>,
        worktree: bool,
        access_mode: Option<AccessMode>,
        model: Option<&str>,
        effort: Option<&str>,
        ceiling: AccessMode,
    ) -> Result<Value> {
        let prof = self.resolve_profile(profile)?;
        let desired = access_mode.unwrap_or(prof.access_mode);
        let effective = desired.cap(ceiling);
        if effective != desired {
            return Err(anyhow!(
                "access denied: profile '{}' access mode '{}' exceeds MCP ceiling '{}'",
                prof.name,
                desired,
                ceiling
            ));
        }
        self.spawn_orch_worker_with_options(
            task_id,
            profile,
            repo,
            worktree,
            Some(effective),
            model,
            effort,
        )
    }

    fn get_orch_diff(&self, dispatch_id: &str) -> Result<Value> {
        t0_orch::validate_safe_identifier(dispatch_id)?;
        let Some(dispatch) = self.store.get_dispatch(dispatch_id)? else {
            return Err(anyhow!("dispatch '{dispatch_id}' not found"));
        };
        let comments = self.store.list_review_comments(dispatch_id)?;
        if let Some(ref wt_path) = dispatch.worktree_path {
            let diff = t0_orch::diff_worktree(Path::new(wt_path), 64 * 1024)?;
            Ok(json!({
                "dispatch_id": dispatch_id,
                "worktree_path": wt_path,
                "branch": dispatch.branch,
                "status_short": diff.status_short,
                "diff": diff.diff,
                "truncated": diff.truncated,
                "comments": comments,
            }))
        } else {
            Ok(json!({
                "dispatch_id": dispatch_id,
                "worktree_path": null,
                "branch": dispatch.branch,
                "status_short": "",
                "diff": "",
                "truncated": false,
                "comments": comments,
            }))
        }
    }

    fn comment_orch_dispatch(
        &self,
        dispatch_id: &str,
        file_path: &str,
        line_num: Option<i64>,
        severity: &str,
        body: &str,
        send_to_pane: bool,
    ) -> Result<Value> {
        let (record, delivered) = OrchEngine::new(&self.store, self.backend.as_ref())
            .comment_dispatch_with_delivery(
                dispatch_id,
                file_path,
                line_num,
                severity,
                body,
                send_to_pane,
            )?;
        Ok(json!({
            "ok": true,
            "comment": record,
            "delivered": delivered,
        }))
    }

    fn stop_orch_worker(&self, dispatch_id: &str) -> Result<Value> {
        OrchEngine::new(&self.store, self.backend.as_ref()).worker_stop(dispatch_id)?;
        Ok(json!({
            "ok": true,
            "dispatch_id": dispatch_id,
            "status": "stopped"
        }))
    }

    fn fanout_orch(
        &self,
        run_id: &str,
        profile: &str,
        repo: Option<&str>,
        worktree: bool,
        max_workers: usize,
        access_mode: Option<AccessMode>,
    ) -> Result<Value> {
        let prof = self.resolve_profile(profile)?;
        self.check_profile_guardrail(&prof, false, false)?;
        let repo_root = resolve_safe_dir(repo, "repo")?;
        let spawned = OrchEngine::new(&self.store, self.backend.as_ref()).fanout_ready(
            run_id,
            &prof,
            &repo_root,
            worktree,
            max_workers,
            access_mode,
            None,
            None,
            1800,
        )?;
        Ok(json!({ "spawned": spawned }))
    }

    fn create_orch_task(
        &self,
        id: &str,
        run_id: &str,
        name: &str,
        spec: &str,
        deps: &[String],
        parent_task_id: Option<&str>,
    ) -> Result<Value> {
        let task = OrchEngine::new(&self.store, self.backend.as_ref()).add_task_extended(
            id,
            run_id,
            name,
            spec,
            deps,
            parent_task_id,
            None,
            None,
            None,
        )?;
        Ok(serde_json::to_value(task)?)
    }

    fn settle_orch_done(
        &self,
        task_id: &str,
        dispatch_id: &str,
        ok: bool,
        summary: &str,
    ) -> Result<Value> {
        let promoted = OrchEngine::new(&self.store, self.backend.as_ref()).done(
            task_id,
            dispatch_id,
            ok,
            summary,
        )?;
        Ok(json!({
            "settled": task_id,
            "ok": ok,
            "promoted": promoted,
        }))
    }

    fn post_orch_ask(
        &self,
        run_id: &str,
        task_id: Option<&str>,
        question: &str,
        options: Option<&[String]>,
    ) -> Result<Value> {
        let message_id = OrchEngine::new(&self.store, self.backend.as_ref())
            .ask(run_id, task_id, question, options)?;
        Ok(json!({ "message_id": message_id }))
    }

    fn worker_read(&self, dispatch_id: &str, lines: Option<i32>) -> Result<String> {
        OrchEngine::new(&self.store, self.backend.as_ref()).worker_read(dispatch_id, lines)
    }

    fn create_review_loop(
        &self,
        run_id: &str,
        name: &str,
        spec: &str,
        rounds: u32,
    ) -> Result<Value> {
        let tasks = OrchEngine::new(&self.store, self.backend.as_ref())
            .create_review_loop(run_id, name, spec, None, None, rounds)?;
        Ok(json!({
            "run_id": run_id,
            "name": name,
            "rounds": rounds.clamp(1, 3),
            "created": tasks.len(),
            "tasks": tasks,
        }))
    }

    fn list_hosts(&self) -> Result<Value> {
        let hosts: Vec<Value> = self
            .config
            .hosts
            .iter()
            .map(|(name, h)| {
                json!({
                    "name": name,
                    "url": h.url,
                    "token_env": h.token_env,
                    "ssh": h.ssh,
                })
            })
            .collect();
        Ok(json!({ "hosts": hosts }))
    }

    fn get_bots(&self) -> Result<Value> {
        let dir = default_bots_dir();
        let bots = discover_bots(&dir).unwrap_or_default();
        let items: Vec<Value> = bots
            .iter()
            .map(|b| {
                json!({
                    "name": b.config.name,
                    "profile": b.config.profile,
                    "schedule": b.config.schedule,
                    "enabled": b.config.enabled,
                    "headless": b.config.headless,
                    "access_mode": b.config.access_mode,
                    "next_run": b
                        .next_run(chrono::Utc::now())
                        .ok()
                        .flatten()
                        .map(|t| t.to_rfc3339()),
                })
            })
            .collect();
        let runs = self.store.list_bot_runs(None, 20).unwrap_or_default();
        Ok(json!({
            "bots": items,
            "runs": runs,
            "asks": [],
        }))
    }

    fn trigger_bot(&self, name: &str) -> Result<Value> {
        self.execute_bot(name, "manual", None, None)
    }

    fn trigger_bot_capped(&self, name: &str, ceiling: AccessMode) -> Result<Value> {
        self.execute_bot_capped(name, "manual", None, None, Some(ceiling))
    }

    fn ingest_hook(&self, payload: Value) -> Result<()> {
        if let Ok(env) = serde_json::from_value::<HookEnvelope>(payload.clone()) {
            let pane_id = env.pane_id.as_deref().unwrap_or("unknown");
            let payload_str = serde_json::to_string(&env.payload).unwrap_or_default();
            let session_file = env
                .session_file
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            self.store.ingest_hook_atomic(
                Some(pane_id),
                env.profile.as_deref(),
                Some(&env.provider),
                env.cwd.as_deref(),
                Some(env.state.as_str()),
                env.reason.as_deref(),
                session_file,
                env.event_type.as_deref(),
                &payload_str,
            )?;
            return Ok(());
        }

        let provider = payload
            .get("provider")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        let pane_id = payload
            .get("pane_id")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        let profile = payload.get("profile").and_then(Value::as_str);
        let (state, reason) = normalize_hook_event(provider, &payload);
        let session_file = payload
            .get("transcript_path")
            .or_else(|| payload.get("session_file"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let payload_str = serde_json::to_string(&payload).unwrap_or_default();
        self.store.ingest_hook_atomic(
            Some(pane_id),
            profile,
            Some(provider),
            payload.get("cwd").and_then(Value::as_str),
            Some(state.as_str()),
            reason.as_deref(),
            session_file,
            payload.get("event").and_then(Value::as_str),
            &payload_str,
        )?;
        Ok(())
    }
}

pub fn token_path() -> PathBuf {
    expand_tilde("~/.t0/auth.token")
}

pub fn run_daemon(
    cfg: T0Config,
    backend: Arc<dyn TerminalBackend>,
    store: Arc<Store>,
    bind_override: Option<&str>,
    port_override: Option<u16>,
    print_qr: bool,
) -> Result<()> {
    use std::io::IsTerminal;

    let port = port_override.unwrap_or(cfg.server.port);
    let bind_spec = bind_override
        .map(str::to_string)
        .unwrap_or_else(|| cfg.server.bind.clone());
    // Validate bind address BEFORE creating or loading auth.token on disk.
    let local_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port);
    let primary_addr = resolve_bind_addr(&bind_spec, port)?;
    let token = load_or_create_token(&token_path())?;
    let stdout_is_tty = std::io::stdout().is_terminal();
    let qr_block = if print_qr && !primary_addr.ip().is_loopback() && stdout_is_tty {
        let url = pairing_url(primary_addr, &token);
        Some(render_pairing_qr(&url)?)
    } else {
        None
    };

    let bridge = Arc::new(FullDaemonBridge::new(backend, store, cfg.clone()));
    let state = Arc::new(ServerState::new(bridge.clone(), token));

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;

    rt.block_on(async move {
        spawn_bot_scheduler(bridge.clone(), state.events_tx.clone());
        spawn_telegram_poller(&cfg, bridge.clone(), state.events_tx.clone());
        spawn_webhook_notifier(&cfg, state.events_tx.clone());

        if primary_addr == local_addr {
            println!("t0 daemon listening on http://{local_addr} (loopback only)");
            if print_qr {
                println!(
                    "Note: --qr requires a non-loopback Tailscale address (connect Tailscale or pass --bind tailscale)."
                );
            }
            tokio::select! {
                r = serve(local_addr, state) => r?,
                _ = tokio::signal::ctrl_c() => {
                    println!("t0 daemon shutting down.");
                }
            }
            Ok(())
        } else {
            println!("t0 daemon listening on:");
            println!("  local    : http://{local_addr} (internal hooks + local UI)");
            println!("  tailscale: http://{primary_addr} (Mobile PWA direct)");
            if let Some(qr) = qr_block {
                println!("\nScan on your phone (Tailscale connected):\n");
                println!("{qr}");
                println!("URL  : http://{primary_addr}/  (token embedded in QR)");
            } else if print_qr && !stdout_is_tty {
                println!("QR omitted on non-interactive stdout; run in a TTY or use t0 pair.");
            }
            let s1 = state.clone();
            let s2 = state;
            let h1 = tokio::spawn(async move { serve(local_addr, s1).await });
            let h2 = tokio::spawn(async move { serve(primary_addr, s2).await });
            tokio::select! {
                r = h1 => r??,
                r = h2 => r??,
                _ = tokio::signal::ctrl_c() => {
                    println!("t0 daemon shutting down.");
                }
            }
            Ok(())
        }
    })
}

fn bot_matches_current_minute(bot: &BotPersona, now: chrono::DateTime<chrono::Utc>) -> bool {
    if !bot.config.enabled || bot.config.schedule.is_none() {
        return false;
    }
    let slot = now.format("%Y-%m-%dT%H:%M").to_string();
    let before_minute = now - chrono::Duration::seconds(now.timestamp().rem_euclid(60) + 1);
    match bot.next_run(before_minute) {
        Ok(Some(next)) => next.format("%Y-%m-%dT%H:%M").to_string() == slot,
        _ => false,
    }
}

fn spawn_bot_scheduler(
    bridge: Arc<FullDaemonBridge>,
    events_tx: tokio::sync::broadcast::Sender<Value>,
) {
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(Duration::from_secs(15));
        loop {
            ticker.tick().await;
            let due_bots = tokio::task::spawn_blocking(|| {
                let bots = discover_bots(&default_bots_dir()).unwrap_or_default();
                let now = chrono::Utc::now();
                let slot = now.format("%Y-%m-%dT%H:%M").to_string();
                bots.into_iter()
                    .filter(|bot| bot_matches_current_minute(bot, now))
                    .map(|bot| (bot.config.name, slot.clone()))
                    .collect::<Vec<_>>()
            })
            .await
            .unwrap_or_default();

            for (bot_name, slot) in due_bots {
                let bridge_ref = bridge.clone();
                let events_tx_ref = events_tx.clone();
                tokio::spawn(async move {
                    let name_for_evt = bot_name.clone();
                    let res = tokio::task::spawn_blocking(move || {
                        bridge_ref.execute_bot(&bot_name, "cron", Some(&slot), None)
                    })
                    .await;
                    match res {
                        Ok(Ok(val)) => {
                            if !val.get("skipped").and_then(Value::as_bool).unwrap_or(false) {
                                let _ = events_tx_ref.send(json!({
                                    "type": "bots",
                                    "triggered": [name_for_evt],
                                }));
                            }
                        }
                        Ok(Err(err)) => {
                            eprintln!("t0 bot scheduler error for '{name_for_evt}': {err}");
                        }
                        Err(err) => {
                            eprintln!("t0 bot scheduler task error for '{name_for_evt}': {err}");
                        }
                    }
                });
            }
        }
    });
}

fn is_private_dm_authorized(allowed: &[i64], sender_id: i64, chat_id: i64) -> bool {
    authorize_sender(allowed, sender_id) && chat_id == sender_id
}

fn spawn_telegram_poller(
    cfg: &T0Config,
    bridge: Arc<FullDaemonBridge>,
    events_tx: tokio::sync::broadcast::Sender<Value>,
) {
    if !cfg.telegram.enabled {
        return;
    }
    let token = match std::env::var(&cfg.telegram.bot_token_env) {
        Ok(val) if !val.trim().is_empty() => val,
        _ => {
            eprintln!(
                "t0 telegram: enabled = true, but env '{}' is unset or empty; Telegram poller disabled.",
                cfg.telegram.bot_token_env
            );
            return;
        }
    };
    let tg_cfg = TelegramConfig {
        enabled: cfg.telegram.enabled,
        bot_token_env: cfg.telegram.bot_token_env.clone(),
        allowed_user_ids: cfg.telegram.allowed_user_ids.clone(),
    };
    let allowed = tg_cfg.allowed_user_ids.clone();
    let mut tg = match TelegramBridge::new(tg_cfg, token) {
        Ok(client) => client,
        Err(err) => {
            eprintln!("t0 telegram: failed to initialize bridge: {err}");
            return;
        }
    };
    let mut events_rx = events_tx.subscribe();

    tokio::spawn(async move {
        loop {
            tokio::select! {
                res = tg.get_updates(25) => {
                    match res {
                        Ok(updates) => {
                            for upd in updates {
                                if let Some(msg) = upd.message {
                                    let sender_id = msg.from.as_ref().map(|u| u.id).unwrap_or(0);
                                    if !authorize_sender(&allowed, sender_id) {
                                        continue;
                                    }
                                    if !is_private_dm_authorized(&allowed, sender_id, msg.chat.id) {
                                        eprintln!(
                                            "t0 telegram: ignoring non-private chat {} from sender {}",
                                            msg.chat.id, sender_id
                                        );
                                        continue;
                                    }
                                    if let Some(ref text) = msg.text
                                        && text.trim_start().starts_with('/')
                                    {
                                        let reply = handle_telegram_text(&bridge, text).await;
                                        if let Err(err) = tg.send_message(msg.chat.id, &reply, None).await {
                                            eprintln!("t0 telegram send_message error: {err}");
                                        }
                                    }
                                }
                                if let Some(cq) = upd.callback_query {
                                    if !authorize_sender(&allowed, cq.from.id) {
                                        continue;
                                    }
                                    if let Some(ref m) = cq.message
                                        && !is_private_dm_authorized(&allowed, cq.from.id, m.chat.id)
                                    {
                                        eprintln!(
                                            "t0 telegram: ignoring callback in non-private chat {} from sender {}",
                                            m.chat.id, cq.from.id
                                        );
                                        let _ = tg
                                            .answer_callback_query(&cq.id, Some("Private DM only."))
                                            .await;
                                        continue;
                                    }
                                    let ack = if let Some(ref data) = cq.data {
                                        let (toast, extra_msg) = handle_telegram_callback(&bridge, data).await;
                                        if let (Some(body), Some(m)) = (extra_msg, cq.message.as_ref()) {
                                            let _ = tg.send_message(m.chat.id, &body, None).await;
                                        }
                                        toast
                                    } else {
                                        "No callback payload".to_string()
                                    };
                                    let _ = tg.answer_callback_query(&cq.id, Some(&ack)).await;
                                }
                            }
                        }
                        Err(err) => {
                            eprintln!("t0 telegram getUpdates error: {err}");
                            tokio::time::sleep(Duration::from_secs(5)).await;
                        }
                    }
                }
                evt = events_rx.recv() => {
                    if let Ok(val) = evt
                        && let Some((pane_id, summary)) = extract_waiting_approval(&val)
                    {
                        for &uid in &allowed {
                            if let Err(err) = tg.send_approval_prompt(uid, &pane_id, &summary).await {
                                eprintln!("t0 telegram approval prompt error: {err}");
                            }
                        }
                    }
                }
            }
        }
    });
}

async fn handle_telegram_text(bridge: &Arc<FullDaemonBridge>, text: &str) -> String {
    let cmd = match parse_telegram_command(text) {
        Ok(c) => c,
        Err(err) => return format!("Error: {err}"),
    };
    let b = bridge.clone();
    tokio::task::spawn_blocking(move || execute_telegram_command(&b, cmd))
        .await
        .unwrap_or_else(|e| format!("Internal error: {e}"))
}

async fn handle_telegram_callback(
    bridge: &Arc<FullDaemonBridge>,
    data: &str,
) -> (String, Option<String>) {
    let cmd = match parse_callback_data(data) {
        Ok(c) => c,
        Err(err) => return (format!("Invalid action: {err}"), None),
    };
    let is_tail = matches!(cmd, TelegramCommand::Tail { .. });
    let b = bridge.clone();
    let res = tokio::task::spawn_blocking(move || execute_telegram_command(&b, cmd))
        .await
        .unwrap_or_else(|e| format!("Internal error: {e}"));
    if is_tail {
        ("Fetched pane tail".to_string(), Some(res))
    } else {
        (res, None)
    }
}

fn execute_telegram_command(bridge: &FullDaemonBridge, cmd: TelegramCommand) -> String {
    match cmd {
        TelegramCommand::Agents => match bridge.list_panes() {
            Ok(panes) if panes.is_empty() => "No panes running.".to_string(),
            Ok(panes) => panes
                .iter()
                .map(|p| {
                    format!(
                        "#{} [{}] {} ({})",
                        p["pane_id"].as_str().unwrap_or("?"),
                        p["status"].as_str().unwrap_or("?"),
                        p["title"].as_str().unwrap_or(""),
                        p["project"].as_str().unwrap_or("~")
                    )
                })
                .collect::<Vec<_>>()
                .join("\n"),
            Err(err) => format!("Error listing panes: {err}"),
        },
        TelegramCommand::Usage => match bridge.get_usage() {
            Ok(u) => {
                let files = u["summary"]["files_scanned"].as_u64().unwrap_or(0);
                let in_tok = u["summary"]["input_tokens"].as_u64().unwrap_or(0);
                let out_tok = u["summary"]["output_tokens"].as_u64().unwrap_or(0);
                let mut lines = vec![format!("Usage: files={files} in={in_tok} out={out_tok}")];
                if let Some(arr) = u["profiles"].as_array() {
                    for q in arr {
                        lines.push(format!(
                            "  {} {}: {:.1}%",
                            q["profile"].as_str().unwrap_or("?"),
                            q["window_name"].as_str().unwrap_or("?"),
                            q["used_percent"].as_f64().unwrap_or(0.0)
                        ));
                    }
                }
                lines.join("\n")
            }
            Err(err) => format!("Error reading usage: {err}"),
        },
        TelegramCommand::Tail { pane_id } => {
            match bridge.get_pane_text(&pane_id, Some(40), false) {
                Ok(text) => truncate_utf8_owned(text.trim(), 3800),
                Err(err) => format!("Error reading #{pane_id}: {err}"),
            }
        }
        TelegramCommand::Send { pane_id, text } => {
            let line_end = if cfg!(windows) { "\r" } else { "\n" };
            match bridge.send_pane_text(&pane_id, &format!("{text}{line_end}")) {
                Ok(()) => format!("Sent to #{pane_id}."),
                Err(err) => format!("Error sending to #{pane_id}: {err}"),
            }
        }
        TelegramCommand::Approve { pane_id } => {
            if !bridge.has_pending_approval(&pane_id) {
                return format!("No pending approval on pane #{pane_id}.");
            }
            match bridge.approve_pane(&pane_id, true) {
                Ok(()) => format!("Approved #{pane_id}."),
                Err(err) => format!("Error approving #{pane_id}: {err}"),
            }
        }
        TelegramCommand::Deny { pane_id } => {
            if !bridge.has_pending_approval(&pane_id) {
                return format!("No pending approval on pane #{pane_id}.");
            }
            match bridge.approve_pane(&pane_id, false) {
                Ok(()) => format!("Denied #{pane_id}."),
                Err(err) => format!("Error denying #{pane_id}: {err}"),
            }
        }
        TelegramCommand::Spawn { profile, dir } => {
            match bridge.spawn_profile(&profile, Some(&dir)) {
                Ok(val) => format!(
                    "Spawned {} in pane #{}",
                    val["profile"].as_str().unwrap_or(&profile),
                    val["pane_id"].as_str().unwrap_or("?")
                ),
                Err(err) => format!("Error spawning {profile}: {err}"),
            }
        }
        TelegramCommand::Bot { name, message } => {
            match bridge.execute_bot(&name, "telegram", None, Some(&message)) {
                Ok(val) => format!(
                    "Bot '{name}': {}",
                    truncate_utf8_owned(&val.to_string(), 1500)
                ),
                Err(err) => format!("Error running bot '{name}': {err}"),
            }
        }
    }
}

fn extract_waiting_approval(evt: &Value) -> Option<(String, String)> {
    if evt.get("type").and_then(Value::as_str) != Some("hook") {
        return None;
    }
    let payload = evt.get("event")?;
    if let Ok(env) = serde_json::from_value::<HookEnvelope>(payload.clone()) {
        if env.state == t0_agents::AgentState::WaitingApproval {
            let pid = env.pane_id?;
            let reason = env
                .reason
                .unwrap_or_else(|| "Agent is waiting for approval".to_string());
            let msg = format!("Pane #{pid} needs approval: {reason}");
            return Some((pid, msg));
        }
        return None;
    }
    let provider = payload
        .get("provider")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let (state, reason) = normalize_hook_event(provider, payload);
    if state == t0_agents::AgentState::WaitingApproval {
        let pid = payload.get("pane_id").and_then(Value::as_str)?.to_string();
        let why = reason.unwrap_or_else(|| "Agent is waiting for approval".to_string());
        return Some((pid.clone(), format!("Pane #{pid} needs approval: {why}")));
    }
    None
}

fn spawn_webhook_notifier(cfg: &T0Config, events_tx: tokio::sync::broadcast::Sender<Value>) {
    if !cfg.hooks.notify.enabled {
        return;
    }
    let url = match std::env::var(&cfg.hooks.notify.webhook_url_env) {
        Ok(val) if !val.trim().is_empty() => val.trim().to_string(),
        _ => {
            eprintln!(
                "t0 notify: hooks.notify.enabled = true, but env '{}' is unset; webhook notifier disabled.",
                cfg.hooks.notify.webhook_url_env
            );
            return;
        }
    };
    if let Err(err) = validate_webhook_url(&url) {
        eprintln!(
            "t0 notify: invalid webhook URL in '{}': {err}",
            cfg.hooks.notify.webhook_url_env
        );
        return;
    }
    let subscribed: Vec<String> = if cfg.hooks.notify.events.is_empty() {
        vec![
            "waiting_approval".to_string(),
            "ask".to_string(),
            "done".to_string(),
            "failed".to_string(),
        ]
    } else {
        cfg.hooks.notify.events.clone()
    };
    let mut rx = events_tx.subscribe();

    tokio::spawn(async move {
        loop {
            match rx.recv().await {
                Ok(evt) => {
                    if let Some((kind, title, body)) = classify_notify_event(&evt)
                        && subscribed.iter().any(|e| e.eq_ignore_ascii_case(kind))
                        && let Err(err) = send_webhook_notification(&url, &title, &body).await
                    {
                        eprintln!("t0 notify webhook error: {err}");
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        }
    });
}

fn classify_notify_event(evt: &Value) -> Option<(&'static str, String, String)> {
    let evt_type = evt.get("type").and_then(Value::as_str)?;
    match evt_type {
        "hook" => {
            let payload = evt.get("event")?;
            let (state, reason) =
                if let Ok(env) = serde_json::from_value::<HookEnvelope>(payload.clone()) {
                    (env.state, env.reason)
                } else {
                    let provider = payload
                        .get("provider")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown");
                    normalize_hook_event(provider, payload)
                };
            let kind = match state {
                t0_agents::AgentState::WaitingApproval => "waiting_approval",
                t0_agents::AgentState::WaitingQuestion => "ask",
                t0_agents::AgentState::Done => "done",
                t0_agents::AgentState::Error => "failed",
                _ => return None,
            };
            let pid = payload
                .get("pane_id")
                .and_then(Value::as_str)
                .unwrap_or("?");
            let title = format!("[t0] Pane #{pid}: {kind}");
            let body = reason.unwrap_or_else(|| "Agent state transition".to_string());
            Some((kind, title, body))
        }
        "orch" => {
            let kind = match evt.get("kind").and_then(Value::as_str) {
                Some("ask") => "ask",
                Some("done") => "done",
                Some("failed") => "failed",
                _ => return None,
            };
            let title = format!("[t0] Orchestration: {kind}");
            let body = evt.to_string();
            Some((kind, title, body))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::sync::Mutex;
    use t0_core::{GeneralConfig, HooksConfig, ProfileConfig, ServerConfig, TelegramSection};
    use t0_terminal::{Capabilities, PaneInfo};

    #[derive(Default)]
    struct MockBackend {
        spawned: Mutex<Vec<Vec<String>>>,
    }

    impl TerminalBackend for MockBackend {
        fn name(&self) -> &'static str {
            "mock"
        }

        fn capabilities(&self) -> Capabilities {
            Capabilities {
                can_list: true,
                can_spawn: true,
                can_read: true,
                can_send: true,
                can_focus: true,
                can_kill: true,
            }
        }

        fn self_pane_id(&self) -> Option<String> {
            Some("0".to_string())
        }

        fn list_panes(&self) -> Result<Vec<PaneInfo>> {
            Ok(Vec::new())
        }

        fn get_text(
            &self,
            _pane_id: &str,
            _start_line: Option<i32>,
            _escapes: bool,
        ) -> Result<String> {
            Ok(String::new())
        }

        fn send_text(&self, _pane_id: &str, _text: &str) -> Result<()> {
            Ok(())
        }

        fn spawn_tab(&self, _cwd: &Path, args: &[String]) -> Result<Option<String>> {
            self.spawned.lock().unwrap().push(args.to_vec());
            Ok(Some("10".to_string()))
        }

        fn split_pane(
            &self,
            _target_pane: Option<&str>,
            _dir: SplitDirection,
            _percent: u8,
            _cwd: &Path,
            args: &[String],
        ) -> Result<Option<String>> {
            let mut spawned = self.spawned.lock().unwrap();
            let next_id = 11 + spawned.len();
            spawned.push(args.to_vec());
            Ok(Some(next_id.to_string()))
        }

        fn focus_pane(&self, _pane_id: &str) -> Result<()> {
            Ok(())
        }

        fn kill_pane(&self, _pane_id: &str) -> Result<()> {
            Ok(())
        }
    }

    fn test_config(home_dir: &Path) -> T0Config {
        let mut env = BTreeMap::new();
        env.insert(
            "CLAUDE_CONFIG_DIR".to_string(),
            home_dir.to_string_lossy().to_string(),
        );
        T0Config {
            general: GeneralConfig::default(),
            server: ServerConfig::default(),
            hooks: HooksConfig::default(),
            telegram: TelegramSection::default(),
            hosts: BTreeMap::new(),
            projects: Vec::new(),
            profiles: vec![ProfileConfig {
                key: "1".into(),
                group: "CLAUDE".into(),
                name: "claude-work".into(),
                provider: "claude".into(),
                shell_command: "claude".into(),
                spawn_args: vec!["claude".into()],
                home: Some(home_dir.to_string_lossy().to_string()),
                env,
                access_mode: AccessMode::default(),
                billing_mode: t0_core::BillingMode::Auto,
                daily_token_budget: None,
            }],
            shells: Vec::new(),
        }
    }

    #[test]
    fn ingest_hook_persists_session_file_and_get_chat_is_strictly_scoped() {
        let temp = std::env::temp_dir().join(format!("t0-daemon-test-{}", std::process::id()));
        let projects_dir = temp.join("projects");
        std::fs::create_dir_all(&projects_dir).unwrap();

        let fallback_file = projects_dir.join("fallback.jsonl");
        std::fs::write(
            &fallback_file,
            "{\"message\":{\"role\":\"user\",\"content\":\"from fallback\"}}\n",
        )
        .unwrap();

        let mapped_file = temp.join("mapped-session.jsonl");
        std::fs::write(
            &mapped_file,
            "{\"message\":{\"role\":\"user\",\"content\":\"from mapped session\"}}\n",
        )
        .unwrap();

        let store = Arc::new(Store::open_in_memory().unwrap());
        let backend = Arc::new(MockBackend::default());
        let bridge = FullDaemonBridge::new(backend, store.clone(), test_config(&temp));

        // 1. Unmapped pane must NEVER fall back to profiles.first().
        let unmapped = bridge.get_chat("999").unwrap();
        assert_eq!(unmapped["profile"], Value::Null);
        assert_eq!(unmapped["messages"], json!([]));
        assert_eq!(unmapped["note"], "No session mapped to this pane yet.");

        // 2. HookEnvelope with explicit session_file stores it and get_chat reads it directly.
        bridge
            .ingest_hook(json!({
                "provider": "claude",
                "profile": "claude-work",
                "pane_id": "42",
                "state": "working",
                "session_file": mapped_file.to_string_lossy().to_string(),
                "payload": {}
            }))
            .unwrap();
        let mapped_chat = bridge.get_chat("42").unwrap();
        assert_eq!(mapped_chat["profile"], "claude-work");
        assert_eq!(mapped_chat["messages"][0]["text"], "from mapped session");

        // 3. Raw hook payload fallback stores transcript_path as session_file.
        bridge
            .ingest_hook(json!({
                "provider": "claude",
                "pane_id": "43",
                "event": "Stop",
                "transcript_path": mapped_file.to_string_lossy().to_string()
            }))
            .unwrap();
        let states = store.list_pane_states().unwrap();
        let p43 = states.into_iter().find(|s| s.pane_id == "43").unwrap();
        assert_eq!(
            p43.session_file.as_deref(),
            Some(mapped_file.to_string_lossy().as_ref())
        );

        // 4. Mapped profile without session_file reads latest transcript in profile home.
        bridge
            .ingest_hook(json!({
                "provider": "claude",
                "profile": "claude-work",
                "pane_id": "44",
                "state": "working",
                "payload": {}
            }))
            .unwrap();
        let profile_chat = bridge.get_chat("44").unwrap();
        assert_eq!(profile_chat["profile"], "claude-work");
        assert_eq!(profile_chat["messages"][0]["text"], "from fallback");

        // 5. Mapped session_file outside profile home MUST NOT be returned.
        let outside_dir =
            std::env::temp_dir().join(format!("t0-daemon-outside-{}", std::process::id()));
        std::fs::create_dir_all(&outside_dir).unwrap();
        let outside_file = outside_dir.join("secret.jsonl");
        std::fs::write(
            &outside_file,
            "{\"message\":{\"role\":\"user\",\"content\":\"outside secret\"}}\n",
        )
        .unwrap();
        bridge
            .ingest_hook(json!({
                "provider": "claude",
                "profile": "claude-work",
                "pane_id": "45",
                "state": "working",
                "session_file": outside_file.to_string_lossy().to_string(),
                "payload": {}
            }))
            .unwrap();
        let confined_chat = bridge.get_chat("45").unwrap();
        assert_eq!(confined_chat["profile"], "claude-work");
        assert_eq!(confined_chat["messages"], json!([]));
        assert!(confined_chat["note"].as_str().is_some());

        let _ = std::fs::remove_dir_all(&outside_dir);
        let _ = std::fs::remove_dir_all(&temp);
    }

    #[cfg(windows)]
    fn decode_ps_encoded(encoded: &str) -> String {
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
    fn spawn_profile_injects_profile_env_without_wrapper() {
        let temp = std::env::temp_dir().join(format!("t0-daemon-spawn-{}", std::process::id()));
        std::fs::create_dir_all(&temp).unwrap();

        let store = Arc::new(Store::open_in_memory().unwrap());
        let backend = Arc::new(MockBackend::default());
        let bridge = FullDaemonBridge::new(backend.clone(), store, test_config(&temp));

        let res = bridge
            .spawn_profile("claude-work", Some(&temp.to_string_lossy()))
            .unwrap();
        assert_eq!(res["pane_id"], "11");

        let calls = backend.spawned.lock().unwrap();
        assert_eq!(calls.len(), 1);
        #[cfg(windows)]
        let joined = {
            assert_eq!(calls[0][3], "-EncodedCommand");
            assert!(calls[0].iter().all(|a| !a.contains(';')));
            decode_ps_encoded(&calls[0][4])
        };
        #[cfg(not(windows))]
        let joined = calls[0].join(" ");
        assert!(
            joined.contains("T0_PROFILE="),
            "missing T0_PROFILE in {joined}"
        );
        assert!(
            joined.contains("CLAUDE_CONFIG_DIR="),
            "missing CLAUDE_CONFIG_DIR in {joined}"
        );

        let _ = std::fs::remove_dir_all(&temp);
    }

    #[test]
    fn orch_a2a_two_subagents_lifecycle_and_api_snapshot() {
        let temp = std::env::temp_dir().join(format!("t0-daemon-orch-{}", std::process::id()));
        std::fs::create_dir_all(&temp).unwrap();

        let mut cfg = test_config(&temp);
        let mut codex_env = BTreeMap::new();
        codex_env.insert("CODEX_HOME".to_string(), temp.to_string_lossy().to_string());
        cfg.profiles.push(ProfileConfig {
            key: "2".into(),
            group: "CODEX".into(),
            name: "codex-plus".into(),
            provider: "codex".into(),
            shell_command: "codex".into(),
            spawn_args: vec!["codex".into()],
            home: Some(temp.to_string_lossy().to_string()),
            env: codex_env,
            access_mode: AccessMode::default(),
            billing_mode: t0_core::BillingMode::Auto,
            daily_token_budget: None,
        });

        let store = Arc::new(Store::open_in_memory().unwrap());
        let backend = Arc::new(MockBackend::default());
        let bridge = FullDaemonBridge::new(backend.clone(), store.clone(), cfg);
        let engine = t0_orch::OrchEngine::new(&store, backend.as_ref());

        // 1. One orchestrator run + two sub-agent tasks.
        engine
            .create_run("run-a2a", "A2A Build", "Implement and test feature")
            .unwrap();
        engine
            .add_task("t-impl", "run-a2a", "Implement API", "Add endpoints", &[])
            .unwrap();
        engine
            .add_task("t-test", "run-a2a", "Verify API", "Add unit tests", &[])
            .unwrap();

        // 2. Spawn 2 active dispatches with distinct pane_ids and profiles.
        let repo_str = temp.to_string_lossy().to_string();
        let d1 = bridge
            .spawn_orch_worker("t-impl", "claude-work", Some(&repo_str), false)
            .unwrap();
        let d2 = bridge
            .spawn_orch_worker("t-test", "codex-plus", Some(&repo_str), false)
            .unwrap();
        assert_ne!(d1["pane_id"], d2["pane_id"]);
        let d1_id = d1["dispatch_id"].as_str().unwrap().to_string();

        // 3. Sub-agent ask -> reply_orch -> done settlement.
        let ask_id = engine
            .ask(
                "run-a2a",
                Some("t-impl"),
                "Which port should we bind?",
                Some(&["7420".into(), "8080".into()]),
            )
            .unwrap();
        let reply_res = bridge
            .reply_orch("run-a2a", Some("t-impl"), ask_id, "7420")
            .unwrap();
        assert_eq!(reply_res["ok"], true);
        engine
            .done("t-impl", &d1_id, true, "Endpoints implemented")
            .unwrap();

        // 4. Open decision gate -> resolve_gate.
        engine
            .gate_create(
                "g-ship",
                "run-a2a",
                Some("t-test"),
                "Merge feature branch?",
                &["approve".into(), "hold".into()],
            )
            .unwrap();
        let gate_res = bridge.resolve_gate("g-ship", "approve").unwrap();
        assert_eq!(gate_res["ok"], true);
        assert_eq!(gate_res["gate"]["resolution"], "approve");

        // 5. get_orch() returns runs, tasks, dispatches, messages, and gates.
        let snap = bridge.get_orch().unwrap();
        assert_eq!(snap["runs"].as_array().unwrap().len(), 1);
        assert_eq!(snap["tasks"].as_array().unwrap().len(), 2);
        let dispatches = snap["dispatches"].as_array().unwrap();
        assert_eq!(dispatches.len(), 2);
        assert_ne!(dispatches[0]["pane_id"], dispatches[1]["pane_id"]);
        assert_ne!(dispatches[0]["profile"], dispatches[1]["profile"]);
        let messages = snap["messages"].as_array().unwrap();
        assert!(messages.iter().any(|m| m["kind"] == "ask"));
        assert!(messages.iter().any(|m| m["kind"] == "reply"));
        assert!(messages.iter().any(|m| m["kind"] == "done"));
        let gates = snap["gates"].as_array().unwrap();
        assert_eq!(gates.len(), 1);
        assert_eq!(gates[0]["resolution"], "approve");

        let _ = std::fs::remove_dir_all(&temp);
    }

    #[test]
    fn execute_bot_slot_dedup_precheck_skip_and_pane_dispatch() {
        let temp = std::env::temp_dir().join(format!("t0-daemon-bot-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&temp);
        let bots_dir = temp.join("bots");
        let work_dir = temp.join("repo");
        std::fs::create_dir_all(&work_dir).unwrap();

        let bot_dir = t0_bots::init_sample_bot(&bots_dir, "watcher", "claude-work").unwrap();
        let bot_toml = format!(
            "name = \"watcher\"\nprofile = \"claude-work\"\ncwd = \"{}\"\nschedule = \"0 */5 * * * *\"\nenabled = true\nheartbeat_only = true\naccess_mode = \"read_only\"\n",
            work_dir.to_string_lossy().replace('\\', "\\\\")
        );
        std::fs::write(bot_dir.join("bot.toml"), bot_toml).unwrap();

        let store = Arc::new(Store::open_in_memory().unwrap());
        let backend = Arc::new(MockBackend::default());
        let bridge = FullDaemonBridge::new(backend.clone(), store.clone(), test_config(&temp));

        // 1. First cron slot claim succeeds and dispatches to a pane
        let first = bridge
            .execute_bot_in_dir(
                &bots_dir,
                "watcher",
                "cron",
                Some("2026-12-28T11:30"),
                Some("check CI"),
            )
            .unwrap();
        assert_eq!(first["status"], "running");
        assert_eq!(first["pane_id"], "11");

        // 2. Duplicate cron slot MUST be skipped atomically
        let dup = bridge
            .execute_bot_in_dir(&bots_dir, "watcher", "cron", Some("2026-12-28T11:30"), None)
            .unwrap();
        assert_eq!(dup["skipped"], true);
        assert_eq!(dup["reason"], "slot already claimed");

        // 3. Precheck returning empty output skips cleanly without spawning a pane
        let skip_dir = t0_bots::init_sample_bot(&bots_dir, "quiet-bot", "claude-work").unwrap();
        let skip_toml = format!(
            "name = \"quiet-bot\"\nprofile = \"claude-work\"\ncwd = \"{}\"\nenabled = true\nprecheck_cmd = \"echo \"\n",
            work_dir.to_string_lossy().replace('\\', "\\\\")
        );
        std::fs::write(skip_dir.join("bot.toml"), skip_toml).unwrap();
        let skipped = bridge
            .execute_bot_in_dir(&bots_dir, "quiet-bot", "manual", None, None)
            .unwrap();
        assert_eq!(skipped["skipped"], true);
        assert_eq!(skipped["status"], "skipped");

        let runs = store.list_bot_runs(None, 10).unwrap();
        assert_eq!(runs.len(), 2);
        assert_eq!(backend.spawned.lock().unwrap().len(), 1);

        let _ = std::fs::remove_dir_all(&temp);
    }

    #[test]
    fn mcp_ceiling_rejects_full_access_profile_and_bot_before_precheck() {
        let temp = std::env::temp_dir().join(format!("t0-daemon-cap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&temp);
        let bots_dir = temp.join("bots");
        let work_dir = temp.join("repo");
        std::fs::create_dir_all(&work_dir).unwrap();

        let mut cfg = test_config(&temp);
        cfg.profiles.push(ProfileConfig {
            key: "2".into(),
            group: "CODEX".into(),
            name: "codex-yolo".into(),
            provider: "codex".into(),
            shell_command: "codex".into(),
            spawn_args: vec!["codex".into()],
            home: Some(temp.to_string_lossy().to_string()),
            env: BTreeMap::new(),
            access_mode: AccessMode::FullAccess,
            billing_mode: t0_core::BillingMode::Auto,
            daily_token_budget: None,
        });

        let marker = temp.join("precheck-ran.txt");
        let bot_dir = t0_bots::init_sample_bot(&bots_dir, "yolo-bot", "claude-work").unwrap();
        let precheck_cmd = format!("echo ran > \"{}\" && echo dirty", marker.to_string_lossy());
        let bot_toml = format!(
            "name = \"yolo-bot\"\nprofile = \"claude-work\"\ncwd = \"{}\"\nenabled = true\naccess_mode = \"full_access\"\nprecheck_cmd = '{}'\n",
            work_dir.to_string_lossy().replace('\\', "\\\\"),
            precheck_cmd
        );
        std::fs::write(bot_dir.join("bot.toml"), bot_toml).unwrap();

        let store = Arc::new(Store::open_in_memory().unwrap());
        let backend = Arc::new(MockBackend::default());
        let bridge = FullDaemonBridge::new(backend.clone(), store.clone(), cfg);

        let engine = t0_orch::OrchEngine::new(&store, backend.as_ref());
        engine.create_run("r1", "Run", "Obj").unwrap();
        engine.add_task("t1", "r1", "Task", "Spec", &[]).unwrap();

        // Supervised MCP session cannot launch a FullAccess profile.
        let spawn_err = bridge
            .spawn_orch_worker_capped(
                "t1",
                "codex-yolo",
                Some(&work_dir.to_string_lossy()),
                false,
                None,
                None,
                None,
                AccessMode::Supervised,
            )
            .unwrap_err();
        assert!(spawn_err.to_string().contains("exceeds MCP ceiling"));
        assert!(backend.spawned.lock().unwrap().is_empty());

        // Supervised MCP session cannot launch a FullAccess bot (and precheck MUST NOT run).
        let bot_err = bridge
            .execute_bot_in_dir_capped(
                &bots_dir,
                "yolo-bot",
                "manual",
                None,
                None,
                Some(AccessMode::Supervised),
            )
            .unwrap_err();
        assert!(
            bot_err.to_string().contains("exceeds MCP ceiling"),
            "unexpected error: {bot_err}"
        );
        assert!(!marker.exists());
        assert!(store.list_bot_runs(None, 10).unwrap().is_empty());

        let _ = std::fs::remove_dir_all(&temp);
    }

    #[test]
    fn telegram_private_dm_and_pending_approval_checks() {
        let allowed = [12345_i64];
        assert!(is_private_dm_authorized(&allowed, 12345, 12345));
        assert!(!is_private_dm_authorized(&allowed, 12345, -100999));
        assert!(!is_private_dm_authorized(&allowed, 99999, 99999));

        let temp = std::env::temp_dir().join(format!("t0-daemon-tg-{}", std::process::id()));
        std::fs::create_dir_all(&temp).unwrap();
        let store = Arc::new(Store::open_in_memory().unwrap());
        let backend = Arc::new(MockBackend::default());
        let bridge = FullDaemonBridge::new(backend, store.clone(), test_config(&temp));

        // Pane not in waiting_approval -> refused cleanly.
        let idle_resp = execute_telegram_command(
            &bridge,
            TelegramCommand::Approve {
                pane_id: "42".into(),
            },
        );
        assert_eq!(idle_resp, "No pending approval on pane #42.");

        store
            .upsert_pane_state(
                "42",
                Some("claude-work"),
                Some("claude"),
                None,
                "working",
                None,
                None,
            )
            .unwrap();
        let working_resp = execute_telegram_command(
            &bridge,
            TelegramCommand::Deny {
                pane_id: "42".into(),
            },
        );
        assert_eq!(working_resp, "No pending approval on pane #42.");

        // Pane in waiting_approval -> allowed.
        store
            .upsert_pane_state(
                "42",
                Some("claude-work"),
                Some("claude"),
                None,
                "waiting_approval",
                Some("Run command?"),
                None,
            )
            .unwrap();
        let ok_resp = execute_telegram_command(
            &bridge,
            TelegramCommand::Approve {
                pane_id: "42".into(),
            },
        );
        assert_eq!(ok_resp, "Approved #42.");

        let _ = std::fs::remove_dir_all(&temp);
    }

    #[test]
    fn headless_bot_env_scrubbing_removes_daemon_secrets() {
        let mut cfg = test_config(Path::new("."));
        cfg.telegram.bot_token_env = "CUSTOM_TG_ENV".into();
        cfg.hooks.notify.webhook_url_env = "CUSTOM_WH_ENV".into();
        cfg.hosts.insert(
            "box".into(),
            t0_core::HostConfig {
                url: "http://127.0.0.1:7420".into(),
                token_env: "CUSTOM_HOST_ENV".into(),
                ssh: None,
            },
        );

        let mut cmd = std::process::Command::new("echo");
        scrub_daemon_secret_env(&mut cmd, &cfg);
        let removed: Vec<String> = cmd
            .get_envs()
            .filter(|(_, v)| v.is_none())
            .map(|(k, _)| k.to_string_lossy().to_string())
            .collect();
        for expected in [
            "T0_TELEGRAM_BOT_TOKEN",
            "T0_NOTIFY_WEBHOOK_URL",
            "T0_HOST_TOKEN",
            "CUSTOM_TG_ENV",
            "CUSTOM_WH_ENV",
            "CUSTOM_HOST_ENV",
        ] {
            assert!(
                removed.iter().any(|k| k == expected),
                "expected {expected} to be scrubbed, got {removed:?}"
            );
        }
    }

    #[test]
    fn guardrail_pauses_bot_and_orch_spawn_on_exceeded_daily_budget() {
        let temp = std::env::temp_dir().join(format!("t0-daemon-guardrail-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&temp);
        let bots_dir = temp.join("bots");
        let work_dir = temp.join("repo");
        std::fs::create_dir_all(&work_dir).unwrap();

        let mut cfg = test_config(&temp);
        cfg.general.enforce_quota_guardrails = true;
        cfg.profiles[0].daily_token_budget = Some(1000);

        let marker = temp.join("precheck-should-not-run.txt");
        let bot_dir = t0_bots::init_sample_bot(&bots_dir, "budget-bot", "claude-work").unwrap();
        let precheck_cmd = format!("echo ran > \"{}\" && echo dirty", marker.to_string_lossy());
        let bot_toml = format!(
            "name = \"budget-bot\"\nprofile = \"claude-work\"\ncwd = \"{}\"\nenabled = true\nprecheck_cmd = '{}'\n",
            work_dir.to_string_lossy().replace('\\', "\\\\"),
            precheck_cmd
        );
        std::fs::write(bot_dir.join("bot.toml"), bot_toml).unwrap();

        let store = Arc::new(Store::open_in_memory().unwrap());
        store.set_meta("usage_accounting_version", "2").unwrap();
        let today = chrono::Utc::now().format("%Y-%m-%d").to_string();
        store
            .add_usage_daily(&today, "claude-work", "claude", 700, 300, 5000, 0)
            .unwrap();

        let backend = Arc::new(MockBackend::default());
        let bridge = FullDaemonBridge::new(backend.clone(), store.clone(), cfg);

        let engine = t0_orch::OrchEngine::new(&store, backend.as_ref());
        engine.create_run("r1", "Run 1", "Obj").unwrap();
        engine.add_task("t1", "r1", "Task 1", "Spec", &[]).unwrap();

        // 1. orch spawn_orch_worker_capped pauses BEFORE claiming lease or spawning
        let spawn_err = bridge
            .spawn_orch_worker_capped(
                "t1",
                "claude-work",
                Some(&work_dir.to_string_lossy()),
                false,
                None,
                None,
                None,
                AccessMode::Supervised,
            )
            .unwrap_err();
        assert!(
            spawn_err.to_string().contains("guardrail pause"),
            "unexpected spawn_err: {spawn_err}"
        );
        let task = store.get_task("t1").unwrap().unwrap();
        assert_eq!(task.status, "ready");
        assert_eq!(task.owner_dispatch_id, None);
        assert!(backend.spawned.lock().unwrap().is_empty());

        // 2. fanout_orch pauses BEFORE claiming leases or spawning
        let fanout_err = bridge
            .fanout_orch(
                "r1",
                "claude-work",
                Some(&work_dir.to_string_lossy()),
                false,
                2,
                None,
            )
            .unwrap_err();
        assert!(
            fanout_err.to_string().contains("guardrail pause"),
            "unexpected fanout_err: {fanout_err}"
        );
        assert!(backend.spawned.lock().unwrap().is_empty());

        // 3. manual bot run returns guardrail pause error and does NOT run precheck or spawn
        let bot_err = bridge
            .execute_bot_in_dir_capped(&bots_dir, "budget-bot", "manual", None, None, None)
            .unwrap_err();
        assert!(
            bot_err.to_string().contains("guardrail pause"),
            "unexpected bot_err: {bot_err}"
        );
        assert!(!marker.exists());
        assert!(backend.spawned.lock().unwrap().is_empty());

        // 4. cron bot run records a "skipped" bot_runs row with reason instead of spawning
        let cron_res = bridge
            .execute_bot_in_dir_capped(
                &bots_dir,
                "budget-bot",
                "cron",
                Some("2026-12-29T04:00"),
                None,
                None,
            )
            .unwrap();
        assert_eq!(cron_res["skipped"], true);
        assert_eq!(cron_res["status"], "skipped");
        assert!(
            cron_res["reason"]
                .as_str()
                .unwrap_or("")
                .contains("guardrail pause")
        );
        assert!(!marker.exists());
        assert!(backend.spawned.lock().unwrap().is_empty());
        let bot_runs = store.list_bot_runs(Some("budget-bot"), 10).unwrap();
        assert_eq!(bot_runs.len(), 1);
        assert_eq!(bot_runs[0].status, "skipped");
        assert!(
            bot_runs[0]
                .summary
                .as_deref()
                .unwrap_or("")
                .contains("guardrail pause")
        );

        let _ = std::fs::remove_dir_all(&temp);
    }

    #[test]
    fn daemon_get_usage_includes_analytics_14_days() {
        let temp = std::env::temp_dir().join(format!("t0-daemon-usage-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&temp);
        std::fs::create_dir_all(&temp).unwrap();

        let mut cfg = test_config(&temp);
        cfg.profiles[0].daily_token_budget = Some(10_000);

        let store = Arc::new(Store::open_in_memory().unwrap());
        store.set_meta("usage_accounting_version", "2").unwrap();
        let today = chrono::Utc::now().date_naive();
        let today_str = today.format("%Y-%m-%d").to_string();
        let three_days_ago = (today - chrono::Duration::days(3))
            .format("%Y-%m-%d")
            .to_string();

        store
            .add_usage_daily(
                &three_days_ago,
                "claude-work",
                "claude",
                1000,
                200,
                3000,
                50,
            )
            .unwrap();
        store
            .add_usage_daily(&today_str, "claude-work", "claude", 500, 250, 1500, 100)
            .unwrap();

        let backend = Arc::new(MockBackend::default());
        let bridge = FullDaemonBridge::new(backend, store, cfg);
        let usage = bridge.get_usage().unwrap();

        assert!(usage.get("summary").is_some());
        assert!(usage.get("profiles").is_some());
        assert!(usage.get("daily").is_some());
        assert!(usage.get("recommended_profiles").is_some());

        let analytics = usage.get("analytics").expect("analytics field must exist");
        assert_eq!(analytics["days"].as_array().unwrap().len(), 14);
        let daily_tokens = analytics["daily_tokens"].as_array().unwrap();
        assert_eq!(daily_tokens.len(), 14);
        // Today is index 13: 500 + 250 + 100 = 850 fresh tokens.
        assert_eq!(daily_tokens[13].as_u64().unwrap(), 850);
        // 3 days ago is index 10: 1000 + 200 + 50 = 1250 fresh tokens.
        assert_eq!(daily_tokens[10].as_u64().unwrap(), 1250);
        assert_eq!(analytics["today_tokens"].as_u64().unwrap(), 850);
        assert!(analytics["cache_hit_ratio"].as_f64().is_some());

        let profs = analytics["profiles"].as_array().unwrap();
        assert_eq!(profs.len(), 1);
        assert_eq!(profs[0]["profile"], "claude-work");
        assert_eq!(profs[0]["today_tokens"].as_u64().unwrap(), 850);
        assert_eq!(profs[0]["daily_token_budget"].as_u64().unwrap(), 10_000);

        let _ = std::fs::remove_dir_all(&temp);
    }

    #[test]
    fn guardrail_scans_fresh_jsonl_and_pauses_without_prior_usage_call() {
        let temp =
            std::env::temp_dir().join(format!("t0-daemon-fresh-jsonl-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&temp);
        let projects_dir = temp.join("projects").join("proj-a");
        let bots_dir = temp.join("bots");
        let work_dir = temp.join("repo");
        std::fs::create_dir_all(&projects_dir).unwrap();
        std::fs::create_dir_all(&work_dir).unwrap();

        // Write a fresh JSONL session log exceeding 95% of daily_token_budget (960 / 1000)
        // with NO prior `t0 usage` or `add_usage_daily` call.
        let now_rfc3339 = chrono::Utc::now().to_rfc3339();
        let line = serde_json::json!({
            "timestamp": now_rfc3339,
            "message": {
                "usage": {
                    "input_tokens": 700,
                    "output_tokens": 260,
                    "cache_read_input_tokens": 4000,
                    "cache_creation_input_tokens": 0
                }
            }
        });
        std::fs::write(projects_dir.join("session.jsonl"), format!("{line}\n")).unwrap();

        let mut cfg = test_config(&temp);
        cfg.general.enforce_quota_guardrails = true;
        cfg.profiles[0].daily_token_budget = Some(1000);

        let bot_dir = t0_bots::init_sample_bot(&bots_dir, "fresh-bot", "claude-work").unwrap();
        let bot_toml = format!(
            "name = \"fresh-bot\"\nprofile = \"claude-work\"\ncwd = \"{}\"\nenabled = true\n",
            work_dir.to_string_lossy().replace('\\', "\\\\"),
        );
        std::fs::write(bot_dir.join("bot.toml"), bot_toml).unwrap();

        let store = Arc::new(Store::open_in_memory().unwrap());
        let backend = Arc::new(MockBackend::default());
        let bridge = FullDaemonBridge::new(backend.clone(), store.clone(), cfg);

        let engine = t0_orch::OrchEngine::new(&store, backend.as_ref());
        engine.create_run("r1", "Run 1", "Obj").unwrap();
        engine.add_task("t1", "r1", "Task 1", "Spec", &[]).unwrap();

        let spawn_err = bridge
            .spawn_orch_worker_capped(
                "t1",
                "claude-work",
                Some(&work_dir.to_string_lossy()),
                false,
                None,
                None,
                None,
                AccessMode::Supervised,
            )
            .unwrap_err();
        assert!(
            is_guardrail_pause_error(&spawn_err),
            "expected GuardrailPauseError, got: {spawn_err}"
        );
        assert_eq!(store.get_task("t1").unwrap().unwrap().status, "ready");
        assert!(backend.spawned.lock().unwrap().is_empty());

        let fanout_err = bridge
            .fanout_orch(
                "r1",
                "claude-work",
                Some(&work_dir.to_string_lossy()),
                false,
                2,
                None,
            )
            .unwrap_err();
        assert!(is_guardrail_pause_error(&fanout_err));

        let bot_err = bridge
            .execute_bot_in_dir_capped(&bots_dir, "fresh-bot", "manual", None, None, None)
            .unwrap_err();
        assert!(is_guardrail_pause_error(&bot_err));
        assert!(backend.spawned.lock().unwrap().is_empty());
        assert_eq!(
            store.get_meta("usage_rebuild_complete").unwrap().as_deref(),
            Some("1")
        );

        let _ = std::fs::remove_dir_all(&temp);
    }

    #[test]
    fn guardrail_fails_closed_on_future_version_and_allows_home_none_nonzero_budget() {
        let temp =
            std::env::temp_dir().join(format!("t0-daemon-fail-closed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&temp);
        std::fs::create_dir_all(&temp).unwrap();

        let mut cfg = test_config(&temp);
        cfg.general.enforce_quota_guardrails = true;
        cfg.profiles[0].daily_token_budget = Some(1000);

        let store = Arc::new(Store::open_in_memory().unwrap());
        store.set_meta("usage_accounting_version", "99").unwrap();

        let err =
            enforce_profile_guardrail(&cfg, &store, &cfg.profiles[0], false, false).unwrap_err();
        assert!(
            !is_guardrail_pause_error(&err),
            "future version refusal must not be treated as GuardrailPauseError: {err}"
        );
        assert!(err.to_string().contains("guardrail check failed"));

        // --ignore-quota MUST NOT bypass future DB accounting version refusal.
        let ignored_err =
            enforce_profile_guardrail(&cfg, &store, &cfg.profiles[0], false, true).unwrap_err();
        assert!(!is_guardrail_pause_error(&ignored_err));

        // home == None with non-zero budget warns without blocking Allow; budget == Some(0) still pauses.
        let store2 = Arc::new(Store::open_in_memory().unwrap());
        let mut no_home_cfg = cfg.clone();
        no_home_cfg.profiles[0].home = None;
        no_home_cfg.profiles[0].daily_token_budget = Some(1000);
        assert_eq!(
            enforce_profile_guardrail(
                &no_home_cfg,
                &store2,
                &no_home_cfg.profiles[0],
                false,
                false
            )
            .unwrap(),
            None
        );

        no_home_cfg.profiles[0].daily_token_budget = Some(0);
        let zero_err = enforce_profile_guardrail(
            &no_home_cfg,
            &store2,
            &no_home_cfg.profiles[0],
            false,
            false,
        )
        .unwrap_err();
        assert!(is_guardrail_pause_error(&zero_err));

        let _ = std::fs::remove_dir_all(&temp);
    }

    #[test]
    fn guardrail_aggregates_shared_canonical_home_across_peers() {
        let temp =
            std::env::temp_dir().join(format!("t0-daemon-shared-home-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&temp);
        let projects_dir = temp.join("projects").join("proj");
        std::fs::create_dir_all(&projects_dir).unwrap();

        let now_rfc3339 = chrono::Utc::now().to_rfc3339();
        let line = serde_json::json!({
            "timestamp": now_rfc3339,
            "message": {
                "usage": {
                    "input_tokens": 500,
                    "output_tokens": 0,
                    "cache_read_input_tokens": 0,
                    "cache_creation_input_tokens": 0
                }
            }
        });
        let session_path = projects_dir.join("shared.jsonl");
        std::fs::write(&session_path, format!("{line}\n")).unwrap();

        let mut cfg = test_config(&temp);
        cfg.general.enforce_quota_guardrails = true;
        cfg.profiles[0].name = "claude-a".into();
        cfg.profiles[0].daily_token_budget = Some(1000);
        let mut peer = cfg.profiles[0].clone();
        peer.key = "2".into();
        peer.name = "claude-b".into();
        cfg.profiles.push(peer);

        let store = Arc::new(Store::open_in_memory().unwrap());

        // At 500/1000, claude-b is warned with the shared canonical home advisory.
        let warn = enforce_profile_guardrail(&cfg, &store, &cfg.profiles[1], false, false)
            .unwrap()
            .expect("expected shared-home warning");
        assert!(
            warn.contains("shared canonical home with [claude-a]"),
            "unexpected warning: {warn}"
        );

        // Append another 460 tokens -> 960/1000 (>95%) credited to claude-a,
        // and claude-b MUST pause via shared-home aggregation.
        let line2 = serde_json::json!({
            "timestamp": now_rfc3339,
            "message": {
                "usage": {
                    "input_tokens": 460,
                    "output_tokens": 0,
                    "cache_read_input_tokens": 0,
                    "cache_creation_input_tokens": 0
                }
            }
        });
        let mut content = std::fs::read_to_string(&session_path).unwrap();
        content.push_str(&format!("{line2}\n"));
        std::fs::write(&session_path, content).unwrap();

        let pause_err =
            enforce_profile_guardrail(&cfg, &store, &cfg.profiles[1], false, false).unwrap_err();
        assert!(
            is_guardrail_pause_error(&pause_err),
            "expected shared-home Pause on claude-b, got: {pause_err}"
        );

        let _ = std::fs::remove_dir_all(&temp);
    }

    #[test]
    fn daemon_get_usage_skips_budget_paused_profile_in_recommendation() {
        let temp =
            std::env::temp_dir().join(format!("t0-daemon-rec-guarded-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&temp);
        let home_a = temp.join("home-a");
        let home_b = temp.join("home-b");
        std::fs::create_dir_all(&home_a).unwrap();
        std::fs::create_dir_all(&home_b).unwrap();

        let mut cfg = test_config(&home_a);
        cfg.profiles = vec![
            ProfileConfig {
                key: "1".into(),
                group: "CODEX".into(),
                name: "codex-exhausted".into(),
                provider: "codex".into(),
                shell_command: "codex".into(),
                spawn_args: vec!["codex".into()],
                home: Some(home_a.to_string_lossy().to_string()),
                env: BTreeMap::new(),
                access_mode: AccessMode::default(),
                billing_mode: t0_core::BillingMode::Auto,
                daily_token_budget: Some(1000),
            },
            ProfileConfig {
                key: "2".into(),
                group: "CODEX".into(),
                name: "codex-healthy".into(),
                provider: "codex".into(),
                shell_command: "codex".into(),
                spawn_args: vec!["codex".into()],
                home: Some(home_b.to_string_lossy().to_string()),
                env: BTreeMap::new(),
                access_mode: AccessMode::default(),
                billing_mode: t0_core::BillingMode::Auto,
                daily_token_budget: Some(10_000),
            },
        ];

        let store = Arc::new(Store::open_in_memory().unwrap());
        store.set_meta("usage_accounting_version", "2").unwrap();
        let today = chrono::Utc::now().format("%Y-%m-%d").to_string();
        store
            .add_usage_daily(&today, "codex-exhausted", "codex", 1000, 0, 0, 0)
            .unwrap();
        store
            .add_usage_daily(&today, "codex-healthy", "codex", 100, 0, 0, 0)
            .unwrap();

        let backend = Arc::new(MockBackend::default());
        let bridge = FullDaemonBridge::new(backend, store.clone(), cfg);

        let usage = bridge.get_usage().unwrap();
        assert_eq!(usage["recommended_profiles"]["codex"], "codex-healthy");

        // Once codex-healthy is also exhausted, codex has no recommended profile.
        store
            .add_usage_daily(&today, "codex-healthy", "codex", 9900, 0, 0, 0)
            .unwrap();
        let usage2 = bridge.get_usage().unwrap();
        assert!(usage2["recommended_profiles"].get("codex").is_none());

        let _ = std::fs::remove_dir_all(&temp);
    }
}
