pub mod generic;
pub mod kitty;
pub mod launch;
pub mod tmux;
pub mod wezterm;
pub mod wt;

use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Capabilities {
    pub can_list: bool,
    pub can_spawn: bool,
    pub can_read: bool,
    pub can_send: bool,
    pub can_focus: bool,
    pub can_kill: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SplitDirection {
    Right,
    Bottom,
    Left,
    Top,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PaneKind {
    Sidebar,
    Agent(String),
    Tool(String),
    IdleShell,
    BusyShell,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PaneInfo {
    pub pane_id: String,
    pub tab_id: String,
    pub window_id: String,
    pub title: String,
    pub cwd: Option<String>,
    pub cols: u32,
    pub rows: u32,
    pub is_active: bool,
    pub kind: PaneKind,
}

pub trait TerminalBackend: Send + Sync {
    fn name(&self) -> &'static str;
    fn capabilities(&self) -> Capabilities;
    fn self_pane_id(&self) -> Option<String>;
    fn list_panes(&self) -> Result<Vec<PaneInfo>>;
    fn get_text(&self, pane_id: &str, start_line: Option<i32>, escapes: bool) -> Result<String>;
    fn send_text(&self, pane_id: &str, text: &str) -> Result<()>;
    fn spawn_tab(&self, cwd: &Path, args: &[String]) -> Result<Option<String>>;
    fn split_pane(
        &self,
        target_pane: Option<&str>,
        dir: SplitDirection,
        percent: u8,
        cwd: &Path,
        args: &[String],
    ) -> Result<Option<String>>;
    fn focus_pane(&self, pane_id: &str) -> Result<()>;
    fn kill_pane(&self, pane_id: &str) -> Result<()>;
}

pub fn detect_backend(preference: &str) -> Box<dyn TerminalBackend> {
    match preference.to_ascii_lowercase().as_str() {
        "wezterm" => return Box::new(wezterm::WezTermBackend::new()),
        "kitty" => return Box::new(kitty::KittyBackend::new()),
        "tmux" => return Box::new(tmux::TmuxBackend::new()),
        "wt" | "windows-terminal" => return Box::new(wt::WtBackend::new()),
        "generic" => return Box::new(generic::GenericBackend),
        _ => {}
    }

    if std::env::var("WEZTERM_PANE").is_ok() {
        return Box::new(wezterm::WezTermBackend::new());
    }
    if std::env::var("KITTY_WINDOW_ID").is_ok() {
        return Box::new(kitty::KittyBackend::new());
    }
    if std::env::var("TMUX").is_ok() {
        return Box::new(tmux::TmuxBackend::new());
    }
    if std::env::var("WT_SESSION").is_ok() {
        return Box::new(wt::WtBackend::new());
    }

    // Outside an active terminal env var (e.g. `t0 panes` from another shell),
    // prefer WezTerm if installed, otherwise Generic.
    if wezterm::find_wezterm_exe().is_some() {
        Box::new(wezterm::WezTermBackend::new())
    } else {
        Box::new(generic::GenericBackend)
    }
}

pub fn classify_title(title: &str, is_self: bool) -> PaneKind {
    if is_self {
        return PaneKind::Sidebar;
    }
    let lower = title.to_ascii_lowercase();
    for agent in [
        "codex",
        "claude",
        "agy",
        "antigravity",
        "gemini",
        "opencode",
    ] {
        if lower.contains(agent) {
            return PaneKind::Agent(agent.to_string());
        }
    }
    for tool in [
        "lazygit", "nvim", "vim", "btop", "htop", "fzf", "python", "node", "cargo",
    ] {
        if lower.contains(tool) {
            return PaneKind::Tool(tool.to_string());
        }
    }
    if lower.contains("pwsh")
        || lower.contains("powershell")
        || lower.contains("bash")
        || lower.contains("zsh")
        || lower.contains("fish")
        || lower.contains("cmd")
        || lower.is_empty()
    {
        return PaneKind::BusyShell;
    }
    PaneKind::BusyShell
}

pub fn text_looks_like_idle_prompt(text: &str) -> bool {
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim_end)
        .filter(|l| !l.trim().is_empty())
        .collect();
    // Empty output is indeterminate: fall back to split rather than typing into an active program.
    let Some(last) = lines.last() else {
        return false;
    };
    let trimmed = last.trim();
    if trimmed.ends_with('?') {
        return false;
    }
    trimmed.ends_with('❯')
        || (trimmed.starts_with("PS ") && trimmed.ends_with('>'))
        || trimmed == "$"
        || trimmed.ends_with(" $")
        || (trimmed.contains(':') && trimmed.ends_with('$'))
        || trimmed == "%"
        || trimmed.ends_with(" %")
}

pub fn classify_screen_text(text: &str) -> Option<PaneKind> {
    let non_empty: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    let start = non_empty.len().saturating_sub(25);
    let tail_lower = non_empty[start..].join("\n").to_ascii_lowercase();

    if tail_lower.contains("openai codex")
        || tail_lower.contains("codex-cli")
        || tail_lower.contains("codex v0.")
        || tail_lower.contains("% context left")
        || (tail_lower.contains("/model") && tail_lower.contains("codex"))
    {
        return Some(PaneKind::Agent("codex".into()));
    }

    if tail_lower.contains("claude code")
        || tail_lower.contains("shift+tab to cycle")
        || tail_lower.contains("bypass permissions")
        || tail_lower.contains("auto-accept edits")
    {
        return Some(PaneKind::Agent("claude".into()));
    }

    if tail_lower.contains("antigravity")
        || tail_lower.contains("gemini neon")
        || tail_lower.contains("gemini hydrogen")
        || tail_lower.contains("gemini helium")
        || tail_lower.contains("/artifact to review")
        || (tail_lower.contains("ctx ")
            && tail_lower.contains('%')
            && (tail_lower.contains("auto")
                || tail_lower.contains("high")
                || tail_lower.contains("medium")
                || tail_lower.contains("low")))
    {
        return Some(PaneKind::Agent("agy".into()));
    }

    if text_looks_like_idle_prompt(text) {
        return Some(PaneKind::IdleShell);
    }

    None
}

#[cfg(test)]
mod tests {
    use super::{PaneKind, classify_screen_text, text_looks_like_idle_prompt};

    #[test]
    fn test_idle_prompt_rejects_empty_and_question_lines() {
        assert!(!text_looks_like_idle_prompt(""));
        assert!(!text_looks_like_idle_prompt("   \n\n"));
        assert!(!text_looks_like_idle_prompt("PS D:\\repo>\nApply patch?"));
        assert!(text_looks_like_idle_prompt("PS D:\\repo>"));
        assert!(text_looks_like_idle_prompt("user@host:~$"));
        assert!(text_looks_like_idle_prompt("❯"));
    }

    #[test]
    fn test_classify_screen_text_agents_idle_and_busy() {
        assert_eq!(
            classify_screen_text("Welcome to Claude Code\n❯ \n  shift+tab to cycle"),
            Some(PaneKind::Agent("claude".into()))
        );
        assert_eq!(classify_screen_text("Working...\nesc to interrupt"), None);
        assert_eq!(
            classify_screen_text(
                "OpenAI Codex v0.1.0\nWorking...\nesc to interrupt\n92% context left"
            ),
            Some(PaneKind::Agent("codex".into()))
        );
        assert_eq!(
            classify_screen_text("OpenAI Codex v0.1.0\n92% context left\n❯"),
            Some(PaneKind::Agent("codex".into()))
        );
        assert_eq!(
            classify_screen_text("codex session\nType /model to switch"),
            Some(PaneKind::Agent("codex".into()))
        );
        assert_eq!(
            classify_screen_text("Antigravity CLI\nCtx 42% High"),
            Some(PaneKind::Agent("agy".into()))
        );
        assert_eq!(
            classify_screen_text("Gemini Neon\n/artifact to review"),
            Some(PaneKind::Agent("agy".into()))
        );
        assert_eq!(
            classify_screen_text("Ctx 15% Medium\n> "),
            Some(PaneKind::Agent("agy".into()))
        );
        assert_eq!(
            classify_screen_text("git status\nnothing to commit\nPS D:\\repo>"),
            Some(PaneKind::IdleShell)
        );
        assert_eq!(
            classify_screen_text("Compiling t0-terminal v0.2.0\n   Building [===>  ] 4/9"),
            None
        );
    }
}
