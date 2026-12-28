use crate::{
    Capabilities, PaneInfo, PaneKind, SplitDirection, TerminalBackend, classify_screen_text,
    classify_title,
};
use anyhow::{Context, Result, bail};
use serde_json::Value;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

pub struct KittyBackend {
    self_pane: Option<String>,
}

impl KittyBackend {
    pub fn new() -> Self {
        Self {
            self_pane: std::env::var("KITTY_WINDOW_ID").ok(),
        }
    }

    fn run_kitten(&self, args: &[String]) -> Result<String> {
        let mut cmd = Command::new("kitten");
        cmd.arg("@");
        for a in args {
            cmd.arg(a);
        }
        let out = cmd.output().context("invoking kitten @")?;
        if !out.status.success() {
            bail!(
                "kitten @ failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(String::from_utf8_lossy(&out.stdout).to_string())
    }
}

impl Default for KittyBackend {
    fn default() -> Self {
        Self::new()
    }
}

fn validate_kitty_id(pane_id: &str) -> Result<()> {
    if pane_id.is_empty() || !pane_id.bytes().all(|b| b.is_ascii_digit()) {
        bail!("invalid kitty window id '{pane_id}': expected numeric id");
    }
    Ok(())
}

impl TerminalBackend for KittyBackend {
    fn name(&self) -> &'static str {
        "kitty"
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
        self.self_pane.clone()
    }

    fn list_panes(&self) -> Result<Vec<PaneInfo>> {
        let raw = self.run_kitten(&["ls".into()])?;
        let os_wins: Vec<Value> = serde_json::from_str(&raw).context("parsing kitten @ ls")?;
        let mut panes = Vec::new();
        for os_win in os_wins {
            let wid = os_win
                .get("id")
                .and_then(Value::as_u64)
                .unwrap_or(0)
                .to_string();
            if let Some(tabs) = os_win.get("tabs").and_then(Value::as_array) {
                for tab in tabs {
                    let tid = tab
                        .get("id")
                        .and_then(Value::as_u64)
                        .unwrap_or(0)
                        .to_string();
                    if let Some(wins) = tab.get("windows").and_then(Value::as_array) {
                        for w in wins {
                            let pid = w.get("id").and_then(Value::as_u64).unwrap_or(0).to_string();
                            let title = w
                                .get("title")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string();
                            let cwd = w.get("cwd").and_then(Value::as_str).map(String::from);
                            let cols =
                                w.get("columns").and_then(Value::as_u64).unwrap_or(80) as u32;
                            let rows = w.get("lines").and_then(Value::as_u64).unwrap_or(24) as u32;
                            let is_active = w
                                .get("is_focused")
                                .and_then(Value::as_bool)
                                .unwrap_or(false);
                            let is_self = self.self_pane.as_deref() == Some(pid.as_str());
                            let mut kind = classify_title(&title, is_self);
                            if kind == PaneKind::BusyShell
                                && let Ok(tail) = self.get_text(&pid, Some(-25), false)
                                && let Some(refined) = classify_screen_text(&tail)
                            {
                                kind = refined;
                            }
                            panes.push(PaneInfo {
                                pane_id: pid,
                                tab_id: tid.clone(),
                                window_id: wid.clone(),
                                title,
                                cwd,
                                cols,
                                rows,
                                is_active,
                                kind,
                            });
                        }
                    }
                }
            }
        }
        Ok(panes)
    }

    fn get_text(&self, pane_id: &str, _start_line: Option<i32>, escapes: bool) -> Result<String> {
        validate_kitty_id(pane_id)?;
        let mut args = vec![
            "get-text".into(),
            "--match".into(),
            format!("id:{pane_id}"),
            "--extent".into(),
            "screen".into(),
        ];
        if escapes {
            args.push("--ansi".into());
        }
        self.run_kitten(&args)
    }

    fn send_text(&self, pane_id: &str, text: &str) -> Result<()> {
        validate_kitty_id(pane_id)?;
        let mut child = Command::new("kitten")
            .args([
                "@",
                "send-text",
                "--match",
                &format!("id:{pane_id}"),
                "--stdin",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .context("spawning kitten @ send-text")?;
        let write_res = if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(text.as_bytes())
        } else {
            Ok(())
        };
        let out = child.wait_with_output()?;
        write_res.context("writing stdin to kitten @ send-text")?;
        if !out.status.success() {
            bail!(
                "kitten @ send-text failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(())
    }

    fn spawn_tab(&self, cwd: &Path, args: &[String]) -> Result<Option<String>> {
        let mut cli = vec![
            "launch".into(),
            "--type=tab".into(),
            format!("--cwd={}", cwd.to_string_lossy()),
        ];
        if !args.is_empty() {
            cli.push("--".into());
            cli.extend(args.iter().cloned());
        }
        let out = self.run_kitten(&cli)?;
        let id = out.trim().to_string();
        Ok(if id.is_empty() { None } else { Some(id) })
    }

    fn split_pane(
        &self,
        _target_pane: Option<&str>,
        dir: SplitDirection,
        _percent: u8,
        cwd: &Path,
        args: &[String],
    ) -> Result<Option<String>> {
        let location = match dir {
            SplitDirection::Right | SplitDirection::Left => "--location=vsplit",
            SplitDirection::Bottom | SplitDirection::Top => "--location=hsplit",
        };
        let mut cli = vec![
            "launch".into(),
            "--type=window".into(),
            location.into(),
            format!("--cwd={}", cwd.to_string_lossy()),
        ];
        if !args.is_empty() {
            cli.push("--".into());
            cli.extend(args.iter().cloned());
        }
        let out = self.run_kitten(&cli)?;
        let id = out.trim().to_string();
        Ok(if id.is_empty() { None } else { Some(id) })
    }

    fn focus_pane(&self, pane_id: &str) -> Result<()> {
        validate_kitty_id(pane_id)?;
        self.run_kitten(&[
            "focus-window".into(),
            "--match".into(),
            format!("id:{pane_id}"),
        ])?;
        Ok(())
    }

    fn kill_pane(&self, pane_id: &str) -> Result<()> {
        validate_kitty_id(pane_id)?;
        self.run_kitten(&[
            "close-window".into(),
            "--match".into(),
            format!("id:{pane_id}"),
        ])?;
        Ok(())
    }
}
