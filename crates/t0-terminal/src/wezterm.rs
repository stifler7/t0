use crate::{
    Capabilities, PaneInfo, PaneKind, SplitDirection, TerminalBackend, classify_title,
    text_looks_like_idle_prompt,
};
use anyhow::{Context, Result, bail};
use serde::Deserialize;
use std::path::{Path, PathBuf};
use std::process::Command;

pub struct WezTermBackend {
    exe: Option<PathBuf>,
    self_pane: Option<String>,
}

#[derive(Debug, Deserialize)]
struct WezPaneJson {
    pane_id: u64,
    tab_id: u64,
    window_id: u64,
    #[serde(default)]
    title: String,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    is_active: bool,
    #[serde(default)]
    size: Option<WezSizeJson>,
}

#[derive(Debug, Deserialize)]
struct WezSizeJson {
    #[serde(default)]
    cols: u32,
    #[serde(default)]
    rows: u32,
}

pub fn find_wezterm_exe() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("WEZTERM_EXECUTABLE") {
        let pb = PathBuf::from(p);
        let is_gui = pb
            .file_stem()
            .map(|s| s.to_string_lossy().eq_ignore_ascii_case("wezterm-gui"))
            .unwrap_or(false);
        if is_gui {
            let cli_name = if cfg!(windows) { "wezterm.exe" } else { "wezterm" };
            if let Some(dir) = pb.parent() {
                let sibling = dir.join(cli_name);
                if sibling.exists() {
                    return Some(sibling);
                }
            }
        } else if pb.exists() {
            return Some(pb);
        }
    }
    #[cfg(windows)]
    {
        if let Ok(out) = Command::new("where.exe").arg("wezterm").output() {
            if out.status.success() {
                if let Some(first) = String::from_utf8_lossy(&out.stdout).lines().next() {
                    let pb = PathBuf::from(first.trim());
                    if pb.exists() {
                        return Some(pb);
                    }
                }
            }
        }
        let fallback = PathBuf::from(r"C:\Program Files\WezTerm\wezterm.exe");
        if fallback.exists() {
            return Some(fallback);
        }
    }
    #[cfg(not(windows))]
    {
        if let Ok(out) = Command::new("which").arg("wezterm").output() {
            if out.status.success() {
                if let Some(first) = String::from_utf8_lossy(&out.stdout).lines().next() {
                    let pb = PathBuf::from(first.trim());
                    if pb.exists() {
                        return Some(pb);
                    }
                }
            }
        }
    }
    None
}

impl WezTermBackend {
    pub fn new() -> Self {
        Self {
            exe: find_wezterm_exe(),
            self_pane: std::env::var("WEZTERM_PANE").ok(),
        }
    }

    fn run_cli(&self, args: &[String]) -> Result<String> {
        let exe = self
            .exe
            .as_ref()
            .context("wezterm executable not found on PATH")?;
        let mut cmd = Command::new(exe);
        cmd.arg("cli").arg("--no-auto-start");
        for a in args {
            cmd.arg(a);
        }
        let out = cmd.output().context("invoking wezterm cli")?;
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr);
            bail!("wezterm cli failed: {}", err.trim());
        }
        Ok(String::from_utf8_lossy(&out.stdout).to_string())
    }
}

impl Default for WezTermBackend {
    fn default() -> Self {
        Self::new()
    }
}

fn clean_cwd_uri(raw: Option<String>) -> Option<String> {
    let s = raw?;
    let stripped = s.strip_prefix("file://").unwrap_or(&s);
    // Strip hostname before leading slash (e.g. file://HOST/C:/... -> /C:/...)
    let path_part = if let Some(idx) = stripped.find('/') {
        &stripped[idx..]
    } else {
        stripped
    };
    #[cfg(windows)]
    {
        let b = path_part.as_bytes();
        if b.len() >= 3 && b[0] == b'/' && b[2] == b':' {
            return Some(path_part[1..].to_string());
        }
    }
    Some(path_part.to_string())
}

impl TerminalBackend for WezTermBackend {
    fn name(&self) -> &'static str {
        "wezterm"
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
        let raw = self.run_cli(&["list".into(), "--format".into(), "json".into()])?;
        let items: Vec<WezPaneJson> =
            serde_json::from_str(&raw).context("parsing wezterm cli list json")?;
        let mut panes = Vec::with_capacity(items.len());
        for p in items {
            let pid = p.pane_id.to_string();
            let is_self = self.self_pane.as_deref() == Some(pid.as_str());
            let mut kind = classify_title(&p.title, is_self);
            if kind == PaneKind::BusyShell {
                if let Ok(txt) = self.get_text(&pid, None, false) {
                    if text_looks_like_idle_prompt(&txt) {
                        kind = PaneKind::IdleShell;
                    }
                }
            }
            panes.push(PaneInfo {
                pane_id: pid,
                tab_id: p.tab_id.to_string(),
                window_id: p.window_id.to_string(),
                title: p.title,
                cwd: clean_cwd_uri(p.cwd),
                cols: p.size.as_ref().map(|s| s.cols).unwrap_or(80),
                rows: p.size.as_ref().map(|s| s.rows).unwrap_or(24),
                is_active: p.is_active,
                kind,
            });
        }
        Ok(panes)
    }

    fn get_text(&self, pane_id: &str, start_line: Option<i32>, escapes: bool) -> Result<String> {
        let mut args = vec!["get-text".into(), "--pane-id".into(), pane_id.into()];
        if let Some(s) = start_line {
            args.push("--start-line".into());
            args.push(s.to_string());
        }
        if escapes {
            args.push("--escapes".into());
        }
        self.run_cli(&args)
    }

    fn send_text(&self, pane_id: &str, text: &str) -> Result<()> {
        let args = vec![
            "send-text".into(),
            "--pane-id".into(),
            pane_id.into(),
            "--no-paste".into(),
            text.into(),
        ];
        self.run_cli(&args)?;
        Ok(())
    }

    fn spawn_tab(&self, cwd: &Path, args: &[String]) -> Result<Option<String>> {
        let mut cli = vec![
            "spawn".into(),
            "--cwd".into(),
            cwd.to_string_lossy().into_owned(),
            "--".into(),
        ];
        cli.extend(args.iter().cloned());
        let out = self.run_cli(&cli)?;
        let id = out.trim().to_string();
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
        let mut cli = vec![
            "split-pane".into(),
            "--cwd".into(),
            cwd.to_string_lossy().into_owned(),
        ];
        if let Some(pid) = target_pane {
            cli.push("--pane-id".into());
            cli.push(pid.into());
        }
        cli.push(match dir {
            SplitDirection::Right => "--right".into(),
            SplitDirection::Bottom => "--bottom".into(),
            SplitDirection::Left => "--left".into(),
            SplitDirection::Top => "--top".into(),
        });
        cli.push("--percent".into());
        cli.push(percent.to_string());
        cli.push("--".into());
        cli.extend(args.iter().cloned());
        let out = self.run_cli(&cli)?;
        let id = out.trim().to_string();
        Ok(if id.is_empty() { None } else { Some(id) })
    }

    fn focus_pane(&self, pane_id: &str) -> Result<()> {
        self.run_cli(&["activate-pane".into(), "--pane-id".into(), pane_id.into()])?;
        Ok(())
    }

    fn kill_pane(&self, pane_id: &str) -> Result<()> {
        self.run_cli(&["kill-pane".into(), "--pane-id".into(), pane_id.into()])?;
        Ok(())
    }
}
