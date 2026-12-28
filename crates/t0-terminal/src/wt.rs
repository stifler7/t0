use crate::{Capabilities, PaneInfo, SplitDirection, TerminalBackend};
use anyhow::{Context, Result, bail};
use std::path::Path;
use std::process::Command;

/// Windows Terminal adapter: supports native spawn & split via `wt.exe`.
/// Windows Terminal does not provide `get-text`/`send-text` IPC; t0 degrades cleanly
/// (chat lens, hooks, usage, and `--resume` still work via JSONL + hooks).
pub struct WtBackend {
    self_session: Option<String>,
}

impl WtBackend {
    pub fn new() -> Self {
        Self {
            self_session: std::env::var("WT_SESSION").ok(),
        }
    }
}

impl Default for WtBackend {
    fn default() -> Self {
        Self::new()
    }
}

pub(crate) fn validate_wt_arg(value: &str, label: &str) -> Result<()> {
    if value.contains(';') || value.chars().any(char::is_control) {
        bail!("wt.exe {label} contains disallowed delimiter or control character");
    }
    Ok(())
}

impl TerminalBackend for WtBackend {
    fn name(&self) -> &'static str {
        "wt"
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            can_list: false,
            can_spawn: true,
            can_read: false,
            can_send: false,
            can_focus: false,
            can_kill: false,
        }
    }

    fn self_pane_id(&self) -> Option<String> {
        self.self_session.clone()
    }

    fn list_panes(&self) -> Result<Vec<PaneInfo>> {
        Ok(Vec::new())
    }

    fn get_text(&self, _pane_id: &str, _start_line: Option<i32>, _escapes: bool) -> Result<String> {
        bail!(
            "Windows Terminal (wt.exe) does not expose pane get-text IPC; use WezTerm or Kitty for live buffer reads"
        )
    }

    fn send_text(&self, _pane_id: &str, _text: &str) -> Result<()> {
        bail!(
            "Windows Terminal (wt.exe) does not expose pane send-text IPC; use WezTerm or Kitty for interactive injection"
        )
    }

    fn spawn_tab(&self, cwd: &Path, args: &[String]) -> Result<Option<String>> {
        let cwd_str = cwd.to_string_lossy();
        validate_wt_arg(&cwd_str, "cwd")?;
        if cwd_str.starts_with('-') {
            bail!("wt.exe cwd cannot start with '-'");
        }
        let mut cmd = Command::new("wt.exe");
        cmd.args(["-w", "0", "new-tab", "-d", &cwd_str]);
        for a in args {
            validate_wt_arg(a, "arg")?;
            cmd.arg(a);
        }
        cmd.spawn().context("spawning wt.exe new-tab")?;
        Ok(None)
    }

    fn split_pane(
        &self,
        _target_pane: Option<&str>,
        dir: SplitDirection,
        _percent: u8,
        cwd: &Path,
        args: &[String],
    ) -> Result<Option<String>> {
        let cwd_str = cwd.to_string_lossy();
        validate_wt_arg(&cwd_str, "cwd")?;
        if cwd_str.starts_with('-') {
            bail!("wt.exe cwd cannot start with '-'");
        }
        let split_flag = match dir {
            SplitDirection::Right | SplitDirection::Left => "-V",
            SplitDirection::Bottom | SplitDirection::Top => "-H",
        };
        let mut cmd = Command::new("wt.exe");
        cmd.args(["-w", "0", "split-pane", split_flag, "-d", &cwd_str]);
        for a in args {
            validate_wt_arg(a, "arg")?;
            cmd.arg(a);
        }
        cmd.spawn().context("spawning wt.exe split-pane")?;
        Ok(None)
    }

    fn focus_pane(&self, _pane_id: &str) -> Result<()> {
        bail!("Windows Terminal does not expose pane focus IPC")
    }

    fn kill_pane(&self, _pane_id: &str) -> Result<()> {
        bail!("Windows Terminal does not expose pane kill IPC")
    }
}
