pub mod actions;
pub mod projects;
mod render;

use anyhow::Result;
use crossterm::{
    event::{self, Event, KeyCode, KeyEventKind, KeyModifiers},
    execute,
    terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode},
};
use projects::ProjectEntry;
use ratatui::{Frame, Terminal, backend::CrosstermBackend, style::Color, widgets::ListState};
use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use t0_core::{AccessMode, LaunchMode, T0Config, expand_tilde, git_branch, tailscale_ip};
use t0_store::{
    BotRunRecord, DecisionGateRecord, DispatchRecord, MessageRecord, PaneStateRecord, QuotaReading,
    RunRecord, Store, TaskRecord, UsageDailyRecord,
};
use t0_terminal::{
    PaneInfo, PaneKind, TerminalBackend,
    launch::{
        ForceLayout, LaunchOptions, build_profile_shell_command_with_options,
        build_profile_spawn_args_with_options, launch_in_work_area, work_panes_in_current_tab,
    },
};

// Obsidian carbon, phosphor mint, and coral palette.
const BG: Color = Color::Rgb(9, 11, 10);
const SURFACE: Color = Color::Rgb(18, 22, 20);
const BORDER: Color = Color::Rgb(37, 41, 39);
const FG: Color = Color::Rgb(255, 255, 255);
const FG_SEC: Color = Color::Rgb(139, 149, 144);
const FG_DIM: Color = Color::Rgb(119, 130, 124);
const SEL_BG: Color = Color::Rgb(25, 42, 32);
const MINT: Color = Color::Rgb(74, 222, 128);
const CORAL: Color = Color::Rgb(248, 113, 113);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActiveTab {
    Launch,
    Panes,
    Usage,
    Orch,
    Bots,
    Cli,
}

impl ActiveTab {
    fn next_for(self, wide: bool) -> Self {
        if wide {
            match self {
                Self::Launch => Self::Panes,
                Self::Panes => Self::Orch,
                Self::Orch => Self::Bots,
                Self::Bots => Self::Usage,
                Self::Usage => Self::Cli,
                Self::Cli => Self::Panes,
            }
        } else {
            match self {
                Self::Launch => Self::Panes,
                Self::Panes => Self::Usage,
                Self::Usage => Self::Orch,
                Self::Orch => Self::Bots,
                Self::Bots | Self::Cli => Self::Launch,
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct DiscoveredBot {
    name: String,
    profile: String,
    schedule: Option<String>,
    enabled: bool,
}

fn is_safe_bot_folder_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name.as_bytes()[0].is_ascii_alphanumeric()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn unquote_toml_scalar(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.len() >= 2
        && ((trimmed.starts_with('"') && trimmed.ends_with('"'))
            || (trimmed.starts_with('\'') && trimmed.ends_with('\'')))
    {
        return trimmed[1..trimmed.len() - 1].to_string();
    }
    trimmed.to_string()
}

fn strip_toml_comment(line: &str) -> &str {
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    for (idx, ch) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if in_double && ch == '\\' {
            escaped = true;
            continue;
        }
        if ch == '"' && !in_single {
            in_double = !in_double;
        } else if ch == '\'' && !in_double {
            in_single = !in_single;
        } else if ch == '#' && !in_single && !in_double {
            return &line[..idx];
        }
    }
    line
}

fn parse_bot_toml_summary(folder_name: &str, raw: &str) -> DiscoveredBot {
    let mut bot = DiscoveredBot {
        name: folder_name.to_string(),
        profile: "-".to_string(),
        schedule: None,
        enabled: true,
    };
    for line in raw.lines() {
        let clean = strip_toml_comment(line).trim();
        if clean.is_empty() || clean.starts_with('[') {
            continue;
        }
        let Some((k, v)) = clean.split_once('=') else {
            continue;
        };
        let key = k.trim();
        let val = v.trim();
        match key {
            "name" => {
                let parsed = unquote_toml_scalar(val);
                if !parsed.is_empty() {
                    bot.name = parsed;
                }
            }
            "profile" => {
                let parsed = unquote_toml_scalar(val);
                if !parsed.is_empty() {
                    bot.profile = parsed;
                }
            }
            "schedule" => {
                let parsed = unquote_toml_scalar(val);
                if !parsed.is_empty() {
                    bot.schedule = Some(parsed);
                }
            }
            "enabled" => {
                if val.eq_ignore_ascii_case("false") {
                    bot.enabled = false;
                } else if val.eq_ignore_ascii_case("true") {
                    bot.enabled = true;
                }
            }
            _ => {}
        }
    }
    bot
}

fn discover_bots_lightweight(bots_dir: &Path) -> Vec<DiscoveredBot> {
    if bots_dir.as_os_str().is_empty() || !bots_dir.is_dir() {
        return Vec::new();
    }
    let Ok(canonical_root) = std::fs::canonicalize(bots_dir) else {
        return Vec::new();
    };
    let Ok(entries) = std::fs::read_dir(&canonical_root) else {
        return Vec::new();
    };

    let mut bots = Vec::new();
    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if !ft.is_dir() {
            continue;
        }
        let folder = entry.file_name().to_string_lossy().to_string();
        if !is_safe_bot_folder_name(&folder) {
            continue;
        }
        let Ok(dir_path) = std::fs::canonicalize(entry.path()) else {
            continue;
        };
        if !dir_path.starts_with(&canonical_root) {
            continue;
        }
        let config_path = dir_path.join("bot.toml");
        if !config_path.is_file() {
            continue;
        }
        let Ok(raw) = std::fs::read_to_string(&config_path) else {
            continue;
        };
        bots.push(parse_bot_toml_summary(&folder, &raw));
    }
    bots.sort_by(|a, b| a.name.cmp(&b.name));
    bots
}

enum InputOverlay {
    None,
    ChangeDir {
        buf: String,
    },
    Onboarding {
        page: usize,
    },
    ProjectPicker {
        selected: usize,
    },
    SendPrompt {
        pane_id: Option<String>,
        run_id: Option<String>,
        reply_to: Option<i64>,
        buf: String,
    },
    GateConfirm {
        gate_id: String,
        run_id: String,
        question: String,
        options: Vec<String>,
        selected: usize,
    },
    FanoutConfirm {
        run_id: String,
        profile_name: String,
        repo_root: PathBuf,
        access_mode: AccessMode,
        max_workers: usize,
    },
    CommandPalette {
        buf: String,
    },
    DiffViewer {
        title: String,
        content: String,
        scroll: u16,
    },
}

pub fn onboarded_marker_path() -> PathBuf {
    expand_tilde("~/.t0/.onboarded")
}

pub fn should_show_first_run_onboarding() -> bool {
    !onboarded_marker_path().exists()
}

pub(crate) fn cwd_project_leaf(cwd: Option<&str>) -> String {
    let raw = cwd.unwrap_or("").trim();
    if raw.is_empty() || raw == "~" {
        return "~".to_string();
    }
    let trimmed = raw.trim_end_matches(['/', '\\']);
    if trimmed.is_empty() {
        return "~".to_string();
    }
    match trimmed.rsplit(['/', '\\']).next() {
        Some(leaf) if !leaf.is_empty() && !leaf.ends_with(':') => leaf.to_string(),
        _ => "~".to_string(),
    }
}

pub(crate) fn quota_bar(used_percent: f64) -> String {
    let clamped = used_percent.clamp(0.0, 100.0);
    let filled = ((clamped / 10.0).round() as usize).min(10);
    let empty = 10usize.saturating_sub(filled);
    format!("{}{}", "█".repeat(filled), "░".repeat(empty))
}

fn line_ending() -> &'static str {
    #[cfg(windows)]
    {
        "\r"
    }
    #[cfg(not(windows))]
    {
        "\n"
    }
}

fn paths_match(a: &Path, b: &Path) -> bool {
    let ca = std::fs::canonicalize(a).unwrap_or_else(|_| a.to_path_buf());
    let cb = std::fs::canonicalize(b).unwrap_or_else(|_| b.to_path_buf());
    #[cfg(windows)]
    {
        ca.to_string_lossy()
            .eq_ignore_ascii_case(&cb.to_string_lossy())
    }
    #[cfg(not(windows))]
    {
        ca == cb
    }
}

pub struct App {
    cfg: T0Config,
    config_path: Option<PathBuf>,
    backend: Box<dyn TerminalBackend>,
    store: Option<Store>,
    work_dir: PathBuf,
    work_dir_changed: bool,
    branch: Option<String>,
    ts_ip: Option<String>,
    mode: LaunchMode,
    access_mode: AccessMode,
    tab: ActiveTab,
    force_sidebar: bool,
    last_wide: bool,
    projects: Vec<ProjectEntry>,
    all_panes: Vec<PaneInfo>,
    pane_states: HashMap<String, PaneStateRecord>,
    usage_daily: Vec<UsageDailyRecord>,
    quotas: Vec<QuotaReading>,
    runs: Vec<RunRecord>,
    tasks: Vec<TaskRecord>,
    dispatches: Vec<DispatchRecord>,
    messages: Vec<MessageRecord>,
    gates: Vec<DecisionGateRecord>,
    bots_dir: PathBuf,
    bots: Vec<DiscoveredBot>,
    bot_runs: Vec<BotRunRecord>,
    pane_state: ListState,
    selected_pane_id: Option<String>,
    selection_cleared: bool,
    preview_chat: bool,
    preview_text: String,
    preview_chat_lines: Vec<String>,
    cli_last_cmd: String,
    cli_output: String,
    cli_ok: Option<bool>,
    cli_scroll: u16,
    selected_bot_idx: usize,
    filter_project_only: bool,
    status_msg: String,
    overlay: InputOverlay,
    onboarded_path: Option<PathBuf>,
    last_refresh: Instant,
}

impl App {
    pub fn new(cfg: T0Config, backend: Box<dyn TerminalBackend>, work_dir: PathBuf) -> Self {
        let show_onboarding = if cfg!(test) {
            false
        } else {
            should_show_first_run_onboarding()
        };
        let onboarded_path = if cfg!(test) {
            None
        } else {
            Some(onboarded_marker_path())
        };
        Self::new_with_onboarding(cfg, backend, work_dir, show_onboarding, onboarded_path)
    }

    pub fn new_with_onboarding(
        cfg: T0Config,
        backend: Box<dyn TerminalBackend>,
        work_dir: PathBuf,
        show_onboarding: bool,
        onboarded_path: Option<PathBuf>,
    ) -> Self {
        let mode = cfg.general.default_mode;
        let access_mode = cfg.general.default_access_mode;
        let branch = git_branch(&work_dir);
        let ts_ip = tailscale_ip();
        let db_path = expand_tilde(&cfg.general.db_path);
        let store = if db_path.exists() {
            Store::open(&db_path).ok()
        } else {
            None
        };
        let bots_dir = if cfg!(test) {
            PathBuf::new()
        } else {
            expand_tilde("~/.t0/bots")
        };
        let overlay = if show_onboarding {
            InputOverlay::Onboarding { page: 0 }
        } else {
            InputOverlay::None
        };
        let mut app = Self {
            cfg,
            config_path: None,
            backend,
            store,
            work_dir,
            work_dir_changed: false,
            branch,
            ts_ip,
            mode,
            access_mode,
            tab: ActiveTab::Launch,
            force_sidebar: false,
            last_wide: false,
            projects: Vec::new(),
            all_panes: Vec::new(),
            pane_states: HashMap::new(),
            usage_daily: Vec::new(),
            quotas: Vec::new(),
            runs: Vec::new(),
            tasks: Vec::new(),
            dispatches: Vec::new(),
            messages: Vec::new(),
            gates: Vec::new(),
            bots_dir,
            bots: Vec::new(),
            bot_runs: Vec::new(),
            pane_state: ListState::default(),
            selected_pane_id: None,
            selection_cleared: false,
            preview_chat: false,
            preview_text: String::new(),
            preview_chat_lines: Vec::new(),
            cli_last_cmd: String::new(),
            cli_output: String::new(),
            cli_ok: None,
            cli_scroll: 0,
            selected_bot_idx: 0,
            filter_project_only: false,
            status_msg: String::new(),
            overlay,
            onboarded_path,
            last_refresh: Instant::now() - Duration::from_secs(10),
        };
        app.refresh(false);
        app
    }

    fn dismiss_onboarding(&mut self) {
        self.overlay = InputOverlay::None;
        if let Some(ref marker) = self.onboarded_path {
            if let Some(parent) = marker.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let _ = std::fs::write(marker, "onboarded\n");
        }
    }

    fn refresh(&mut self, update_env: bool) {
        if self.backend.capabilities().can_list
            && let Ok(panes) = self.backend.list_panes()
        {
            self.all_panes = panes;
        }
        if let Some(ref store) = self.store {
            if let Ok(states) = store.list_pane_states() {
                self.pane_states = states.into_iter().map(|s| (s.pane_id.clone(), s)).collect();
            }
            if let Ok(daily) = store.list_usage_daily(14) {
                self.usage_daily = daily;
            }
            if let Ok(q) = store.latest_quotas() {
                self.quotas = q;
            }
            if let Ok(runs) = store.list_runs() {
                let mut all_tasks = Vec::new();
                let mut all_dispatches = Vec::new();
                let mut all_messages = Vec::new();
                let mut all_gates = Vec::new();
                for r in &runs {
                    if let Ok(mut t) = store.list_tasks(&r.id) {
                        all_tasks.append(&mut t);
                    }
                    if let Ok(mut d) = store.list_dispatches(&r.id) {
                        all_dispatches.append(&mut d);
                    }
                    if let Ok(mut m) = store.list_messages(&r.id, false) {
                        all_messages.append(&mut m);
                    }
                    if let Ok(mut g) = store.list_gates(&r.id) {
                        all_gates.append(&mut g);
                    }
                }
                self.runs = runs;
                self.tasks = all_tasks;
                self.dispatches = all_dispatches;
                self.messages = all_messages;
                self.gates = all_gates;
            }
            if let Ok(bot_runs) = store.list_bot_runs(None, 10) {
                self.bot_runs = bot_runs;
            }
        }
        if !self.bots_dir.as_os_str().is_empty() {
            self.bots = discover_bots_lightweight(&self.bots_dir);
        }
        if self.bots.is_empty() {
            self.selected_bot_idx = 0;
        } else if self.selected_bot_idx >= self.bots.len() {
            self.selected_bot_idx = self.bots.len() - 1;
        }
        if update_env {
            self.branch = git_branch(&self.work_dir);
            self.ts_ip = tailscale_ip();
        }
        let work = self.work_panes();
        self.projects = projects::build_project_list(&self.cfg, &self.work_dir, &work);
        self.sync_pane_selection();
        self.refresh_preview();
        self.last_refresh = Instant::now();
    }

    fn refresh_preview(&mut self) {
        let Some(pane) = self.selected_work_pane() else {
            self.preview_text.clear();
            self.preview_chat_lines.clear();
            return;
        };
        if self.preview_chat {
            self.preview_chat_lines =
                actions::load_pane_chat(self.store.as_ref(), &self.cfg, &pane.pane_id);
        } else if self.backend.capabilities().can_read {
            self.preview_text = self
                .backend
                .get_text(&pane.pane_id, Some(-80), false)
                .unwrap_or_default();
        } else {
            self.preview_text.clear();
        }
    }

    fn sync_pane_selection(&mut self) {
        let work = self.visible_work_panes();
        if work.is_empty() {
            self.pane_state.select(None);
            self.selected_pane_id = None;
            return;
        }
        if let Some(ref target_id) = self.selected_pane_id {
            if let Some(idx) = work.iter().position(|p| &p.pane_id == target_id) {
                self.pane_state.select(Some(idx));
            } else {
                // Selected pane disappeared — clear selection instead of silently jumping to another pane.
                self.selected_pane_id = None;
                self.pane_state.select(None);
                self.selection_cleared = true;
            }
            return;
        }
        if self.selection_cleared {
            return;
        }
        self.pane_state.select(Some(0));
        self.selected_pane_id = Some(work[0].pane_id.clone());
    }

    fn selected_work_pane(&self) -> Option<PaneInfo> {
        let work = self.visible_work_panes();
        if let Some(ref target_id) = self.selected_pane_id {
            return work.into_iter().find(|p| &p.pane_id == target_id);
        }
        self.pane_state
            .selected()
            .and_then(|i| work.get(i).cloned())
    }

    pub(crate) fn work_panes(&self) -> Vec<PaneInfo> {
        work_panes_in_current_tab(self.backend.as_ref(), &self.all_panes)
    }

    pub(crate) fn sorted_work_panes(&self) -> Vec<PaneInfo> {
        let mut panes = self.work_panes();
        panes.sort_by(|a, b| {
            let la = cwd_project_leaf(a.cwd.as_deref()).to_ascii_lowercase();
            let lb = cwd_project_leaf(b.cwd.as_deref()).to_ascii_lowercase();
            la.cmp(&lb).then_with(|| a.pane_id.cmp(&b.pane_id))
        });
        panes
    }

    pub(crate) fn visible_work_panes(&self) -> Vec<PaneInfo> {
        let panes = self.sorted_work_panes();
        if !self.filter_project_only {
            return panes;
        }
        panes
            .into_iter()
            .filter(|p| {
                p.cwd
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|raw| paths_match(&expand_tilde(raw), &self.work_dir))
                    .unwrap_or(false)
            })
            .collect()
    }

    fn default_shell_spawn(&self) -> Vec<String> {
        if let Some(first) = self.cfg.shells.first() {
            return first.spawn_args.clone();
        }
        #[cfg(windows)]
        {
            vec!["pwsh.exe".into(), "-NoLogo".into()]
        }
        #[cfg(not(windows))]
        {
            vec![std::env::var("SHELL").unwrap_or_else(|_| "/bin/bash".into())]
        }
    }

    pub(crate) fn dir_leaf(&self) -> String {
        self.work_dir
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| self.work_dir.to_string_lossy().to_string())
    }

    fn current_project_index(&self) -> usize {
        self.projects
            .iter()
            .position(|p| paths_match(&p.path, &self.work_dir))
            .unwrap_or(0)
    }

    fn active_run_id(&self) -> Option<String> {
        self.runs
            .iter()
            .find(|r| r.status == "active")
            .or_else(|| self.runs.first())
            .map(|r| r.id.clone())
    }

    fn approval_seq(&self, pane: &PaneInfo, allow: bool) -> &'static str {
        let is_claude = self
            .pane_states
            .get(&pane.pane_id)
            .and_then(|st| st.provider.as_deref())
            .is_some_and(|p| p.eq_ignore_ascii_case("claude"))
            || matches!(pane.kind, PaneKind::Agent(ref a) if a.eq_ignore_ascii_case("claude"));
        if is_claude {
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

    fn handle_pane_approval(&mut self, allow: bool) {
        let Some(sel) = self.selected_work_pane() else {
            self.status_msg = "No pane selected".into();
            return;
        };
        if matches!(sel.kind, PaneKind::IdleShell | PaneKind::Sidebar) {
            self.status_msg = format!("No pending approval on pane #{}", sel.pane_id);
            return;
        }
        if let Some(st) = self.pane_states.get(&sel.pane_id)
            && st.state != "waiting_approval"
        {
            self.status_msg = format!("No pending approval on pane #{}", sel.pane_id);
            return;
        }
        let seq = self.approval_seq(&sel, allow);
        match self.backend.send_text(&sel.pane_id, seq) {
            Ok(()) => {
                if let Some(ref store) = self.store {
                    let next_state = if allow { "working" } else { "idle" };
                    let _ = store.upsert_pane_state(
                        &sel.pane_id,
                        None,
                        None,
                        None,
                        next_state,
                        None,
                        None,
                    );
                }
                self.status_msg = if allow {
                    format!("Approved #{}", sel.pane_id)
                } else {
                    format!("Denied #{}", sel.pane_id)
                };
                self.refresh(false);
            }
            Err(e) => {
                let verb = if allow { "Approve" } else { "Deny" };
                self.status_msg = format!("{verb} err: {e}");
            }
        }
    }

    fn execute_palette_input(&mut self, raw: &str) {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return;
        }
        let result = if let Some(rest) = trimmed.strip_prefix('!') {
            let shell_cmd = rest.trim();
            self.cli_last_cmd = format!("!{shell_cmd}");
            actions::run_shell_command(shell_cmd, &self.work_dir)
        } else {
            let stripped = trimmed
                .strip_prefix("t0 ")
                .or_else(|| trimmed.strip_prefix("t0\t"))
                .unwrap_or(trimmed);
            self.cli_last_cmd = format!("t0 {stripped}");
            match actions::split_argv(stripped) {
                Ok(args) => {
                    actions::run_t0_subcommand(&args, &self.work_dir, self.config_path.as_deref())
                }
                Err(e) => Err(e),
            }
        };

        self.cli_scroll = 0;
        self.tab = ActiveTab::Cli;
        match result {
            Ok((ok, out)) => {
                self.cli_ok = Some(ok);
                self.cli_output = if out.trim().is_empty() {
                    "(no output)".to_string()
                } else {
                    out
                };
                self.status_msg = if ok {
                    format!("OK: {}", self.cli_last_cmd)
                } else {
                    format!("ERR: {}", self.cli_last_cmd)
                };
                self.refresh(true);
            }
            Err(e) => {
                self.cli_ok = Some(false);
                self.cli_output = format!("Error: {e}");
                self.status_msg = format!("Err: {e}");
            }
        }
    }

    fn handle_key(&mut self, code: KeyCode, mods: KeyModifiers) -> bool {
        if mods.contains(KeyModifiers::CONTROL) && code == KeyCode::Char('c') {
            return true;
        }

        if let InputOverlay::Onboarding { ref mut page } = self.overlay {
            match code {
                KeyCode::Esc | KeyCode::Enter | KeyCode::Char('?') => {
                    self.dismiss_onboarding();
                }
                KeyCode::Right | KeyCode::Char('l') | KeyCode::Char('n') | KeyCode::Char(' ') => {
                    *page = (*page + 1).min(4);
                }
                KeyCode::Left | KeyCode::Char('h') | KeyCode::Char('p') => {
                    *page = page.saturating_sub(1);
                }
                KeyCode::Char(c @ '1'..='5') => {
                    *page = (c as usize) - ('1' as usize);
                }
                _ => {}
            }
            return false;
        }

        if let InputOverlay::ChangeDir { ref mut buf } = self.overlay {
            match code {
                KeyCode::Esc => {
                    self.overlay = InputOverlay::None;
                    self.status_msg = "Cancelled".into();
                }
                KeyCode::Enter => {
                    let raw = buf.trim().to_string();
                    self.overlay = InputOverlay::None;
                    if !raw.is_empty() {
                        let resolved = expand_tilde(&raw);
                        if resolved.is_dir() {
                            self.work_dir = resolved.canonicalize().unwrap_or(resolved);
                            self.work_dir_changed = true;
                            self.branch = git_branch(&self.work_dir);
                            let mut save_err = None;
                            if let Some(ref cfg_path) = self.config_path
                                && let Err(e) = projects::save_project_to_config(
                                    &mut self.cfg,
                                    cfg_path,
                                    &self.work_dir,
                                )
                            {
                                save_err = Some(e);
                            }
                            self.refresh(true);
                            self.status_msg = match save_err {
                                Some(e) => format!(
                                    "Err saving project (dir switched to {}): {e}",
                                    self.dir_leaf()
                                ),
                                None => format!("Dir: {}", self.dir_leaf()),
                            };
                        } else {
                            self.status_msg = "Path not found".into();
                        }
                    }
                }
                KeyCode::Backspace => {
                    buf.pop();
                }
                KeyCode::Char(c) if !c.is_control() => {
                    buf.push(c);
                }
                _ => {}
            }
            return false;
        }

        if let InputOverlay::ProjectPicker { ref mut selected } = self.overlay {
            let len = self.projects.len();
            match code {
                KeyCode::Esc => {
                    self.overlay = InputOverlay::None;
                    self.status_msg = "Cancelled".into();
                }
                KeyCode::Down | KeyCode::Char('j') if len > 0 => {
                    *selected = (*selected + 1) % len;
                }
                KeyCode::Up | KeyCode::Char('k') if len > 0 => {
                    *selected = if *selected == 0 {
                        len - 1
                    } else {
                        *selected - 1
                    };
                }
                KeyCode::Enter => {
                    let chosen = self.projects.get(*selected).cloned();
                    self.overlay = InputOverlay::None;
                    if let Some(proj) = chosen {
                        if proj.path.is_dir() {
                            self.work_dir = proj.path.canonicalize().unwrap_or(proj.path);
                            self.work_dir_changed = true;
                            self.branch = git_branch(&self.work_dir);
                            self.refresh(true);
                            self.status_msg = format!("Project: {}", self.dir_leaf());
                        } else {
                            self.status_msg = "Project path not found".into();
                        }
                    }
                }
                _ => {}
            }
            return false;
        }

        if let InputOverlay::SendPrompt {
            ref pane_id,
            ref run_id,
            reply_to,
            ref mut buf,
        } = self.overlay
        {
            match code {
                KeyCode::Esc => {
                    self.overlay = InputOverlay::None;
                    self.status_msg = "Cancelled".into();
                }
                KeyCode::Backspace => {
                    buf.pop();
                }
                KeyCode::Char(c) if !c.is_control() => {
                    buf.push(c);
                }
                KeyCode::Enter => {
                    let pid = pane_id.clone();
                    let rid = run_id.clone();
                    let target_ask = reply_to;
                    let text = buf.trim().to_string();
                    self.overlay = InputOverlay::None;
                    if text.is_empty() {
                        self.status_msg = "Empty message".into();
                    } else if let Some(pid) = pid {
                        let payload = format!("{text}{}", line_ending());
                        match self.backend.send_text(&pid, &payload) {
                            Ok(()) => {
                                self.status_msg = format!("Sent to #{pid}");
                                self.refresh_preview();
                            }
                            Err(e) => self.status_msg = format!("Send err: {e}"),
                        }
                    } else if let Some(rid) = rid {
                        if let Some(ref store) = self.store {
                            let res = match target_ask {
                                Some(ask_id) => actions::orch_reply_ask_by_id(
                                    store,
                                    self.backend.as_ref(),
                                    &rid,
                                    ask_id,
                                    &text,
                                ),
                                None => actions::orch_reply_latest_ask(
                                    store,
                                    self.backend.as_ref(),
                                    &rid,
                                    &text,
                                ),
                            };
                            match res {
                                Ok(msg) => {
                                    self.status_msg = msg;
                                    self.refresh(false);
                                }
                                Err(e) => self.status_msg = format!("Reply err: {e}"),
                            }
                        } else {
                            self.status_msg = "Store unavailable".into();
                        }
                    }
                }
                _ => {}
            }
            return false;
        }

        if let InputOverlay::GateConfirm {
            ref gate_id,
            ref options,
            ref mut selected,
            ..
        } = self.overlay
        {
            let len = options.len();
            match code {
                KeyCode::Esc => {
                    self.overlay = InputOverlay::None;
                    self.status_msg = "Cancelled".into();
                }
                KeyCode::Down | KeyCode::Char('j') if len > 0 => {
                    *selected = (*selected + 1) % len;
                }
                KeyCode::Up | KeyCode::Char('k') if len > 0 => {
                    *selected = if *selected == 0 {
                        len - 1
                    } else {
                        *selected - 1
                    };
                }
                KeyCode::Enter => {
                    let gid = gate_id.clone();
                    let chosen = options.get(*selected).cloned();
                    self.overlay = InputOverlay::None;
                    if let Some(res) = chosen {
                        if let Some(ref store) = self.store {
                            match actions::orch_resolve_open_gate(
                                store,
                                self.backend.as_ref(),
                                &gid,
                                &res,
                            ) {
                                Ok(msg) => {
                                    self.status_msg = msg;
                                    self.refresh(false);
                                }
                                Err(e) => self.status_msg = format!("Gate err: {e}"),
                            }
                        } else {
                            self.status_msg = "Store unavailable".into();
                        }
                    } else {
                        self.status_msg = "Gate has no declared options".into();
                    }
                }
                _ => {}
            }
            return false;
        }

        if let InputOverlay::FanoutConfirm {
            ref run_id,
            ref profile_name,
            ref repo_root,
            access_mode,
            max_workers,
        } = self.overlay
        {
            match code {
                KeyCode::Esc => {
                    self.overlay = InputOverlay::None;
                    self.status_msg = "Cancelled".into();
                }
                KeyCode::Enter => {
                    let rid = run_id.clone();
                    let pname = profile_name.clone();
                    let root = repo_root.clone();
                    let am = access_mode;
                    let workers = max_workers;
                    self.overlay = InputOverlay::None;
                    if let Some(ref store) = self.store {
                        if let Some(prof) = self
                            .cfg
                            .profiles
                            .iter()
                            .find(|p| p.name == pname)
                            .or_else(|| self.cfg.profiles.first())
                            .cloned()
                        {
                            match actions::orch_fanout_current(
                                store,
                                self.backend.as_ref(),
                                &rid,
                                &prof,
                                &root,
                                am,
                                workers,
                            ) {
                                Ok(msg) => {
                                    self.status_msg = msg;
                                    self.refresh(false);
                                }
                                Err(e) => self.status_msg = format!("Fanout err: {e}"),
                            }
                        } else {
                            self.status_msg = "No configured profile".into();
                        }
                    } else {
                        self.status_msg = "Store unavailable".into();
                    }
                }
                _ => {}
            }
            return false;
        }

        if let InputOverlay::CommandPalette { ref mut buf } = self.overlay {
            match code {
                KeyCode::Esc => {
                    self.overlay = InputOverlay::None;
                    self.status_msg = "Cancelled".into();
                }
                KeyCode::Backspace => {
                    buf.pop();
                }
                KeyCode::Char(c) if !c.is_control() => {
                    buf.push(c);
                }
                KeyCode::Enter => {
                    let cmd = std::mem::take(buf);
                    self.overlay = InputOverlay::None;
                    self.execute_palette_input(&cmd);
                }
                _ => {}
            }
            return false;
        }

        if let InputOverlay::DiffViewer { ref mut scroll, .. } = self.overlay {
            match code {
                KeyCode::Esc | KeyCode::Char('v') | KeyCode::Char('q') => {
                    self.overlay = InputOverlay::None;
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    *scroll = scroll.saturating_add(1);
                }
                KeyCode::Up | KeyCode::Char('k') => {
                    *scroll = scroll.saturating_sub(1);
                }
                KeyCode::PageDown => {
                    *scroll = scroll.saturating_add(10);
                }
                KeyCode::PageUp => {
                    *scroll = scroll.saturating_sub(10);
                }
                _ => {}
            }
            return false;
        }

        match code {
            KeyCode::Tab => {
                self.tab = self.tab.next_for(self.last_wide);
                self.refresh(false);
            }
            KeyCode::Char(':') => {
                self.overlay = InputOverlay::CommandPalette { buf: String::new() };
            }
            KeyCode::Char('L') => {
                self.tab = ActiveTab::Launch;
                self.refresh(false);
            }
            KeyCode::Char('P') => {
                self.tab = ActiveTab::Panes;
                self.refresh(false);
            }
            KeyCode::Char('u') | KeyCode::Char('U') => {
                self.tab = ActiveTab::Usage;
                self.refresh(false);
            }
            KeyCode::Char('o') | KeyCode::Char('O') => {
                self.tab = ActiveTab::Orch;
                self.refresh(false);
            }
            KeyCode::Char('b') | KeyCode::Char('B') => {
                self.tab = ActiveTab::Bots;
                self.refresh(false);
            }
            KeyCode::Char('C') if self.last_wide => {
                self.tab = ActiveTab::Cli;
                self.refresh(false);
            }
            KeyCode::Char('?') => {
                self.overlay = InputOverlay::Onboarding { page: 0 };
            }
            KeyCode::Char('q') | KeyCode::Char('Q') => return true,
            KeyCode::Char('s') | KeyCode::Char('S') => {
                self.mode = self.mode.next();
                self.status_msg = format!("Mode: {}", self.mode.label());
            }
            KeyCode::Char('m') | KeyCode::Char('M') => {
                self.access_mode = self.access_mode.next();
                self.status_msg = format!("Access: {}", self.access_mode.label());
            }
            KeyCode::Char('R') if self.tab == ActiveTab::Usage => {
                let args = vec!["usage".to_string(), "--quotas".to_string()];
                match actions::run_t0_subcommand(&args, &self.work_dir, self.config_path.as_deref())
                {
                    Ok((ok, out)) => {
                        self.cli_last_cmd = "t0 usage --quotas".into();
                        self.cli_ok = Some(ok);
                        self.cli_output = out;
                        self.refresh(true);
                        self.status_msg = if ok {
                            "Quotas refreshed".into()
                        } else {
                            "Quota refresh err".into()
                        };
                    }
                    Err(e) => self.status_msg = format!("Err: {e}"),
                }
            }
            KeyCode::Char('r') | KeyCode::Char('R') => {
                self.refresh(true);
                self.status_msg = "Refreshed".into();
            }
            KeyCode::Char('c') | KeyCode::Char('C') => {
                self.overlay = InputOverlay::ChangeDir {
                    buf: self.work_dir.to_string_lossy().to_string(),
                };
            }
            KeyCode::Char('d') | KeyCode::Char('D') => {
                let args = self.default_shell_spawn();
                self.do_launch("Shell (Right)", "", &args, ForceLayout::SplitRight);
            }
            KeyCode::Char('e') | KeyCode::Char('E') => {
                let args = self.default_shell_spawn();
                self.do_launch("Shell (Down)", "", &args, ForceLayout::SplitDown);
            }
            KeyCode::Char('t') | KeyCode::Char('T') => {
                let args = self.default_shell_spawn();
                self.do_launch("Shell (Tab)", "", &args, ForceLayout::Tab);
            }
            KeyCode::Char('p') if self.last_wide => {
                let selected = self.current_project_index();
                self.overlay = InputOverlay::ProjectPicker { selected };
            }
            KeyCode::Down | KeyCode::Char('j') if self.tab == ActiveTab::Panes => {
                let panes = self.visible_work_panes();
                if !panes.is_empty() {
                    let next = self
                        .pane_state
                        .selected()
                        .map(|i| (i + 1) % panes.len())
                        .unwrap_or(0);
                    self.selection_cleared = false;
                    self.pane_state.select(Some(next));
                    self.selected_pane_id = Some(panes[next].pane_id.clone());
                    self.refresh_preview();
                }
            }
            KeyCode::Up | KeyCode::Char('k') if self.tab == ActiveTab::Panes => {
                let panes = self.visible_work_panes();
                if !panes.is_empty() {
                    let prev = self
                        .pane_state
                        .selected()
                        .map(|i| if i == 0 { panes.len() - 1 } else { i - 1 })
                        .unwrap_or(0);
                    self.selection_cleared = false;
                    self.pane_state.select(Some(prev));
                    self.selected_pane_id = Some(panes[prev].pane_id.clone());
                    self.refresh_preview();
                }
            }
            KeyCode::Enter if self.tab == ActiveTab::Panes => {
                if let Some(sel) = self.selected_work_pane() {
                    match self.backend.focus_pane(&sel.pane_id) {
                        Ok(()) => self.status_msg = format!("Focused pane #{}", sel.pane_id),
                        Err(e) => self.status_msg = format!("Focus err: {e}"),
                    }
                }
            }
            KeyCode::Char('x') if self.tab == ActiveTab::Panes => {
                if let Some(sel) = self.selected_work_pane() {
                    match self.backend.kill_pane(&sel.pane_id) {
                        Ok(()) => {
                            self.status_msg = format!("Closed pane #{}", sel.pane_id);
                            self.refresh(false);
                        }
                        Err(e) => self.status_msg = format!("Kill err: {e}"),
                    }
                }
            }
            KeyCode::Char('p') if self.tab == ActiveTab::Panes => {
                if let Some(sel) = self.selected_work_pane() {
                    if let Some(raw) = sel.cwd.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                        let resolved = expand_tilde(raw);
                        if resolved.is_dir() {
                            self.work_dir = resolved.canonicalize().unwrap_or(resolved);
                            self.work_dir_changed = true;
                            self.branch = git_branch(&self.work_dir);
                            self.refresh(true);
                            self.status_msg = format!("Project: {}", self.dir_leaf());
                        } else {
                            self.status_msg = "Pane dir not found".into();
                        }
                    } else {
                        self.status_msg = "Pane has no cwd".into();
                    }
                }
            }
            KeyCode::Char('v') if self.tab == ActiveTab::Panes => {
                self.preview_chat = !self.preview_chat;
                self.refresh_preview();
                self.status_msg = if self.preview_chat {
                    "Preview: Chat".into()
                } else {
                    "Preview: Terminal".into()
                };
            }
            KeyCode::Char('i') if self.tab == ActiveTab::Panes => {
                if let Some(sel) = self.selected_work_pane() {
                    self.overlay = InputOverlay::SendPrompt {
                        pane_id: Some(sel.pane_id),
                        run_id: None,
                        reply_to: None,
                        buf: String::new(),
                    };
                } else {
                    self.status_msg = "No pane selected".into();
                }
            }
            KeyCode::Char('y') if self.tab == ActiveTab::Panes => {
                self.handle_pane_approval(true);
            }
            KeyCode::Char('N') if self.tab == ActiveTab::Panes => {
                self.handle_pane_approval(false);
            }
            KeyCode::Char('F') if self.tab == ActiveTab::Panes => {
                self.filter_project_only = !self.filter_project_only;
                self.sync_pane_selection();
                self.refresh_preview();
                self.status_msg = if self.filter_project_only {
                    "Filter: current project".into()
                } else {
                    "Filter: all panes".into()
                };
            }
            KeyCode::Char('i') if self.tab == ActiveTab::Orch => {
                if let Some(rid) = self.active_run_id() {
                    let target_ask_id = self
                        .store
                        .as_ref()
                        .and_then(|s| s.list_messages(&rid, true).ok())
                        .and_then(|msgs| msgs.into_iter().rfind(|m| m.kind == "ask").map(|m| m.id))
                        .or_else(|| {
                            self.messages
                                .iter()
                                .filter(|m| m.run_id == rid && m.kind == "ask" && !m.consumed)
                                .max_by_key(|m| m.id)
                                .map(|m| m.id)
                        });
                    if let Some(ask_id) = target_ask_id {
                        self.overlay = InputOverlay::SendPrompt {
                            pane_id: None,
                            run_id: Some(rid),
                            reply_to: Some(ask_id),
                            buf: String::new(),
                        };
                    } else {
                        self.status_msg = format!("No open ask in run '{rid}'");
                    }
                } else {
                    self.status_msg = "No orchestration run".into();
                }
            }
            KeyCode::Char('v') if self.tab == ActiveTab::Orch => {
                let target = self
                    .dispatches
                    .iter()
                    .rev()
                    .find(|d| d.status == "running" && d.worktree_path.is_some())
                    .or_else(|| {
                        self.dispatches
                            .iter()
                            .rev()
                            .find(|d| d.worktree_path.is_some())
                    })
                    .cloned();
                if let Some(d) = target {
                    match actions::load_dispatch_diff(self.store.as_ref(), &d.id) {
                        Ok(diff) => {
                            self.overlay = InputOverlay::DiffViewer {
                                title: format!(
                                    "Diff {} ({})",
                                    d.id,
                                    d.branch.as_deref().unwrap_or("-")
                                ),
                                content: diff,
                                scroll: 0,
                            };
                        }
                        Err(e) => self.status_msg = format!("Diff err: {e}"),
                    }
                } else {
                    self.status_msg = "No dispatch with worktree".into();
                }
            }
            KeyCode::Char('G') if self.tab == ActiveTab::Orch => {
                let active_rid = self
                    .runs
                    .iter()
                    .find(|r| r.status == "active")
                    .map(|r| r.id.as_str());
                let open_gate = active_rid
                    .and_then(|rid| {
                        self.gates
                            .iter()
                            .find(|g| g.resolution.is_none() && g.run_id == rid)
                    })
                    .or_else(|| self.gates.iter().find(|g| g.resolution.is_none()))
                    .cloned();
                if let Some(gate) = open_gate {
                    if gate.options.is_empty() {
                        self.status_msg = "Gate has no declared options".into();
                    } else if self.store.is_none() {
                        self.status_msg = "Store unavailable".into();
                    } else {
                        self.overlay = InputOverlay::GateConfirm {
                            gate_id: gate.id,
                            run_id: gate.run_id,
                            question: gate.question,
                            options: gate.options,
                            selected: 0,
                        };
                    }
                } else {
                    self.status_msg = "No open gates".into();
                }
            }
            KeyCode::Char('F') if self.tab == ActiveTab::Orch => {
                let active_rid = self
                    .runs
                    .iter()
                    .find(|r| r.status == "active")
                    .map(|r| r.id.clone());
                if let Some(rid) = active_rid {
                    if self.store.is_none() {
                        self.status_msg = "Store unavailable".into();
                    } else if let Some(prof) = self.cfg.profiles.first() {
                        self.overlay = InputOverlay::FanoutConfirm {
                            run_id: rid,
                            profile_name: prof.name.clone(),
                            repo_root: self.work_dir.clone(),
                            access_mode: self.access_mode,
                            max_workers: 4,
                        };
                    } else {
                        self.status_msg = "No configured profile".into();
                    }
                } else {
                    self.status_msg = "No active orchestration run".into();
                }
            }
            KeyCode::Down | KeyCode::Char('j') if self.tab == ActiveTab::Bots => {
                if !self.bots.is_empty() {
                    self.selected_bot_idx = (self.selected_bot_idx + 1) % self.bots.len();
                }
            }
            KeyCode::Up | KeyCode::Char('k') if self.tab == ActiveTab::Bots => {
                if !self.bots.is_empty() {
                    self.selected_bot_idx = if self.selected_bot_idx == 0 {
                        self.bots.len() - 1
                    } else {
                        self.selected_bot_idx - 1
                    };
                }
            }
            KeyCode::Enter if self.tab == ActiveTab::Bots => {
                if let Some(bot) = self.bots.get(self.selected_bot_idx).cloned() {
                    let args = vec!["bot".into(), "run".into(), bot.name.clone()];
                    self.cli_last_cmd = format!("t0 bot run {}", bot.name);
                    match actions::run_t0_subcommand(
                        &args,
                        &self.work_dir,
                        self.config_path.as_deref(),
                    ) {
                        Ok((ok, out)) => {
                            self.cli_ok = Some(ok);
                            self.cli_output = out;
                            self.status_msg = if ok {
                                format!("Bot '{}' ran", bot.name)
                            } else {
                                format!("Bot '{}' failed", bot.name)
                            };
                            self.refresh(false);
                        }
                        Err(e) => self.status_msg = format!("Bot err: {e}"),
                    }
                }
            }
            KeyCode::Down | KeyCode::Char('j') if self.tab == ActiveTab::Cli => {
                self.cli_scroll = self.cli_scroll.saturating_add(1);
            }
            KeyCode::Up | KeyCode::Char('k') if self.tab == ActiveTab::Cli => {
                self.cli_scroll = self.cli_scroll.saturating_sub(1);
            }
            KeyCode::Char(ch) => {
                let key = ch.to_ascii_lowercase().to_string();
                if let Some(prof) = self
                    .cfg
                    .profiles
                    .iter()
                    .find(|p| p.key.eq_ignore_ascii_case(&key))
                    .cloned()
                {
                    let mode = self.mode;
                    let opts = LaunchOptions {
                        access_mode: Some(self.access_mode),
                        ..Default::default()
                    };
                    let shell_cmd = build_profile_shell_command_with_options(&prof, &opts);
                    let spawn_args = build_profile_spawn_args_with_options(&prof, &opts);
                    self.do_launch(
                        &prof.name,
                        &shell_cmd,
                        &spawn_args,
                        ForceLayout::UseMode(mode),
                    );
                } else if let Some(sh) = self
                    .cfg
                    .shells
                    .iter()
                    .find(|s| s.key.eq_ignore_ascii_case(&key))
                    .cloned()
                {
                    let mode = self.mode;
                    self.do_launch(
                        &sh.name,
                        &sh.shell_command,
                        &sh.spawn_args,
                        ForceLayout::UseMode(mode),
                    );
                }
            }
            _ => {}
        }
        false
    }

    fn do_launch(&mut self, label: &str, shell_cmd: &str, args: &[String], layout: ForceLayout) {
        match launch_in_work_area(
            self.backend.as_ref(),
            &self.work_dir,
            &mut self.work_dir_changed,
            label,
            shell_cmd,
            args,
            layout,
        ) {
            Ok(msg) => {
                self.status_msg = msg;
                self.refresh(false);
            }
            Err(e) => {
                self.status_msg = format!("Err: {e}");
            }
        }
    }

    fn render(&mut self, f: &mut Frame) {
        render::render_app(self, f);
    }
}

struct TerminalGuard;

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let mut stdout = io::stdout();
        let _ = execute!(stdout, LeaveAlternateScreen, crossterm::cursor::Show);
    }
}

pub fn run_cockpit(
    cfg: T0Config,
    config_path: Option<&Path>,
    backend: Box<dyn TerminalBackend>,
    work_dir: &Path,
    force_sidebar: bool,
) -> Result<PathBuf> {
    enable_raw_mode()?;
    let _guard = TerminalGuard;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen)?;
    let term_backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(term_backend)?;

    let size = terminal.size()?;
    let wide = !force_sidebar && size.width >= 84 && size.height >= 20;

    let mut app = App::new(cfg, backend, work_dir.to_path_buf());
    app.config_path = config_path.map(PathBuf::from);
    app.force_sidebar = force_sidebar;
    app.last_wide = wide;
    app.tab = if wide {
        ActiveTab::Panes
    } else {
        ActiveTab::Launch
    };
    app.refresh(true);

    let tick = Duration::from_millis(250);
    let refresh_every = Duration::from_millis(1500);

    loop {
        terminal.draw(|f| app.render(f))?;

        if event::poll(tick)?
            && let Event::Key(key) = event::read()?
            && key.kind == KeyEventKind::Press
            && app.handle_key(key.code, key.modifiers)
        {
            break Ok(app.work_dir.clone());
        }
        if app.last_refresh.elapsed() >= refresh_every {
            app.refresh(false);
        }
    }
}

pub fn run_sidebar(
    cfg: T0Config,
    backend: Box<dyn TerminalBackend>,
    work_dir: &Path,
) -> Result<PathBuf> {
    run_cockpit(cfg, None, backend, work_dir, true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::process::Command;
    use std::sync::{Arc, Mutex};
    use t0_core::{GeneralConfig, HooksConfig, ProfileConfig, ServerConfig};
    use t0_terminal::{Capabilities, SplitDirection};

    #[derive(Default)]
    struct RecordingBackend {
        sent: Mutex<Vec<String>>,
        splits: Mutex<Vec<Vec<String>>>,
        panes: Mutex<Vec<PaneInfo>>,
        pane_text: Mutex<String>,
    }

    struct SharedMock(Arc<RecordingBackend>);

    impl TerminalBackend for SharedMock {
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
            Some("0".into())
        }

        fn list_panes(&self) -> Result<Vec<PaneInfo>> {
            Ok(self.0.panes.lock().unwrap().clone())
        }

        fn get_text(
            &self,
            _pane_id: &str,
            _start_line: Option<i32>,
            _escapes: bool,
        ) -> Result<String> {
            Ok(self.0.pane_text.lock().unwrap().clone())
        }

        fn send_text(&self, _pane_id: &str, text: &str) -> Result<()> {
            self.0.sent.lock().unwrap().push(text.to_string());
            Ok(())
        }

        fn spawn_tab(&self, _cwd: &Path, args: &[String]) -> Result<Option<String>> {
            self.0.splits.lock().unwrap().push(args.to_vec());
            Ok(Some("20".into()))
        }

        fn split_pane(
            &self,
            _target_pane: Option<&str>,
            _dir: SplitDirection,
            _percent: u8,
            _cwd: &Path,
            args: &[String],
        ) -> Result<Option<String>> {
            self.0.splits.lock().unwrap().push(args.to_vec());
            Ok(Some("21".into()))
        }

        fn focus_pane(&self, _pane_id: &str) -> Result<()> {
            Ok(())
        }

        fn kill_pane(&self, _pane_id: &str) -> Result<()> {
            Ok(())
        }
    }

    fn render_to_string(app: &mut App, width: u16, height: u16) -> String {
        let backend = ratatui::backend::TestBackend::new(width, height);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| app.render(f)).unwrap();
        let buf = terminal.backend().buffer();
        let mut out = String::new();
        for y in 0..buf.area.height {
            for x in 0..buf.area.width {
                out.push_str(buf[(x, y)].symbol());
            }
            out.push('\n');
        }
        out
    }

    #[test]
    fn tui_profile_launch_injects_env_in_work_and_split_modes() {
        let rec = Arc::new(RecordingBackend::default());
        rec.panes.lock().unwrap().push(PaneInfo {
            pane_id: "2".into(),
            tab_id: "0".into(),
            window_id: "0".into(),
            title: "shell".into(),
            cwd: None,
            cols: 120,
            rows: 40,
            is_active: false,
            kind: PaneKind::IdleShell,
        });

        let mut env = BTreeMap::new();
        env.insert("CODEX_HOME".into(), "/tmp/codex-work".into());
        let cfg = T0Config {
            general: GeneralConfig {
                terminal: "mock".into(),
                default_mode: LaunchMode::Work,
                default_access_mode: AccessMode::Supervised,
                db_path: "/nonexistent/t0-tui-test.db".into(),
            },
            server: ServerConfig::default(),
            hooks: HooksConfig::default(),
            telegram: Default::default(),
            hosts: BTreeMap::new(),
            profiles: vec![ProfileConfig {
                key: "1".into(),
                group: "CODEX".into(),
                name: "codex-work".into(),
                provider: "codex".into(),
                shell_command: "codex".into(),
                spawn_args: vec!["codex".into()],
                home: None,
                env,
                access_mode: AccessMode::Supervised,
            }],
            shells: Vec::new(),
            projects: Vec::new(),
        };

        let mut app = App::new(cfg, Box::new(SharedMock(rec.clone())), PathBuf::from("."));

        // Work mode reuses idle pane via build_profile_shell_command.
        assert!(!app.handle_key(KeyCode::Char('1'), KeyModifiers::NONE));
        {
            let sent = rec.sent.lock().unwrap();
            assert_eq!(sent.len(), 1);
            assert!(
                sent[0].contains("T0_PROFILE="),
                "missing T0_PROFILE in {}",
                sent[0]
            );
            assert!(
                sent[0].contains("CODEX_HOME="),
                "missing CODEX_HOME in {}",
                sent[0]
            );
        }

        // Switch to Split mode (`s`) and launch via build_profile_spawn_args.
        assert!(!app.handle_key(KeyCode::Char('s'), KeyModifiers::NONE));
        assert!(!app.handle_key(KeyCode::Char('1'), KeyModifiers::NONE));
        {
            let splits = rec.splits.lock().unwrap();
            assert_eq!(splits.len(), 1);
            #[cfg(windows)]
            let joined = {
                assert_eq!(splits[0][3], "-EncodedCommand");
                assert!(splits[0].iter().all(|a| !a.contains(';')));
                decode_ps_encoded(&splits[0][4])
            };
            #[cfg(not(windows))]
            let joined = splits[0].join(" ");
            assert!(
                joined.contains("T0_PROFILE="),
                "missing T0_PROFILE in {joined}"
            );
            assert!(
                joined.contains("CODEX_HOME="),
                "missing CODEX_HOME in {joined}"
            );
        }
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

    fn test_config() -> T0Config {
        T0Config {
            general: GeneralConfig {
                terminal: "mock".into(),
                default_mode: LaunchMode::Work,
                default_access_mode: AccessMode::Supervised,
                db_path: "/nonexistent/t0-tui-test.db".into(),
            },
            server: ServerConfig::default(),
            hooks: HooksConfig::default(),
            telegram: Default::default(),
            hosts: BTreeMap::new(),
            profiles: Vec::new(),
            shells: Vec::new(),
            projects: Vec::new(),
        }
    }

    #[test]
    fn onboarding_overlay_pages_and_dismisses_cleanly() {
        let rec = Arc::new(RecordingBackend::default());
        let marker = std::env::temp_dir().join(format!("t0-onboard-test-{}", std::process::id()));
        let _ = std::fs::remove_file(&marker);

        let mut app = App::new_with_onboarding(
            test_config(),
            Box::new(SharedMock(rec)),
            PathBuf::from("."),
            true,
            Some(marker.clone()),
        );
        assert!(matches!(app.overlay, InputOverlay::Onboarding { page: 0 }));

        // Page forward with Right / l / n / Space, clamp at 4.
        app.handle_key(KeyCode::Right, KeyModifiers::NONE);
        assert!(matches!(app.overlay, InputOverlay::Onboarding { page: 1 }));
        app.handle_key(KeyCode::Char(' '), KeyModifiers::NONE);
        assert!(matches!(app.overlay, InputOverlay::Onboarding { page: 2 }));
        app.handle_key(KeyCode::Char('5'), KeyModifiers::NONE);
        assert!(matches!(app.overlay, InputOverlay::Onboarding { page: 4 }));
        app.handle_key(KeyCode::Right, KeyModifiers::NONE);
        assert!(matches!(app.overlay, InputOverlay::Onboarding { page: 4 }));

        // Page backward with Left and jump with '1'.
        app.handle_key(KeyCode::Left, KeyModifiers::NONE);
        assert!(matches!(app.overlay, InputOverlay::Onboarding { page: 3 }));
        app.handle_key(KeyCode::Char('1'), KeyModifiers::NONE);
        assert!(matches!(app.overlay, InputOverlay::Onboarding { page: 0 }));

        // Dismiss with Esc writes marker; '?' reopens and '?' dismisses.
        app.handle_key(KeyCode::Esc, KeyModifiers::NONE);
        assert!(matches!(app.overlay, InputOverlay::None));
        assert!(marker.exists());

        app.handle_key(KeyCode::Char('?'), KeyModifiers::NONE);
        assert!(matches!(app.overlay, InputOverlay::Onboarding { page: 0 }));
        app.handle_key(KeyCode::Char('?'), KeyModifiers::NONE);
        assert!(matches!(app.overlay, InputOverlay::None));

        let _ = std::fs::remove_file(&marker);
    }

    #[test]
    fn panes_tab_adopt_project_uses_sorted_selection() {
        let base = std::env::temp_dir().join(format!("t0-tui-proj-{}", std::process::id()));
        let alpha = base.join("alpha-app");
        let zeta = base.join("zeta-app");
        std::fs::create_dir_all(&alpha).unwrap();
        std::fs::create_dir_all(&zeta).unwrap();

        let rec = Arc::new(RecordingBackend::default());
        {
            let mut panes = rec.panes.lock().unwrap();
            // Intentionally insert zeta first so sorting puts alpha-app at index 0.
            panes.push(PaneInfo {
                pane_id: "1".into(),
                tab_id: "0".into(),
                window_id: "0".into(),
                title: "codex".into(),
                cwd: Some(zeta.to_string_lossy().to_string()),
                cols: 80,
                rows: 24,
                is_active: false,
                kind: PaneKind::Agent("codex".into()),
            });
            panes.push(PaneInfo {
                pane_id: "2".into(),
                tab_id: "0".into(),
                window_id: "0".into(),
                title: "claude".into(),
                cwd: Some(alpha.to_string_lossy().to_string()),
                cols: 80,
                rows: 24,
                is_active: false,
                kind: PaneKind::Agent("claude".into()),
            });
        }

        let mut app = App::new(test_config(), Box::new(SharedMock(rec)), base.clone());
        // Switch to Panes tab.
        app.handle_key(KeyCode::Tab, KeyModifiers::NONE);
        assert_eq!(app.tab, ActiveTab::Panes);
        assert_eq!(app.pane_state.selected(), Some(0));

        // Index 0 in sorted order is alpha-app; pressing 'p' adopts alpha-app.
        app.handle_key(KeyCode::Char('p'), KeyModifiers::NONE);
        assert_eq!(app.dir_leaf(), "alpha-app");
        assert!(app.work_dir_changed);
        assert_eq!(app.status_msg, "Project: alpha-app");

        // Move down to index 1 (zeta-app) and adopt it.
        app.handle_key(KeyCode::Down, KeyModifiers::NONE);
        app.handle_key(KeyCode::Char('p'), KeyModifiers::NONE);
        assert_eq!(app.dir_leaf(), "zeta-app");

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn render_orch_displays_dispatches_and_a2a_messages() {
        let rec = Arc::new(RecordingBackend::default());
        let mut app = App::new(test_config(), Box::new(SharedMock(rec)), PathBuf::from("."));
        app.tab = ActiveTab::Orch;
        app.runs.push(RunRecord {
            id: "run-a2a".into(),
            name: "A2A Build".into(),
            objective: "Ship feature".into(),
            status: "active".into(),
            created_at: 1,
        });
        app.tasks.push(TaskRecord {
            id: "t-impl".into(),
            run_id: "run-a2a".into(),
            name: "Implement API".into(),
            spec: "Add endpoints".into(),
            deps: Vec::new(),
            status: "running".into(),
            owner_dispatch_id: Some("d-impl".into()),
            lease_expires_at: Some(9999999999),
            summary: None,
            updated_at: 2,
            parent_task_id: None,
            role: Some("builder".into()),
            verify_cmd: None,
            spec_file: None,
        });
        app.tasks.push(TaskRecord {
            id: "t-rev".into(),
            run_id: "run-a2a".into(),
            name: "Review API".into(),
            spec: "Check diff".into(),
            deps: vec!["t-impl".into()],
            status: "ready".into(),
            owner_dispatch_id: None,
            lease_expires_at: None,
            summary: None,
            updated_at: 3,
            parent_task_id: Some("t-impl".into()),
            role: Some("reviewer".into()),
            verify_cmd: None,
            spec_file: None,
        });
        app.dispatches.push(DispatchRecord {
            id: "d-impl".into(),
            task_id: "t-impl".into(),
            pane_id: Some("14".into()),
            profile: "claude-work".into(),
            worktree_path: None,
            branch: Some("feat/api".into()),
            status: "running".into(),
            started_at: 2,
            finished_at: None,
            parent_dispatch_id: None,
            access_mode: Some("full_access".into()),
        });
        app.messages.push(MessageRecord {
            id: 5,
            run_id: "run-a2a".into(),
            task_id: Some("t-impl".into()),
            kind: "ask".into(),
            body: "Which port?".into(),
            options: None,
            reply_to: None,
            consumed: true,
            created_at: 3,
        });
        app.messages.push(MessageRecord {
            id: 6,
            run_id: "run-a2a".into(),
            task_id: Some("t-impl".into()),
            kind: "reply".into(),
            body: "Use 7420".into(),
            options: None,
            reply_to: Some(5),
            consumed: false,
            created_at: 4,
        });

        let rendered = render_to_string(&mut app, 76, 28);

        assert!(
            rendered.contains("[builder] Implement API"),
            "rendered:\n{rendered}"
        );
        assert!(
            rendered.contains("↳ [ready] [reviewer] Review API"),
            "rendered:\n{rendered}"
        );
        assert!(
            rendered.contains("claude-work #14 feat/api) [full]"),
            "rendered:\n{rendered}"
        );
        assert!(rendered.contains("A2A COMMS"), "rendered:\n{rendered}");
        assert!(rendered.contains("[ask #5]"), "rendered:\n{rendered}");
        assert!(rendered.contains("[reply ->#5]"), "rendered:\n{rendered}");
        assert!(rendered.contains("Use 7420"), "rendered:\n{rendered}");
    }

    #[test]
    fn panes_selection_stays_pinned_by_pane_id_on_refresh_and_shortcuts_switch_tabs() {
        let base = std::env::temp_dir().join(format!("t0-tui-pin-{}", std::process::id()));
        let alpha = base.join("alpha-new");
        let zeta = base.join("zeta-orig");
        std::fs::create_dir_all(&alpha).unwrap();
        std::fs::create_dir_all(&zeta).unwrap();

        let rec = Arc::new(RecordingBackend::default());
        rec.panes.lock().unwrap().push(PaneInfo {
            pane_id: "1".into(),
            tab_id: "0".into(),
            window_id: "0".into(),
            title: "codex".into(),
            cwd: Some(zeta.to_string_lossy().to_string()),
            cols: 80,
            rows: 24,
            is_active: false,
            kind: PaneKind::Agent("codex".into()),
        });

        let mut app = App::new(
            test_config(),
            Box::new(SharedMock(rec.clone())),
            base.clone(),
        );
        // Uppercase P switches directly to Panes tab; uppercase L switches to Launch tab.
        app.handle_key(KeyCode::Char('P'), KeyModifiers::NONE);
        assert_eq!(app.tab, ActiveTab::Panes);
        assert_eq!(app.selected_pane_id.as_deref(), Some("1"));
        assert_eq!(app.pane_state.selected(), Some(0));

        // A new pane sorting BEFORE zeta-orig arrives and refresh() runs.
        rec.panes.lock().unwrap().push(PaneInfo {
            pane_id: "2".into(),
            tab_id: "0".into(),
            window_id: "0".into(),
            title: "claude".into(),
            cwd: Some(alpha.to_string_lossy().to_string()),
            cols: 80,
            rows: 24,
            is_active: false,
            kind: PaneKind::Agent("claude".into()),
        });
        app.refresh(false);

        // Selection MUST remain pinned to pane_id "1" (now at sorted index 1), NOT shift to "2".
        assert_eq!(app.selected_pane_id.as_deref(), Some("1"));
        assert_eq!(app.pane_state.selected(), Some(1));

        // Lowercase 'p' in Panes tab adopts zeta-orig (pane "1"), not alpha-new.
        app.handle_key(KeyCode::Char('p'), KeyModifiers::NONE);
        assert_eq!(app.dir_leaf(), "zeta-orig");

        // Uppercase 'L' switches to Launch tab even from Panes tab.
        app.handle_key(KeyCode::Char('L'), KeyModifiers::NONE);
        assert_eq!(app.tab, ActiveTab::Launch);

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn render_orch_sorts_messages_globally_by_id_and_usage_shows_14d() {
        let rec = Arc::new(RecordingBackend::default());
        let mut app = App::new(test_config(), Box::new(SharedMock(rec)), PathBuf::from("."));
        app.tab = ActiveTab::Orch;
        // Intentionally push out-of-order messages from two runs.
        for (id, run_id, body) in [
            (10, "r1", "msg-10"),
            (2, "r2", "msg-02-old"),
            (11, "r2", "msg-11"),
            (12, "r1", "msg-12"),
            (13, "r2", "msg-13"),
            (14, "r1", "msg-14"),
            (15, "r2", "msg-15"),
        ] {
            app.messages.push(MessageRecord {
                id,
                run_id: run_id.into(),
                task_id: None,
                kind: "done".into(),
                body: body.into(),
                options: None,
                reply_to: None,
                consumed: false,
                created_at: id,
            });
        }

        let rendered = render_to_string(&mut app, 60, 30);
        assert!(!rendered.contains("msg-02-old"), "rendered:\n{rendered}");
        assert!(rendered.contains("msg-10"), "rendered:\n{rendered}");
        assert!(rendered.contains("msg-15"), "rendered:\n{rendered}");

        app.tab = ActiveTab::Usage;
        let rendered_usage = render_to_string(&mut app, 60, 30);
        assert!(
            rendered_usage.contains("RECENT TOKENS (14d)"),
            "rendered_usage:\n{rendered_usage}"
        );
    }

    #[test]
    fn access_mode_cycle_injects_flags_into_launch_args() {
        let rec = Arc::new(RecordingBackend::default());
        rec.panes.lock().unwrap().push(PaneInfo {
            pane_id: "2".into(),
            tab_id: "0".into(),
            window_id: "0".into(),
            title: "shell".into(),
            cwd: None,
            cols: 120,
            rows: 40,
            is_active: false,
            kind: PaneKind::IdleShell,
        });

        let cfg = T0Config {
            general: GeneralConfig {
                terminal: "mock".into(),
                default_mode: LaunchMode::Work,
                default_access_mode: AccessMode::ReadOnly,
                db_path: "/nonexistent/t0-tui-test.db".into(),
            },
            server: ServerConfig::default(),
            hooks: HooksConfig::default(),
            telegram: Default::default(),
            hosts: BTreeMap::new(),
            profiles: vec![ProfileConfig {
                key: "1".into(),
                group: "CLAUDE".into(),
                name: "claude-work".into(),
                provider: "claude".into(),
                shell_command: "claude".into(),
                spawn_args: vec!["claude".into()],
                home: None,
                env: BTreeMap::new(),
                access_mode: AccessMode::Supervised,
            }],
            shells: Vec::new(),
            projects: Vec::new(),
        };

        let mut app = App::new(cfg, Box::new(SharedMock(rec.clone())), PathBuf::from("."));
        assert_eq!(app.access_mode, AccessMode::ReadOnly);

        // Work mode in ReadOnly injects T0_ACCESS_MODE='read_only' and `--permission-mode plan`.
        assert!(!app.handle_key(KeyCode::Char('1'), KeyModifiers::NONE));
        // Cycle ReadOnly -> Supervised -> FullAccess via [m], then launch in Split mode.
        assert!(!app.handle_key(KeyCode::Char('m'), KeyModifiers::NONE));
        assert_eq!(app.access_mode, AccessMode::Supervised);
        assert_eq!(app.status_msg, "Access: Supervised");

        assert!(!app.handle_key(KeyCode::Char('m'), KeyModifiers::NONE));
        assert_eq!(app.access_mode, AccessMode::FullAccess);
        assert_eq!(app.status_msg, "Access: Full Access");

        assert!(!app.handle_key(KeyCode::Char('s'), KeyModifiers::NONE));
        assert!(!app.handle_key(KeyCode::Char('1'), KeyModifiers::NONE));

        // Cycle FullAccess -> ReadOnly via [M] and verify wraparound.
        assert!(!app.handle_key(KeyCode::Char('M'), KeyModifiers::NONE));
        assert_eq!(app.access_mode, AccessMode::ReadOnly);
        assert_eq!(app.status_msg, "Access: Read-Only");

        {
            let sent = rec.sent.lock().unwrap();
            assert_eq!(sent.len(), 1);
            assert!(
                sent[0].contains("T0_ACCESS_MODE='read_only'"),
                "sent[0]={}",
                sent[0]
            );
            assert!(sent[0].contains("--permission-mode"), "sent[0]={}", sent[0]);
            assert!(sent[0].contains("plan"), "sent[0]={}", sent[0]);
        }

        {
            let splits = rec.splits.lock().unwrap();
            assert_eq!(splits.len(), 1);
            #[cfg(windows)]
            let joined = decode_ps_encoded(&splits[0][4]);
            #[cfg(not(windows))]
            let joined = splits[0].join(" ");
            assert!(
                joined.contains("T0_ACCESS_MODE='full_access'"),
                "joined={joined}"
            );
            assert!(
                joined.contains("--dangerously-skip-permissions"),
                "joined={joined}"
            );
        }
    }

    #[test]
    fn bots_tab_switches_and_renders_discovered_bots_and_runs() {
        let base = std::env::temp_dir().join(format!("t0-tui-bots-{}", std::process::id()));
        let bot_dir = base.join("triage");
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&bot_dir).unwrap();
        std::fs::write(
            bot_dir.join("bot.toml"),
            r#"
name = "triage"
profile = "codex-plus"
schedule = "*/15 * * * *"
enabled = true
"#,
        )
        .unwrap();

        let store = Store::open_in_memory().unwrap();
        let run_id = store
            .claim_bot_run("triage", "manual", None)
            .unwrap()
            .unwrap();
        store
            .finish_bot_run(run_id, "ok", Some("17"), Some("Checked 3 PRs"))
            .unwrap();

        let rec = Arc::new(RecordingBackend::default());
        let mut app = App::new(test_config(), Box::new(SharedMock(rec)), PathBuf::from("."));
        app.bots_dir = base.clone();
        app.store = Some(store);

        // Press [B] to jump directly to Bots tab and refresh bots + bot_runs.
        app.handle_key(KeyCode::Char('B'), KeyModifiers::NONE);
        assert_eq!(app.tab, ActiveTab::Bots);
        assert_eq!(app.bots.len(), 1);
        assert_eq!(app.bot_runs.len(), 1);

        // Tab wraps Bots -> Launch.
        app.handle_key(KeyCode::Tab, KeyModifiers::NONE);
        assert_eq!(app.tab, ActiveTab::Launch);
        app.handle_key(KeyCode::Char('b'), KeyModifiers::NONE);
        assert_eq!(app.tab, ActiveTab::Bots);

        let rendered = render_to_string(&mut app, 64, 24);

        assert!(rendered.contains("L  P  U  O  B"), "rendered:\n{rendered}");
        assert!(
            rendered.contains("triage [codex-plus]"),
            "rendered:\n{rendered}"
        );
        assert!(
            rendered.contains("*/15 * * * * on"),
            "rendered:\n{rendered}"
        );
        assert!(rendered.contains("RECENT RUNS"), "rendered:\n{rendered}");
        assert!(
            rendered.contains("[ok] triage (manual) #17 Checked 3 PRs"),
            "rendered:\n{rendered}"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn cockpit_renders_three_column_layout_at_140x40_and_sidebar_at_32x30() {
        let rec = Arc::new(RecordingBackend::default());
        let mut app = App::new(test_config(), Box::new(SharedMock(rec)), PathBuf::from("."));
        app.tab = ActiveTab::Panes;
        app.status_msg = "Status line visible".into();

        // Wide Cockpit layout (140x40)
        let wide = render_to_string(&mut app, 140, 40);
        assert!(app.last_wide);
        assert!(wide.contains("PROJECTS [p]"), "wide:\n{wide}");
        assert!(wide.contains("PANES"), "wide:\n{wide}");
        assert!(wide.contains("QUICK LAUNCH"), "wide:\n{wide}");
        assert!(wide.contains("QUOTAS"), "wide:\n{wide}");
        assert!(wide.contains("[P] Agents"), "wide:\n{wide}");
        assert!(wide.contains("[O] Orch & A2A"), "wide:\n{wide}");
        assert!(wide.contains("[C] CLI"), "wide:\n{wide}");
        assert!(wide.contains("Status line visible"), "wide:\n{wide}");

        // Sidebar fallback (32x30)
        let narrow = render_to_string(&mut app, 32, 30);
        assert!(!app.last_wide);
        assert!(narrow.contains("L  P  U  O  B"), "narrow:\n{narrow}");
        assert!(!narrow.contains("QUICK LAUNCH"), "narrow:\n{narrow}");

        // Stress-test viewports without panics (tiny 24x12, 120x35, 200x50)
        let _ = render_to_string(&mut app, 24, 12);
        let _ = render_to_string(&mut app, 120, 35);
        let _ = render_to_string(&mut app, 200, 50);

        // Forced sidebar stays narrow even at 140x40.
        app.force_sidebar = true;
        let forced = render_to_string(&mut app, 140, 40);
        assert!(!app.last_wide);
        assert!(forced.contains("L  P  U  O  B"), "forced:\n{forced}");
    }

    #[test]
    fn project_picker_switches_active_project_and_updates_workdir() {
        let base = std::env::temp_dir().join(format!("t0-tui-picker-{}", std::process::id()));
        let proj_a = base.join("alpha-proj");
        let proj_b = base.join("beta-proj");
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&proj_a).unwrap();
        std::fs::create_dir_all(&proj_b).unwrap();

        let mut cfg = test_config();
        cfg.projects = vec![
            proj_a.to_string_lossy().to_string(),
            proj_b.to_string_lossy().to_string(),
        ];

        let rec = Arc::new(RecordingBackend::default());
        let mut app = App::new(cfg, Box::new(SharedMock(rec)), proj_a.clone());
        app.tab = ActiveTab::Panes;
        let _ = render_to_string(&mut app, 140, 40);
        assert!(app.last_wide);

        // Press 'p' in wide Cockpit mode to open ProjectPicker.
        app.handle_key(KeyCode::Char('p'), KeyModifiers::NONE);
        assert!(matches!(app.overlay, InputOverlay::ProjectPicker { .. }));
        let overlay_render = render_to_string(&mut app, 140, 40);
        assert!(
            overlay_render.contains("Switch Project"),
            "overlay:\n{overlay_render}"
        );

        // Move down to beta-proj and press Enter.
        app.handle_key(KeyCode::Down, KeyModifiers::NONE);
        app.handle_key(KeyCode::Enter, KeyModifiers::NONE);
        assert!(matches!(app.overlay, InputOverlay::None));
        assert_eq!(app.dir_leaf(), "beta-proj");
        assert!(app.work_dir_changed);
        assert_eq!(app.status_msg, "Project: beta-proj");

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn command_palette_executes_command_and_refuses_nested_ui() {
        let rec = Arc::new(RecordingBackend::default());
        let mut app = App::new(test_config(), Box::new(SharedMock(rec)), PathBuf::from("."));
        let _ = render_to_string(&mut app, 140, 40);

        // 1. Refuse nested `ui` command cleanly.
        app.handle_key(KeyCode::Char(':'), KeyModifiers::NONE);
        assert!(matches!(app.overlay, InputOverlay::CommandPalette { .. }));
        for c in "ui".chars() {
            app.handle_key(KeyCode::Char(c), KeyModifiers::NONE);
        }
        app.handle_key(KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(app.tab, ActiveTab::Cli);
        assert_eq!(app.cli_ok, Some(false));
        assert!(
            app.cli_output.contains("refusing to run"),
            "cli_output={}",
            app.cli_output
        );

        // 2. Execute shell command via `!` prefix.
        app.handle_key(KeyCode::Char(':'), KeyModifiers::NONE);
        for c in "!echo cockpit-ok".chars() {
            app.handle_key(KeyCode::Char(c), KeyModifiers::NONE);
        }
        app.handle_key(KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(app.tab, ActiveTab::Cli);
        assert_eq!(app.cli_ok, Some(true));
        assert!(
            app.cli_output.contains("cockpit-ok"),
            "cli_output={}",
            app.cli_output
        );
        let rendered = render_to_string(&mut app, 140, 40);
        assert!(rendered.contains("cockpit-ok"), "rendered:\n{rendered}");
    }

    #[test]
    fn agents_view_toggles_terminal_and_chat_preview_and_sends_reply_and_approval() {
        let base = std::env::temp_dir().join(format!("t0-tui-agents-{}", std::process::id()));
        let claude_home = base.join("claude-home");
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&claude_home).unwrap();
        let session_file = claude_home.join("session.jsonl");
        std::fs::write(
            &session_file,
            r#"{"type":"user","message":{"content":"Check tests"}}
{"type":"assistant","message":{"content":[{"type":"text","text":"All 42 tests pass"}]}}
"#,
        )
        .unwrap();

        let store = Store::open_in_memory().unwrap();
        store
            .upsert_pane_state(
                "5",
                Some("claude-work"),
                Some("claude"),
                None,
                "waiting_approval",
                Some("Run cargo test"),
                Some(&session_file.to_string_lossy()),
            )
            .unwrap();

        let rec = Arc::new(RecordingBackend::default());
        *rec.pane_text.lock().unwrap() = "live terminal line 1\nlive terminal line 2".into();
        rec.panes.lock().unwrap().push(PaneInfo {
            pane_id: "5".into(),
            tab_id: "0".into(),
            window_id: "0".into(),
            title: "claude".into(),
            cwd: None,
            cols: 120,
            rows: 40,
            is_active: true,
            kind: PaneKind::Agent("claude".into()),
        });

        let mut cfg = test_config();
        cfg.profiles.push(ProfileConfig {
            key: "1".into(),
            group: "CLAUDE".into(),
            name: "claude-work".into(),
            provider: "claude".into(),
            shell_command: "claude".into(),
            spawn_args: vec!["claude".into()],
            home: Some(claude_home.to_string_lossy().to_string()),
            env: BTreeMap::new(),
            access_mode: AccessMode::Supervised,
        });

        let mut app = App::new(cfg, Box::new(SharedMock(rec.clone())), PathBuf::from("."));
        app.store = Some(store);
        app.tab = ActiveTab::Panes;
        app.refresh(false);

        let term_render = render_to_string(&mut app, 140, 40);
        assert!(
            term_render.contains("live terminal line 2"),
            "term_render:\n{term_render}"
        );

        // Toggle to confined Chat Transcript preview (`v`).
        app.handle_key(KeyCode::Char('v'), KeyModifiers::NONE);
        assert!(app.preview_chat);
        let chat_render = render_to_string(&mut app, 140, 40);
        assert!(
            chat_render.contains("you > Check tests"),
            "chat_render:\n{chat_render}"
        );
        assert!(
            chat_render.contains("ai  > All 42 tests pass"),
            "chat_render:\n{chat_render}"
        );

        // Send prompt (`i`), approve (`y`), verify `N` is blocked once `working`, then deny (`N`) when `waiting_approval`.
        app.handle_key(KeyCode::Char('i'), KeyModifiers::NONE);
        assert!(matches!(app.overlay, InputOverlay::SendPrompt { .. }));
        for c in "ship it".chars() {
            app.handle_key(KeyCode::Char(c), KeyModifiers::NONE);
        }
        app.handle_key(KeyCode::Enter, KeyModifiers::NONE);
        app.handle_key(KeyCode::Char('y'), KeyModifiers::NONE);
        app.handle_key(KeyCode::Char('N'), KeyModifiers::NONE);
        assert_eq!(app.status_msg, "No pending approval on pane #5");

        app.store
            .as_ref()
            .unwrap()
            .upsert_pane_state(
                "5",
                Some("claude-work"),
                Some("claude"),
                None,
                "waiting_approval",
                Some("Allow edit?"),
                Some(&session_file.to_string_lossy()),
            )
            .unwrap();
        app.refresh(false);
        app.handle_key(KeyCode::Char('N'), KeyModifiers::NONE);

        let sent = rec.sent.lock().unwrap();
        assert_eq!(sent.len(), 3);
        assert!(sent[0].starts_with("ship it"));
        assert_eq!(sent[1], "1\r");
        assert_eq!(sent[2], "n\r");

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn orch_view_diff_and_bots_view_selection_render_cleanly() {
        let base = std::env::temp_dir().join(format!("t0-tui-orchdiff-{}", std::process::id()));
        let repo = base.join("repo");
        let bots_dir = base.join("bots");
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(bots_dir.join("alpha-bot")).unwrap();
        std::fs::create_dir_all(bots_dir.join("beta-bot")).unwrap();
        std::fs::write(
            bots_dir.join("alpha-bot").join("bot.toml"),
            "name = \"alpha-bot\"\nprofile = \"codex\"\nenabled = true\n",
        )
        .unwrap();
        std::fs::write(
            bots_dir.join("beta-bot").join("bot.toml"),
            "name = \"beta-bot\"\nprofile = \"claude\"\nenabled = false\n",
        )
        .unwrap();

        // Initialize a real git repo with a modified tracked file so diff_worktree succeeds.
        for args in [
            vec!["init"],
            vec!["config", "user.email", "t0@example.com"],
            vec!["config", "user.name", "t0"],
        ] {
            let out = Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(&args)
                .output()
                .unwrap();
            assert!(out.status.success());
        }
        std::fs::write(repo.join("README.md"), "hello\n").unwrap();
        for args in [vec!["add", "."], vec!["commit", "-m", "init"]] {
            let out = Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(&args)
                .output()
                .unwrap();
            assert!(out.status.success());
        }
        std::fs::write(repo.join("README.md"), "hello\nworld\n").unwrap();

        let store = Store::open_in_memory().unwrap();
        store.create_run("r1", "Run 1", "Obj").unwrap();
        store
            .create_task("t1", "r1", "Task 1", "Spec", &[])
            .unwrap();
        store.claim_task_lease("t1", "d1", 600).unwrap();
        store
            .record_dispatch(&DispatchRecord {
                id: "d1".into(),
                task_id: "t1".into(),
                pane_id: Some("9".into()),
                profile: "codex".into(),
                worktree_path: Some(repo.to_string_lossy().to_string()),
                branch: Some("t0/d1".into()),
                status: "running".into(),
                started_at: 1,
                finished_at: None,
                parent_dispatch_id: None,
                access_mode: Some("supervised".into()),
            })
            .unwrap();
        store
            .create_gate(
                "g1",
                "r1",
                Some("t1"),
                "Deploy?",
                &["ship".into(), "hold".into()],
            )
            .unwrap();

        let rec = Arc::new(RecordingBackend::default());
        let mut app = App::new(test_config(), Box::new(SharedMock(rec)), repo.clone());
        app.store = Some(store);
        app.bots_dir = bots_dir;
        app.tab = ActiveTab::Orch;
        app.refresh(false);

        let _ = render_to_string(&mut app, 120, 35);

        // Open DiffViewer (`v`), scroll, render, close (`Esc`).
        app.handle_key(KeyCode::Char('v'), KeyModifiers::NONE);
        assert!(matches!(app.overlay, InputOverlay::DiffViewer { .. }));
        app.handle_key(KeyCode::Char('j'), KeyModifiers::NONE);
        let diff_render = render_to_string(&mut app, 120, 35);
        assert!(
            diff_render.contains("+world"),
            "diff_render:\n{diff_render}"
        );
        app.handle_key(KeyCode::Esc, KeyModifiers::NONE);
        assert!(matches!(app.overlay, InputOverlay::None));

        // Resolve gate (`G`) via explicit GateConfirm overlay: Esc cancels, j+Enter picks "hold".
        app.handle_key(KeyCode::Char('G'), KeyModifiers::NONE);
        assert!(matches!(app.overlay, InputOverlay::GateConfirm { .. }));
        let gate_render = render_to_string(&mut app, 120, 35);
        assert!(gate_render.contains("Deploy?"), "gate:\n{gate_render}");
        assert!(gate_render.contains("hold"), "gate:\n{gate_render}");
        app.handle_key(KeyCode::Esc, KeyModifiers::NONE);
        assert!(matches!(app.overlay, InputOverlay::None));
        assert!(app.gates.iter().all(|g| g.resolution.is_none()));

        app.handle_key(KeyCode::Char('G'), KeyModifiers::NONE);
        app.handle_key(KeyCode::Char('j'), KeyModifiers::NONE);
        app.handle_key(KeyCode::Enter, KeyModifiers::NONE);
        assert!(matches!(app.overlay, InputOverlay::None));
        assert_eq!(app.gates[0].resolution.as_deref(), Some("hold"));

        // Switch to Bots view and test selection.
        app.handle_key(KeyCode::Char('B'), KeyModifiers::NONE);
        assert_eq!(app.tab, ActiveTab::Bots);
        assert_eq!(app.selected_bot_idx, 0);
        app.handle_key(KeyCode::Char('j'), KeyModifiers::NONE);
        assert_eq!(app.selected_bot_idx, 1);
        let bots_render = render_to_string(&mut app, 120, 35);
        assert!(
            bots_render.contains("> beta-bot"),
            "bots_render:\n{bots_render}"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn gate_empty_options_refuses_and_fanout_requires_active_run_and_confirm() {
        let store = Store::open_in_memory().unwrap();
        store.create_run("r_done", "Done Run", "Obj").unwrap();
        store
            .create_gate("g_empty", "r_done", None, "Empty?", &[])
            .unwrap();

        let mut cfg = test_config();
        cfg.profiles.push(ProfileConfig {
            key: "1".into(),
            group: "CODEX".into(),
            name: "codex-plus".into(),
            provider: "codex".into(),
            shell_command: "codex".into(),
            spawn_args: vec!["codex".into()],
            home: None,
            env: BTreeMap::new(),
            access_mode: AccessMode::Supervised,
        });

        let rec = Arc::new(RecordingBackend::default());
        let mut app = App::new(cfg, Box::new(SharedMock(rec)), PathBuf::from("."));
        app.store = Some(store);
        app.tab = ActiveTab::Orch;
        app.refresh(false);
        app.runs[0].status = "completed".into();

        // H2: empty options never invents "approve".
        app.handle_key(KeyCode::Char('G'), KeyModifiers::NONE);
        assert!(matches!(app.overlay, InputOverlay::None));
        assert_eq!(app.status_msg, "Gate has no declared options");
        assert!(app.gates[0].resolution.is_none());

        // H4: F requires status == "active".
        app.handle_key(KeyCode::Char('F'), KeyModifiers::NONE);
        assert!(matches!(app.overlay, InputOverlay::None));
        assert_eq!(app.status_msg, "No active orchestration run");

        // Create an active run with its own open gate and verify G prefers the active run's gate.
        {
            let s = app.store.as_ref().unwrap();
            s.create_run("r_active", "Active Run", "Obj").unwrap();
            s.create_gate(
                "g_active",
                "r_active",
                None,
                "Active gate?",
                &["yes".into()],
            )
            .unwrap();
        }
        app.refresh(false);
        if let Some(done_run) = app.runs.iter_mut().find(|r| r.id == "r_done") {
            done_run.status = "completed".into();
        }
        app.handle_key(KeyCode::Char('G'), KeyModifiers::NONE);
        assert!(matches!(
            app.overlay,
            InputOverlay::GateConfirm { ref gate_id, ref run_id, .. }
                if gate_id == "g_active" && run_id == "r_active"
        ));
        app.handle_key(KeyCode::Esc, KeyModifiers::NONE);

        // Verify F opens FanoutConfirm, Esc cancels, Enter runs fanout.
        app.handle_key(KeyCode::Char('F'), KeyModifiers::NONE);
        assert!(matches!(app.overlay, InputOverlay::FanoutConfirm { .. }));
        let fan_render = render_to_string(&mut app, 120, 35);
        assert!(fan_render.contains("r_active"), "fan:\n{fan_render}");
        assert!(fan_render.contains("codex-plus"), "fan:\n{fan_render}");
        assert!(fan_render.contains("max 4"), "fan:\n{fan_render}");
        app.handle_key(KeyCode::Esc, KeyModifiers::NONE);
        assert!(matches!(app.overlay, InputOverlay::None));
        assert_eq!(app.status_msg, "Cancelled");

        app.handle_key(KeyCode::Char('F'), KeyModifiers::NONE);
        app.handle_key(KeyCode::Enter, KeyModifiers::NONE);
        assert!(matches!(app.overlay, InputOverlay::None));
        assert!(
            app.status_msg.contains("Fanout spawned 0 worker"),
            "status={}",
            app.status_msg
        );
    }

    #[test]
    fn orch_reply_captures_exact_ask_id_without_drifting_to_newer_ask() {
        let store = Store::open_in_memory().unwrap();
        store.create_run("r1", "Run 1", "Obj").unwrap();
        store
            .create_task("t1", "r1", "Task 1", "Spec", &[])
            .unwrap();
        let ask1 = store
            .post_message("r1", Some("t1"), "ask", "First question?", None, None)
            .unwrap();

        let rec = Arc::new(RecordingBackend::default());
        let mut app = App::new(test_config(), Box::new(SharedMock(rec)), PathBuf::from("."));
        app.store = Some(store);
        app.tab = ActiveTab::Orch;
        app.refresh(false);

        app.handle_key(KeyCode::Char('i'), KeyModifiers::NONE);
        assert!(matches!(
            app.overlay,
            InputOverlay::SendPrompt {
                reply_to: Some(id),
                ..
            } if id == ask1
        ));

        // A second ask arrives before user submits their reply.
        let ask2 = app
            .store
            .as_ref()
            .unwrap()
            .post_message("r1", Some("t1"), "ask", "Second question?", None, None)
            .unwrap();
        assert_ne!(ask1, ask2);

        for c in "answer one".chars() {
            app.handle_key(KeyCode::Char(c), KeyModifiers::NONE);
        }
        app.handle_key(KeyCode::Enter, KeyModifiers::NONE);

        let msgs = app
            .store
            .as_ref()
            .unwrap()
            .list_messages("r1", false)
            .unwrap();
        let reply = msgs.iter().find(|m| m.kind == "reply").unwrap();
        assert_eq!(reply.reply_to, Some(ask1));
        assert!(msgs.iter().find(|m| m.id == ask1).unwrap().consumed);
        assert!(!msgs.iter().find(|m| m.id == ask2).unwrap().consumed);
    }

    #[test]
    fn approval_rejects_idle_shell_and_disappeared_pane_clears_selection() {
        let rec = Arc::new(RecordingBackend::default());
        {
            let mut panes = rec.panes.lock().unwrap();
            panes.push(PaneInfo {
                pane_id: "1".into(),
                tab_id: "0".into(),
                window_id: "0".into(),
                title: "pwsh".into(),
                cwd: None,
                cols: 80,
                rows: 24,
                is_active: true,
                kind: PaneKind::IdleShell,
            });
            panes.push(PaneInfo {
                pane_id: "2".into(),
                tab_id: "0".into(),
                window_id: "0".into(),
                title: "codex".into(),
                cwd: None,
                cols: 80,
                rows: 24,
                is_active: false,
                kind: PaneKind::Agent("codex".into()),
            });
        }

        let mut app = App::new(
            test_config(),
            Box::new(SharedMock(rec.clone())),
            PathBuf::from("."),
        );
        app.tab = ActiveTab::Panes;

        // Index 0 is IdleShell ("1"): pressing 'y' or 'N' must be refused.
        assert_eq!(app.selected_pane_id.as_deref(), Some("1"));
        app.handle_key(KeyCode::Char('y'), KeyModifiers::NONE);
        assert_eq!(app.status_msg, "No pending approval on pane #1");
        app.handle_key(KeyCode::Char('N'), KeyModifiers::NONE);
        assert_eq!(app.status_msg, "No pending approval on pane #1");
        assert!(rec.sent.lock().unwrap().is_empty());

        // Remove selected pane "1" while "2" remains: selection must clear, NOT jump to "2".
        rec.panes.lock().unwrap().retain(|p| p.pane_id != "1");
        app.refresh(false);
        assert_eq!(app.selected_pane_id, None);
        assert_eq!(app.pane_state.selected(), None);
        // Subsequent refresh keeps selection cleared until user picks a pane.
        app.refresh(false);
        assert_eq!(app.selected_pane_id, None);
        assert_eq!(app.pane_state.selected(), None);
    }

    #[test]
    fn change_dir_surfaces_save_error_and_bots_view_scrolls_past_eight_in_sidebar() {
        let base = std::env::temp_dir().join(format!("t0-tui-m5m7-{}", std::process::id()));
        let target_dir = base.join("proj-ok");
        let cfg_is_dir = base.join("not-a-file-config");
        let bots_dir = base.join("bots");
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&target_dir).unwrap();
        std::fs::create_dir_all(&cfg_is_dir).unwrap();
        for idx in 0..11 {
            let name = format!("bot-{idx:02}");
            std::fs::create_dir_all(bots_dir.join(&name)).unwrap();
            std::fs::write(
                bots_dir.join(&name).join("bot.toml"),
                format!("name = \"{name}\"\nprofile = \"codex\"\nenabled = true\n"),
            )
            .unwrap();
        }

        let rec = Arc::new(RecordingBackend::default());
        let mut app = App::new(test_config(), Box::new(SharedMock(rec)), base.clone());
        app.config_path = Some(cfg_is_dir);
        app.bots_dir = bots_dir;
        app.refresh(false);

        // M5: ChangeDir must report save error instead of claiming clean success.
        app.overlay = InputOverlay::ChangeDir {
            buf: target_dir.to_string_lossy().to_string(),
        };
        app.handle_key(KeyCode::Enter, KeyModifiers::NONE);
        assert!(
            app.status_msg.starts_with("Err saving project"),
            "status_msg={}",
            app.status_msg
        );

        // M7: Bots view scrolls past index 8 and highlights selection in Sidebar mode too.
        app.tab = ActiveTab::Bots;
        for _ in 0..10 {
            app.handle_key(KeyCode::Char('j'), KeyModifiers::NONE);
        }
        assert_eq!(app.selected_bot_idx, 10);
        let sidebar = render_to_string(&mut app, 44, 24);
        assert!(!app.last_wide);
        assert!(sidebar.contains("> bot-10"), "sidebar:\n{sidebar}");

        let _ = std::fs::remove_dir_all(&base);
    }
}
