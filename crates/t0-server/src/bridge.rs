use anyhow::{Result, anyhow};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::Arc;
use t0_core::{T0Config, expand_tilde};
use t0_terminal::{SplitDirection, TerminalBackend};

/// Decoupled bridge connecting `t0-server` HTTP/WebSocket handlers to the
/// underlying terminal backend, SQLite store, agent transcripts, orchestrator,
/// and bot scheduler.
pub trait DaemonBridge: Send + Sync {
    fn list_panes(&self) -> Result<Vec<Value>>;
    fn get_pane_text(&self, pane_id: &str, lines: Option<i32>, escapes: bool) -> Result<String>;
    fn send_pane_text(&self, pane_id: &str, text: &str) -> Result<()>;
    fn approve_pane(&self, pane_id: &str, allow: bool) -> Result<()>;
    fn spawn_profile(&self, profile: &str, workdir: Option<&str>) -> Result<Value>;
    fn get_chat(&self, pane_id: &str) -> Result<Value>;
    fn get_usage(&self) -> Result<Value>;
    fn get_orch(&self) -> Result<Value>;
    fn get_bots(&self) -> Result<Value>;
    fn trigger_bot(&self, name: &str) -> Result<Value>;
    fn ingest_hook(&self, payload: Value) -> Result<()>;
}

/// Lightweight default `DaemonBridge` backed directly by `TerminalBackend` and
/// `T0Config`. Wave 2 wraps or replaces this with full `t0-store` + `t0-agents`
/// + `t0-orch` + `t0-bots` integration.
pub struct TerminalDaemonBridge {
    backend: Arc<dyn TerminalBackend>,
    config: T0Config,
}

impl TerminalDaemonBridge {
    pub fn new(backend: Arc<dyn TerminalBackend>, config: T0Config) -> Self {
        Self { backend, config }
    }

    pub fn capabilities(&self) -> t0_terminal::Capabilities {
        self.backend.capabilities()
    }
}

impl DaemonBridge for TerminalDaemonBridge {
    fn list_panes(&self) -> Result<Vec<Value>> {
        let panes = self.backend.list_panes()?;
        let caps = self.backend.capabilities();
        let mut out = Vec::with_capacity(panes.len());
        for pane in panes {
            let status = match &pane.kind {
                t0_terminal::PaneKind::Agent(_) => "WORK",
                t0_terminal::PaneKind::IdleShell => "IDLE",
                _ => "IDLE",
            };
            let mut val = serde_json::to_value(&pane)?;
            if let Some(obj) = val.as_object_mut() {
                obj.insert("status".into(), json!(status));
                obj.insert("can_read".into(), json!(caps.can_read));
                obj.insert("can_send".into(), json!(caps.can_send));
            }
            out.push(val);
        }
        Ok(out)
    }

    fn get_pane_text(&self, pane_id: &str, lines: Option<i32>, escapes: bool) -> Result<String> {
        let caps = self.backend.capabilities();
        if !caps.can_read {
            return Err(anyhow!(
                "unsupported: backend '{}' does not support get-text",
                self.backend.name()
            ));
        }
        let start_line = lines.map(|n| -n.abs());
        self.backend.get_text(pane_id, start_line, escapes)
    }

    fn send_pane_text(&self, pane_id: &str, text: &str) -> Result<()> {
        let caps = self.backend.capabilities();
        if !caps.can_send {
            return Err(anyhow!(
                "unsupported: backend '{}' does not support send-text",
                self.backend.name()
            ));
        }
        self.backend.send_text(pane_id, text)
    }

    fn approve_pane(&self, pane_id: &str, allow: bool) -> Result<()> {
        let seq = if allow { "y\n" } else { "n\n" };
        self.send_pane_text(pane_id, seq)
    }

    fn spawn_profile(&self, profile: &str, workdir: Option<&str>) -> Result<Value> {
        let prof = self
            .config
            .profiles
            .iter()
            .find(|p| p.name.eq_ignore_ascii_case(profile) || p.key == profile)
            .ok_or_else(|| anyhow!("unknown profile '{profile}'"))?;

        let cwd = workdir
            .map(expand_tilde)
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));

        let pane_id =
            self.backend
                .split_pane(None, SplitDirection::Right, 50, &cwd, &prof.spawn_args)?;

        Ok(json!({
            "profile": prof.name,
            "cwd": cwd.to_string_lossy(),
            "pane_id": pane_id,
        }))
    }

    fn get_chat(&self, pane_id: &str) -> Result<Value> {
        Ok(json!({
            "pane_id": pane_id,
            "messages": [],
            "note": "No structured chat store attached yet."
        }))
    }

    fn get_usage(&self) -> Result<Value> {
        Ok(json!({
            "profiles": [],
            "daily": []
        }))
    }

    fn get_orch(&self) -> Result<Value> {
        Ok(json!({
            "workflows": [],
            "tasks": []
        }))
    }

    fn get_bots(&self) -> Result<Value> {
        Ok(json!({
            "bots": [],
            "asks": []
        }))
    }

    fn trigger_bot(&self, name: &str) -> Result<Value> {
        Err(anyhow!("bot scheduler not wired for '{name}'"))
    }

    fn ingest_hook(&self, _payload: Value) -> Result<()> {
        Ok(())
    }
}
