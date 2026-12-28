use anyhow::{Result, anyhow};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use t0_agents::{
    HookEnvelope, fetch_live_quotas, normalize_hook_event, read_recent_transcript,
    read_transcript_file_confined, recommend_next_profile, scan_all_profiles,
};
use t0_bots::{default_bots_dir, discover_bots, validate_bot_name};
use t0_core::{T0Config, expand_tilde};
use t0_server::{
    DaemonBridge, ServerState, cwd_project_leaf, load_or_create_token, pairing_url,
    profiles_to_json, render_pairing_qr, resolve_bind_addr, serve,
};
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
        let prof = self
            .config
            .profiles
            .iter()
            .find(|p| p.name.eq_ignore_ascii_case(profile) || p.key == profile)
            .ok_or_else(|| anyhow!("unknown profile '{profile}'"))?;

        let cwd = resolve_safe_dir(workdir, "workdir")?;

        let spawn_args = t0_terminal::launch::build_profile_spawn_args(prof);
        let pane_id =
            self.backend
                .split_pane(None, SplitDirection::Right, 50, &cwd, &spawn_args)?;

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
        let prof = self
            .config
            .profiles
            .iter()
            .find(|p| p.name.eq_ignore_ascii_case(profile) || p.key == profile)
            .ok_or_else(|| anyhow!("unknown profile '{profile}'"))?
            .clone();
        let repo_root = resolve_safe_dir(repo, "repo")?;
        let res = t0_orch::OrchEngine::new(&self.store, self.backend.as_ref()).spawn_worker(
            &t0_orch::SpawnWorkerRequest {
                task_id: task_id.to_string(),
                profile: prof,
                repo_root,
                use_worktree: worktree,
                lease_secs: 1800,
                split_dir: Some(SplitDirection::Right),
            },
        )?;
        Ok(serde_json::to_value(res)?)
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

    let bridge = Arc::new(FullDaemonBridge::new(backend, store, cfg));
    let state = Arc::new(ServerState::new(bridge, token));

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;

    rt.block_on(async move {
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::sync::Mutex;
    use t0_core::{GeneralConfig, HooksConfig, ProfileConfig, ServerConfig};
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
            profiles: vec![ProfileConfig {
                key: "1".into(),
                group: "CLAUDE".into(),
                name: "claude-work".into(),
                provider: "claude".into(),
                shell_command: "claude".into(),
                spawn_args: vec!["claude".into()],
                home: Some(home_dir.to_string_lossy().to_string()),
                env,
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
}
