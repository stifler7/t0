use anyhow::{Result, anyhow};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use t0_agents::{
    HookEnvelope, fetch_live_quotas, normalize_hook_event, read_recent_transcript,
    recommend_next_profile, scan_all_profiles,
};
use t0_bots::{default_bots_dir, discover_bots, validate_bot_name};
use t0_core::{T0Config, expand_tilde};
use t0_server::{DaemonBridge, ServerState, load_or_create_token, resolve_bind_addr, serve};
use t0_store::Store;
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

    fn get_pane_text(&self, pane_id: &str, lines: Option<i32>, escapes: bool) -> Result<String> {
        if !self.backend.capabilities().can_read {
            return Err(anyhow!(
                "unsupported: backend '{}' does not support get-text",
                self.backend.name()
            ));
        }
        let start_line = lines.map(|n| -n.abs());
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
        let prof = self
            .config
            .profiles
            .iter()
            .find(|p| p.name.eq_ignore_ascii_case(profile) || p.key == profile)
            .ok_or_else(|| anyhow!("unknown profile '{profile}'"))?;

        let cwd = match workdir {
            Some(raw) => {
                if raw.contains(';') || raw.starts_with('-') || raw.chars().any(char::is_control) {
                    return Err(anyhow!("invalid workdir path"));
                }
                let p = expand_tilde(raw);
                if !p.is_dir() {
                    return Err(anyhow!("invalid workdir: directory does not exist"));
                }
                p
            }
            None => std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
        };

        let pane_id =
            self.backend
                .split_pane(None, SplitDirection::Right, 50, &cwd, &prof.spawn_args)?;

        Ok(json!({
            "profile": prof.name,
            "provider": prof.provider,
            "cwd": cwd.to_string_lossy(),
            "pane_id": pane_id,
        }))
    }

    fn get_chat(&self, pane_id: &str) -> Result<Value> {
        let saved = self
            .store
            .list_pane_states()
            .unwrap_or_default()
            .into_iter()
            .find(|s| s.pane_id == pane_id);

        let profile = saved
            .as_ref()
            .and_then(|s| s.profile.as_deref())
            .and_then(|name| self.config.profiles.iter().find(|p| p.name == name))
            .or_else(|| self.config.profiles.first());

        let messages = if let Some(prof) = profile {
            if let Some(ref home_raw) = prof.home {
                let home = expand_tilde(home_raw);
                read_recent_transcript(&home, &prof.provider, 40).unwrap_or_default()
            } else {
                Vec::new()
            }
        } else {
            Vec::new()
        };

        Ok(json!({
            "pane_id": pane_id,
            "profile": profile.map(|p| p.name.as_str()),
            "messages": messages,
        }))
    }

    fn get_usage(&self) -> Result<Value> {
        let summary = scan_all_profiles(&self.config, &self.store)?;
        let quotas = fetch_live_quotas(&self.config, &self.store);
        let daily = self.store.list_usage_daily(14)?;
        let recommended_by_provider: serde_json::Map<String, Value> = ["codex", "claude", "agy"]
            .iter()
            .filter_map(|prov| {
                recommend_next_profile(prov, &self.config.profiles, &quotas)
                    .map(|p| ((*prov).to_string(), json!(p.name)))
            })
            .collect();

        Ok(json!({
            "summary": summary,
            "profiles": quotas,
            "daily": daily,
            "recommended_profiles": recommended_by_provider,
        }))
    }

    fn get_orch(&self) -> Result<Value> {
        let runs = self.store.list_runs()?;
        let mut all_tasks = Vec::new();
        let mut all_gates = Vec::new();
        for run in &runs {
            if let Ok(mut t) = self.store.list_tasks(&run.id) {
                all_tasks.append(&mut t);
            }
            if let Ok(mut g) = self.store.list_gates(&run.id) {
                all_gates.append(&mut g);
            }
        }
        Ok(json!({
            "runs": runs,
            "tasks": all_tasks,
            "gates": all_gates,
        }))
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
                    "next_run": b
                        .next_run(chrono::Utc::now())
                        .ok()
                        .flatten()
                        .map(|t| t.to_rfc3339()),
                })
            })
            .collect();
        Ok(json!({
            "bots": items,
            "asks": [],
        }))
    }

    fn trigger_bot(&self, name: &str) -> Result<Value> {
        validate_bot_name(name)?;
        let dir = default_bots_dir();
        let bots = discover_bots(&dir)?;
        let bot = bots
            .into_iter()
            .find(|b| b.config.name == name)
            .ok_or_else(|| anyhow!("bot '{name}' not found"))?;
        Ok(json!({
            "triggered": bot.config.name,
            "profile": bot.config.profile,
            "cwd": bot.resolved_cwd().to_string_lossy(),
        }))
    }

    fn ingest_hook(&self, payload: Value) -> Result<()> {
        if let Ok(env) = serde_json::from_value::<HookEnvelope>(payload.clone()) {
            let pane_id = env.pane_id.as_deref().unwrap_or("unknown");
            let payload_str = serde_json::to_string(&env.payload).unwrap_or_default();
            self.store.upsert_pane_state(
                pane_id,
                env.profile.as_deref(),
                Some(&env.provider),
                env.cwd.as_deref(),
                env.state.as_str(),
                env.reason.as_deref(),
                None,
            )?;
            let _ = self.store.record_hook_event(
                Some(pane_id),
                env.profile.as_deref(),
                Some(&env.provider),
                env.event_type.as_deref(),
                &payload_str,
            );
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
        let payload_str = serde_json::to_string(&payload).unwrap_or_default();
        self.store.upsert_pane_state(
            pane_id,
            profile,
            Some(provider),
            payload.get("cwd").and_then(Value::as_str),
            state.as_str(),
            reason.as_deref(),
            None,
        )?;
        let _ = self.store.record_hook_event(
            Some(pane_id),
            profile,
            Some(provider),
            payload.get("event").and_then(Value::as_str),
            &payload_str,
        );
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
) -> Result<()> {
    let port = port_override.unwrap_or(cfg.server.port);
    let bind_spec = bind_override
        .map(str::to_string)
        .unwrap_or_else(|| cfg.server.bind.clone());
    // Validate bind address BEFORE creating or loading auth.token on disk.
    let local_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port);
    let primary_addr = resolve_bind_addr(&bind_spec, port)?;
    let token = load_or_create_token(&token_path())?;

    let bridge = Arc::new(FullDaemonBridge::new(backend, store, cfg));
    let state = Arc::new(ServerState::new(bridge, token));

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;

    rt.block_on(async move {
        if primary_addr == local_addr {
            println!("t0 daemon listening on http://{local_addr} (loopback only)");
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
