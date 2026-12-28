use crate::{
    Capabilities, PaneInfo, PaneKind, SplitDirection, TerminalBackend, classify_screen_text,
    classify_title,
};
use anyhow::{Context, Result, bail};
use std::path::Path;
use std::process::Command;

pub struct TmuxBackend {
    self_pane: Option<String>,
}

impl TmuxBackend {
    pub fn new() -> Self {
        Self {
            self_pane: std::env::var("TMUX_PANE").ok(),
        }
    }

    fn run_tmux(&self, args: &[String]) -> Result<String> {
        let out = Command::new("tmux")
            .args(args)
            .output()
            .context("invoking tmux")?;
        if !out.status.success() {
            bail!(
                "tmux failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(String::from_utf8_lossy(&out.stdout).to_string())
    }
}

impl Default for TmuxBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl TerminalBackend for TmuxBackend {
    fn name(&self) -> &'static str {
        "tmux"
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
        let fmt = "#{pane_id}\t#{window_id}\t#{session_id}\t#{pane_current_command}\t#{pane_current_path}\t#{pane_width}\t#{pane_height}\t#{pane_active}";
        let raw = self.run_tmux(&["list-panes".into(), "-a".into(), "-F".into(), fmt.into()])?;
        let mut panes = Vec::new();
        for line in raw.lines() {
            let parts: Vec<&str> = line.split('\t').collect();
            if parts.len() < 8 {
                continue;
            }
            let pid = parts[0].to_string();
            let is_self = self.self_pane.as_deref() == Some(pid.as_str());
            let title = parts[3].to_string();
            let mut kind = classify_title(&title, is_self);
            if kind == PaneKind::BusyShell
                && let Ok(tail) = self.get_text(&pid, Some(-25), false)
                && let Some(refined) = classify_screen_text(&tail)
            {
                kind = refined;
            }
            panes.push(PaneInfo {
                kind,
                pane_id: pid,
                tab_id: parts[1].to_string(),
                window_id: parts[2].to_string(),
                title,
                cwd: Some(parts[4].to_string()),
                cols: parts[5].parse().unwrap_or(80),
                rows: parts[6].parse().unwrap_or(24),
                is_active: parts[7] == "1",
            });
        }
        Ok(panes)
    }

    fn get_text(&self, pane_id: &str, start_line: Option<i32>, escapes: bool) -> Result<String> {
        let mut args = vec![
            "capture-pane".into(),
            "-p".into(),
            "-t".into(),
            pane_id.into(),
        ];
        if let Some(s) = start_line {
            args.push("-S".into());
            args.push(s.to_string());
        }
        if escapes {
            args.push("-e".into());
        }
        self.run_tmux(&args)
    }

    fn send_text(&self, pane_id: &str, text: &str) -> Result<()> {
        let trimmed = text.trim_end_matches(['\r', '\n']);
        let send_enter = text.ends_with('\r') || text.ends_with('\n');
        self.run_tmux(&[
            "send-keys".into(),
            "-t".into(),
            pane_id.into(),
            "-l".into(),
            "--".into(),
            trimmed.into(),
        ])?;
        if send_enter {
            self.run_tmux(&[
                "send-keys".into(),
                "-t".into(),
                pane_id.into(),
                "Enter".into(),
            ])?;
        }
        Ok(())
    }

    fn spawn_tab(&self, cwd: &Path, args: &[String]) -> Result<Option<String>> {
        let mut cli = vec![
            "new-window".into(),
            "-P".into(),
            "-F".into(),
            "#{pane_id}".into(),
            "-c".into(),
            cwd.to_string_lossy().into_owned(),
        ];
        if !args.is_empty() {
            cli.push("--".into());
            cli.extend(args.iter().cloned());
        }
        let id = self.run_tmux(&cli)?.trim().to_string();
        Ok(if id.is_empty() { None } else { Some(id) })
    }

    fn split_pane(
        &self,
        target_pane: Option<&str>,
        dir: SplitDirection,
        percent: u8,
        cwd: &Path,
        args: &[String],
    ) -> Result<Option<String>> {
        let flag = match dir {
            SplitDirection::Right | SplitDirection::Left => "-h",
            SplitDirection::Bottom | SplitDirection::Top => "-v",
        };
        let mut cli = vec![
            "split-window".into(),
            flag.into(),
            "-p".into(),
            percent.to_string(),
            "-P".into(),
            "-F".into(),
            "#{pane_id}".into(),
            "-c".into(),
            cwd.to_string_lossy().into_owned(),
        ];
        if let Some(pid) = target_pane {
            cli.push("-t".into());
            cli.push(pid.into());
        }
        if !args.is_empty() {
            cli.push("--".into());
            cli.extend(args.iter().cloned());
        }
        let id = self.run_tmux(&cli)?.trim().to_string();
        Ok(if id.is_empty() { None } else { Some(id) })
    }

    fn focus_pane(&self, pane_id: &str) -> Result<()> {
        self.run_tmux(&["select-pane".into(), "-t".into(), pane_id.into()])?;
        Ok(())
    }

    fn kill_pane(&self, pane_id: &str) -> Result<()> {
        self.run_tmux(&["kill-pane".into(), "-t".into(), pane_id.into()])?;
        Ok(())
    }
}
