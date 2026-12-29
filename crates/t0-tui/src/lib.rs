pub mod actions;
pub mod background;
pub mod diff;
pub mod palette;
pub mod projects;
mod render;

pub use background::PairingProvider;

use anyhow::Result;
use background::{BackgroundWorker, BgJob, BgOutput, BgTask, PendingBgJob};
use crossterm::{
    event::{
        self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEventKind, KeyModifiers,
        MouseButton, MouseEvent, MouseEventKind,
    },
    execute,
    terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode},
};
use palette::{PaletteAction, PaletteMode, PaletteState};
use projects::ProjectEntry;
use ratatui::{
    Frame, Terminal,
    backend::CrosstermBackend,
    layout::{Position, Rect},
    style::Color,
    widgets::ListState,
};
use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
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
pub enum ActiveTab {
    Launch,
    Panes,
    Usage,
    Orch,
    Bots,
    Cli,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Focus {
    Projects,
    Panes,
    Tabs,
    Center,
    Preview,
    QuickLaunch,
    Quotas,
    Bots,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HitTarget {
    Project(usize),
    Pane(usize),
    Tab(ActiveTab),
    CenterPane(usize),
    Bot(usize),
    Profile(usize),
    Shell(usize),
    SplitRight,
    SplitDown,
    NewTab,
    ToggleMode,
    ToggleAccess,
    ToggleZoom,
    OpenPalette,
    ToggleGuide,
}

#[derive(Debug, Default, Clone)]
pub struct LayoutRects {
    pub regions: Vec<(Rect, Focus)>,
    pub targets: Vec<(Rect, HitTarget)>,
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

#[derive(Debug, Clone)]
pub(crate) struct DiffViewerState {
    pub dispatch_id: String,
    pub title: String,
    pub status_short: String,
    pub lines: Vec<diff::DiffLine>,
    pub truncated: bool,
    pub cursor: usize,
    pub scroll: u16,
}

#[derive(Debug, Clone)]
pub(crate) struct DiffCommentState {
    pub dispatch_id: String,
    pub file_path: String,
    pub line_num: Option<i64>,
    pub deleted_old_line: Option<i64>,
    pub severity_idx: usize,
    pub send_to_pane: bool,
    pub body: String,
    pub focused_field: usize,
    pub error: Option<String>,
    pub return_to: Box<DiffViewerState>,
}

#[derive(Debug, Clone)]
pub(crate) struct NewAgentState {
    pub profile_idx: usize,
    pub access_mode: AccessMode,
    pub model: String,
    pub prompt: String,
    pub dir: String,
    pub focused_field: usize,
    pub confirm_full_access: bool,
    pub error: Option<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct NewReviewLoopState {
    pub run_id: String,
    pub name: String,
    pub spec: String,
    pub rounds: u32,
    pub focused_field: usize,
    pub error: Option<String>,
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
    CommandPalette(PaletteState),
    DiffViewer(DiffViewerState),
    DiffComment(DiffCommentState),
    NewAgent(NewAgentState),
    NewReviewLoop(NewReviewLoopState),
    QrPairing {
        qr: String,
        addr: String,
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

#[derive(Debug, Clone, PartialEq, Eq)]
enum ClickIdentity {
    Project(PathBuf),
    Pane(String),
    Bot(String),
    Target(HitTarget),
}

#[derive(Debug, Clone)]
enum PendingDraft {
    Comment(DiffCommentState),
    ReviewLoop(NewReviewLoopState),
}

pub struct App {
    cfg: T0Config,
    config_path: Option<PathBuf>,
    backend: Arc<dyn TerminalBackend>,
    store: Option<Arc<Store>>,
    pairing_provider: Option<PairingProvider>,
    work_dir: PathBuf,
    work_dir_changed: bool,
    branch: Option<String>,
    ts_ip: Option<String>,
    mode: LaunchMode,
    access_mode: AccessMode,
    tab: ActiveTab,
    focus: Focus,
    zoom_center: bool,
    mouse_enabled: bool,
    interactive_terminal: bool,
    layout_rects: LayoutRects,
    last_click: Option<(Instant, ClickIdentity)>,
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
    preview_scroll: u16,
    preview_text: String,
    preview_chat_lines: Vec<String>,
    cli_last_cmd: String,
    cli_output: String,
    cli_ok: Option<bool>,
    cli_scroll: u16,
    selected_bot_idx: usize,
    filter_project_only: bool,
    status_msg: String,
    status_is_error: bool,
    overlay: InputOverlay,
    onboarded_path: Option<PathBuf>,
    last_refresh: Instant,
    bg_worker: Option<BackgroundWorker>,
    pending: Option<PendingBgJob>,
    pending_diff_hint: Option<String>,
    pending_draft: Option<PendingDraft>,
}

impl Drop for App {
    fn drop(&mut self) {
        if let Some(ref mut worker) = self.bg_worker {
            worker.shutdown();
        }
    }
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
            Store::open(&db_path).ok().map(Arc::new)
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
            backend: Arc::from(backend),
            store,
            pairing_provider: None,
            work_dir,
            work_dir_changed: false,
            branch,
            ts_ip,
            mode,
            access_mode,
            tab: ActiveTab::Launch,
            focus: Focus::Center,
            zoom_center: false,
            mouse_enabled: true,
            interactive_terminal: false,
            layout_rects: LayoutRects::default(),
            last_click: None,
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
            preview_scroll: 0,
            preview_text: String::new(),
            preview_chat_lines: Vec::new(),
            cli_last_cmd: String::new(),
            cli_output: String::new(),
            cli_ok: None,
            cli_scroll: 0,
            selected_bot_idx: 0,
            filter_project_only: false,
            status_msg: String::new(),
            status_is_error: false,
            overlay,
            onboarded_path,
            last_refresh: Instant::now() - Duration::from_secs(10),
            bg_worker: Some(BackgroundWorker::spawn()),
            pending: None,
            pending_diff_hint: None,
            pending_draft: None,
        };
        app.refresh(false);
        app
    }

    fn set_status(&mut self, msg: impl Into<String>, is_error: bool) {
        self.status_msg = msg.into();
        self.status_is_error = is_error;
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
                actions::load_pane_chat(self.store.as_deref(), &self.cfg, &pane.pane_id);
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
            self.set_status("No pane selected", true);
            return;
        };
        if matches!(sel.kind, PaneKind::IdleShell | PaneKind::Sidebar) {
            self.set_status(
                format!("No pending approval on pane #{}", sel.pane_id),
                false,
            );
            return;
        }
        if let Some(st) = self.pane_states.get(&sel.pane_id)
            && st.state != "waiting_approval"
        {
            self.set_status(
                format!("No pending approval on pane #{}", sel.pane_id),
                false,
            );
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
                let msg = if allow {
                    format!("Approved #{}", sel.pane_id)
                } else {
                    format!("Denied #{}", sel.pane_id)
                };
                self.set_status(msg, false);
                self.refresh(false);
            }
            Err(e) => {
                let verb = if allow { "Approve" } else { "Deny" };
                self.set_status(format!("{verb} err: {e}"), true);
            }
        }
    }

    pub(crate) fn key_owned_by_launcher(&self, ch: char) -> bool {
        let key = ch.to_ascii_lowercase().to_string();
        self.cfg
            .profiles
            .iter()
            .any(|p| p.key.eq_ignore_ascii_case(&key))
            || self
                .cfg
                .shells
                .iter()
                .any(|s| s.key.eq_ignore_ascii_case(&key))
    }

    fn cycle_focus(&mut self, reverse: bool) {
        let order: Vec<Focus> = if self.tab == ActiveTab::Panes {
            vec![
                Focus::Projects,
                Focus::Panes,
                Focus::Center,
                Focus::Preview,
                Focus::QuickLaunch,
                Focus::Quotas,
            ]
        } else if self.tab == ActiveTab::Bots {
            vec![
                Focus::Projects,
                Focus::Panes,
                Focus::Bots,
                Focus::QuickLaunch,
                Focus::Quotas,
            ]
        } else {
            vec![
                Focus::Projects,
                Focus::Panes,
                Focus::Center,
                Focus::QuickLaunch,
                Focus::Quotas,
            ]
        };
        let pos = order.iter().position(|f| *f == self.focus).unwrap_or(0);
        let next = if reverse {
            if pos == 0 { order.len() - 1 } else { pos - 1 }
        } else {
            (pos + 1) % order.len()
        };
        self.focus = order[next];
    }

    fn submit_bg_job(&mut self, job: BgJob) -> std::result::Result<(), String> {
        if self.pending.is_some() {
            let msg = "Busy: wait for current background action".to_string();
            self.set_status(msg.clone(), true);
            return Err(msg);
        }
        let Some(ref worker) = self.bg_worker else {
            let msg = "background worker unavailable".to_string();
            self.set_status(format!("Err: {msg}"), true);
            return Err(msg);
        };
        let label = job.label();
        let task = BgTask {
            job,
            work_dir: self.work_dir.clone(),
            config_path: self.config_path.clone(),
            db_path: expand_tilde(&self.cfg.general.db_path),
            store: self.store.clone(),
            backend: Arc::clone(&self.backend),
            pairing_provider: self.pairing_provider.clone(),
        };
        match worker.submit(task) {
            Ok(()) => {
                self.pending = Some(PendingBgJob {
                    label: label.clone(),
                    started: Instant::now(),
                });
                self.set_status(label, false);
                Ok(())
            }
            Err(e) => {
                self.pending_diff_hint = None;
                let msg = e.to_string();
                self.set_status(format!("Err: {msg}"), true);
                Err(msg)
            }
        }
    }

    fn restore_pending_draft_on_error(&mut self, err_msg: String) {
        if let Some(draft) = self.pending_draft.take()
            && matches!(
                self.overlay,
                InputOverlay::None | InputOverlay::DiffViewer(_)
            )
        {
            match draft {
                PendingDraft::Comment(mut dc) => {
                    dc.error = Some(err_msg);
                    self.overlay = InputOverlay::DiffComment(dc);
                }
                PendingDraft::ReviewLoop(mut rl) => {
                    rl.error = Some(err_msg);
                    self.overlay = InputOverlay::NewReviewLoop(rl);
                }
            }
        }
    }

    pub fn drain_bg_results(&mut self) {
        let Some(ref worker) = self.bg_worker else {
            return;
        };
        let (results, disconnected) = worker.drain_results();
        for res in results {
            self.pending = None;
            match res.outcome {
                Ok(BgOutput::Command {
                    label,
                    ok,
                    output,
                    switch_to_cli,
                }) => {
                    self.pending_draft = None;
                    self.cli_last_cmd = label.clone();
                    self.cli_ok = Some(ok);
                    self.cli_output = if output.trim().is_empty() {
                        "(no output)".to_string()
                    } else {
                        output
                    };
                    self.cli_scroll = 0;
                    if switch_to_cli {
                        self.tab = ActiveTab::Cli;
                    }
                    if ok {
                        self.set_status(format!("OK: {label}"), false);
                    } else {
                        self.set_status(format!("ERR: {label}"), true);
                    }
                    self.refresh(true);
                }
                Ok(BgOutput::Diff {
                    dispatch_id,
                    payload,
                }) => {
                    self.pending_draft = None;
                    let title = self
                        .pending_diff_hint
                        .take()
                        .unwrap_or_else(|| format!("Diff {dispatch_id}"));
                    if matches!(self.overlay, InputOverlay::None) {
                        let lines = diff::parse_unified_diff(&payload.diff);
                        self.overlay = InputOverlay::DiffViewer(DiffViewerState {
                            dispatch_id,
                            title,
                            status_short: payload.status_short,
                            lines,
                            truncated: payload.truncated,
                            cursor: 0,
                            scroll: 0,
                        });
                    } else {
                        self.set_status("Diff ready (press v in Orch)", false);
                    }
                }
                Ok(BgOutput::Pairing(display)) => {
                    self.pending_draft = None;
                    if matches!(self.overlay, InputOverlay::None) {
                        self.set_status(format!("Pairing QR ready ({})", display.addr), false);
                        self.overlay = InputOverlay::QrPairing {
                            qr: display.qr,
                            addr: display.addr,
                        };
                    } else {
                        self.set_status("Pairing ready (press Q)", false);
                    }
                }
                Ok(BgOutput::ReviewCreated { count }) => {
                    self.pending_draft = None;
                    self.set_status(format!("Created review loop ({count} tasks)"), false);
                    self.refresh(false);
                }
                Ok(BgOutput::CommentSaved { delivered }) => {
                    self.pending_draft = None;
                    let msg = if delivered {
                        "Review comment saved & sent to agent"
                    } else {
                        "Review comment saved"
                    };
                    self.set_status(msg, false);
                    self.refresh(false);
                }
                Ok(BgOutput::UsageRefreshed) => {
                    self.pending_draft = None;
                    self.cli_last_cmd = "t0 usage --quotas".into();
                    self.cli_ok = Some(true);
                    self.refresh(true);
                    self.set_status("Quotas refreshed", false);
                }
                Err(e) => {
                    self.pending_diff_hint = None;
                    let err_str = e.to_string();
                    let is_cmd = res.label.starts_with("t0 ") || res.label.starts_with('!');
                    if is_cmd {
                        self.cli_last_cmd = res.label;
                        self.cli_ok = Some(false);
                        self.cli_output = format!("Error: {err_str}");
                        self.cli_scroll = 0;
                        self.tab = ActiveTab::Cli;
                    }
                    self.set_status(format!("Err: {err_str}"), true);
                    self.restore_pending_draft_on_error(err_str);
                }
            }
        }
        if disconnected && self.pending.is_some() {
            self.pending = None;
            self.pending_diff_hint = None;
            self.set_status("Err: background worker disconnected", true);
            self.restore_pending_draft_on_error("background worker disconnected".into());
        }
    }

    #[cfg(test)]
    pub(crate) fn drain_bg_results_blocking(&mut self) {
        let deadline = Instant::now() + Duration::from_secs(15);
        while self.pending.is_some() && Instant::now() < deadline {
            self.drain_bg_results();
            if self.pending.is_some() {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        self.drain_bg_results();
    }

    fn execute_palette_input(&mut self, raw: &str) {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return;
        }
        if let Some(rest) = trimmed.strip_prefix('!') {
            self.execute_shell_input(rest);
        } else {
            self.execute_t0_input(trimmed);
        }
    }

    fn execute_t0_input(&mut self, raw: &str) {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return;
        }
        let stripped = trimmed
            .strip_prefix("t0 ")
            .or_else(|| trimmed.strip_prefix("t0\t"))
            .unwrap_or(trimmed);
        match actions::split_argv(stripped) {
            Ok(args) => {
                if args.len() == 1 && args[0].eq_ignore_ascii_case("pair") {
                    let _ = self.submit_bg_job(BgJob::Pair);
                    return;
                }
                self.cli_last_cmd = format!("t0 {stripped}");
                let _ = self.submit_bg_job(BgJob::Cli { args });
            }
            Err(e) => {
                self.cli_last_cmd = format!("t0 {stripped}");
                self.cli_scroll = 0;
                self.tab = ActiveTab::Cli;
                self.cli_ok = Some(false);
                self.cli_output = format!("Error: {e}");
                self.set_status(format!("Err: {e}"), true);
            }
        }
    }

    fn execute_shell_input(&mut self, raw: &str) {
        let shell_cmd = raw.trim();
        if shell_cmd.is_empty() {
            self.set_status("Empty shell command", false);
            return;
        }
        self.cli_last_cmd = format!("!{shell_cmd}");
        let _ = self.submit_bg_job(BgJob::Shell {
            command: shell_cmd.to_string(),
        });
    }

    fn open_new_agent_modal(&mut self) {
        if self.cfg.profiles.is_empty() {
            self.set_status("No configured profile", true);
            return;
        }
        self.overlay = InputOverlay::NewAgent(NewAgentState {
            profile_idx: 0,
            access_mode: self.access_mode,
            model: String::new(),
            prompt: String::new(),
            dir: self.work_dir.to_string_lossy().to_string(),
            focused_field: 0,
            confirm_full_access: false,
            error: None,
        });
    }

    fn open_new_review_loop_modal(&mut self) {
        let active_rid = self
            .runs
            .iter()
            .find(|r| r.status == "active")
            .map(|r| r.id.clone());
        let Some(run_id) = active_rid else {
            self.set_status("No active orchestration run", false);
            return;
        };
        if self.store.is_none() {
            self.set_status("Store unavailable", true);
            return;
        }
        self.overlay = InputOverlay::NewReviewLoop(NewReviewLoopState {
            run_id,
            name: String::new(),
            spec: String::new(),
            rounds: 1,
            focused_field: 0,
            error: None,
        });
    }

    fn open_orch_diff(&mut self) {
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
        let Some(d) = target else {
            self.set_status("No dispatch with worktree", false);
            return;
        };
        self.pending_diff_hint = Some(format!(
            "Diff {} ({})",
            d.id,
            d.branch.as_deref().unwrap_or("-")
        ));
        let _ = self.submit_bg_job(BgJob::Diff { dispatch_id: d.id });
    }

    fn toggle_zoom(&mut self) {
        self.zoom_center = !self.zoom_center;
        let msg = if self.zoom_center {
            if self.last_wide {
                "Zoom: ON"
            } else {
                "Zoom: ON (suspended in narrow mode)"
            }
        } else {
            "Zoom: OFF"
        };
        self.set_status(msg, false);
    }

    fn toggle_mouse_capture(&mut self) {
        self.mouse_enabled = !self.mouse_enabled;
        if self.interactive_terminal {
            let mut stdout = io::stdout();
            if self.mouse_enabled {
                let _ = execute!(stdout, EnableMouseCapture);
            } else {
                let _ = execute!(stdout, DisableMouseCapture);
            }
        }
        let msg = if self.mouse_enabled {
            "Mouse capture: ON"
        } else {
            "Mouse capture: OFF (terminal drag-select active)"
        };
        self.set_status(msg, false);
    }

    fn launch_profile_by_index(&mut self, idx: usize) {
        if let Some(prof) = self.cfg.profiles.get(idx).cloned() {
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
        }
    }

    fn launch_shell_by_index(&mut self, idx: usize) {
        if let Some(sh) = self.cfg.shells.get(idx).cloned() {
            let mode = self.mode;
            self.do_launch(
                &sh.name,
                &sh.shell_command,
                &sh.spawn_args,
                ForceLayout::UseMode(mode),
            );
        }
    }

    fn execute_palette_action(&mut self, action: PaletteAction, query_fallback: &str) -> bool {
        match action {
            PaletteAction::Launch => {
                self.tab = ActiveTab::Launch;
                self.focus = Focus::Center;
                self.refresh(false);
            }
            PaletteAction::Agents => {
                self.tab = ActiveTab::Panes;
                self.focus = Focus::Center;
                self.refresh(false);
            }
            PaletteAction::Orch => {
                self.tab = ActiveTab::Orch;
                self.focus = Focus::Center;
                self.refresh(false);
            }
            PaletteAction::Bots => {
                self.tab = ActiveTab::Bots;
                self.focus = Focus::Bots;
                self.refresh(false);
            }
            PaletteAction::Usage => {
                self.tab = ActiveTab::Usage;
                self.focus = Focus::Center;
                self.refresh(false);
            }
            PaletteAction::Cli => {
                self.tab = ActiveTab::Cli;
                self.focus = Focus::Center;
                self.refresh(false);
            }
            PaletteAction::SwitchProject => {
                let selected = self.current_project_index();
                self.overlay = InputOverlay::ProjectPicker { selected };
            }
            PaletteAction::ChangeDir => {
                self.overlay = InputOverlay::ChangeDir {
                    buf: self.work_dir.to_string_lossy().to_string(),
                };
            }
            PaletteAction::AdoptPaneDir => {
                self.adopt_selected_pane_dir();
            }
            PaletteAction::ToggleProjectFilter => {
                self.filter_project_only = !self.filter_project_only;
                self.sync_pane_selection();
                self.refresh_preview();
                let msg = if self.filter_project_only {
                    "Filter: current project"
                } else {
                    "Filter: all panes"
                };
                self.set_status(msg, false);
            }
            PaletteAction::Profile(idx) => self.launch_profile_by_index(idx),
            PaletteAction::Shell(idx) => self.launch_shell_by_index(idx),
            PaletteAction::SplitRight => {
                let args = self.default_shell_spawn();
                self.do_launch("Shell (Right)", "", &args, ForceLayout::SplitRight);
            }
            PaletteAction::SplitDown => {
                let args = self.default_shell_spawn();
                self.do_launch("Shell (Down)", "", &args, ForceLayout::SplitDown);
            }
            PaletteAction::NewTab => {
                let args = self.default_shell_spawn();
                self.do_launch("Shell (Tab)", "", &args, ForceLayout::Tab);
            }
            PaletteAction::CycleLayout => {
                self.mode = self.mode.next();
                self.set_status(format!("Mode: {}", self.mode.label()), false);
            }
            PaletteAction::CycleAccess => {
                self.access_mode = self.access_mode.next();
                self.set_status(format!("Access: {}", self.access_mode.label()), false);
            }
            PaletteAction::NewAgent => self.open_new_agent_modal(),
            PaletteAction::FocusPane => {
                if let Some(sel) = self.selected_work_pane() {
                    match self.backend.focus_pane(&sel.pane_id) {
                        Ok(()) => self.set_status(format!("Focused pane #{}", sel.pane_id), false),
                        Err(e) => self.set_status(format!("Focus err: {e}"), true),
                    }
                } else {
                    self.set_status("No pane selected", true);
                }
            }
            PaletteAction::SendMessage => {
                if let Some(sel) = self.selected_work_pane() {
                    self.overlay = InputOverlay::SendPrompt {
                        pane_id: Some(sel.pane_id),
                        run_id: None,
                        reply_to: None,
                        buf: String::new(),
                    };
                } else {
                    self.set_status("No pane selected", true);
                }
            }
            PaletteAction::TogglePreview => {
                self.preview_chat = !self.preview_chat;
                self.preview_scroll = 0;
                self.refresh_preview();
                let msg = if self.preview_chat {
                    "Preview: Chat"
                } else {
                    "Preview: Terminal"
                };
                self.set_status(msg, false);
            }
            PaletteAction::Approve => self.handle_pane_approval(true),
            PaletteAction::Deny => self.handle_pane_approval(false),
            PaletteAction::KillPane => {
                if let Some(sel) = self.selected_work_pane() {
                    match self.backend.kill_pane(&sel.pane_id) {
                        Ok(()) => {
                            self.set_status(format!("Closed pane #{}", sel.pane_id), false);
                            self.refresh(false);
                        }
                        Err(e) => self.set_status(format!("Kill err: {e}"), true),
                    }
                } else {
                    self.set_status("No pane selected", true);
                }
            }
            PaletteAction::ReplyAsk => self.open_orch_reply_modal(),
            PaletteAction::OpenDiff => self.open_orch_diff(),
            PaletteAction::ResolveGate => self.open_orch_gate_modal(),
            PaletteAction::Fanout => self.open_orch_fanout_modal(),
            PaletteAction::NewReviewLoop => self.open_new_review_loop_modal(),
            PaletteAction::RunBot => {
                if let Some(bot) = self.bots.get(self.selected_bot_idx).cloned() {
                    self.cli_last_cmd = format!("t0 bot run {}", bot.name);
                    let _ = self.submit_bg_job(BgJob::Bot { name: bot.name });
                } else {
                    self.set_status("No bot selected", true);
                }
            }
            PaletteAction::RefreshQuotas => {
                let _ = self.submit_bg_job(BgJob::Quotas);
            }
            PaletteAction::ToggleZoom => self.toggle_zoom(),
            PaletteAction::ToggleMouse => self.toggle_mouse_capture(),
            PaletteAction::MobileQr => {
                let _ = self.submit_bg_job(BgJob::Pair);
            }
            PaletteAction::Refresh => {
                self.refresh(true);
                self.set_status("Refreshed", false);
            }
            PaletteAction::OpenGuide => {
                self.overlay = InputOverlay::Onboarding { page: 0 };
            }
            PaletteAction::Quit => return true,
            PaletteAction::OpenT0Editor => {
                self.overlay = InputOverlay::CommandPalette(PaletteState::new(PaletteMode::T0));
            }
            PaletteAction::RunT0Query => {
                if query_fallback.trim().is_empty() {
                    self.overlay = InputOverlay::CommandPalette(PaletteState::new(PaletteMode::T0));
                } else {
                    self.execute_t0_input(query_fallback);
                }
            }
            PaletteAction::RunShellCmd => {
                self.overlay = InputOverlay::CommandPalette(PaletteState::new(PaletteMode::Shell));
            }
        }
        false
    }

    fn adopt_selected_pane_dir(&mut self) {
        if let Some(sel) = self.selected_work_pane() {
            if let Some(raw) = sel.cwd.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                let resolved = expand_tilde(raw);
                if resolved.is_dir() {
                    self.work_dir = resolved.canonicalize().unwrap_or(resolved);
                    self.work_dir_changed = true;
                    self.branch = git_branch(&self.work_dir);
                    self.refresh(true);
                    self.set_status(format!("Project: {}", self.dir_leaf()), false);
                } else {
                    self.set_status("Pane dir not found", true);
                }
            } else {
                self.set_status("Pane has no cwd", false);
            }
        }
    }

    fn open_orch_reply_modal(&mut self) {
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
                self.set_status(format!("No open ask in run '{rid}'"), false);
            }
        } else {
            self.set_status("No orchestration run", false);
        }
    }

    fn open_orch_gate_modal(&mut self) {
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
                self.set_status("Gate has no declared options", true);
            } else if self.store.is_none() {
                self.set_status("Store unavailable", true);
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
            self.set_status("No open gates", false);
        }
    }

    fn open_orch_fanout_modal(&mut self) {
        let active_rid = self
            .runs
            .iter()
            .find(|r| r.status == "active")
            .map(|r| r.id.clone());
        if let Some(rid) = active_rid {
            if self.store.is_none() {
                self.set_status("Store unavailable", true);
            } else if let Some(prof) = self.cfg.profiles.first() {
                self.overlay = InputOverlay::FanoutConfirm {
                    run_id: rid,
                    profile_name: prof.name.clone(),
                    repo_root: self.work_dir.clone(),
                    access_mode: self.access_mode,
                    max_workers: 4,
                };
            } else {
                self.set_status("No configured profile", true);
            }
        } else {
            self.set_status("No active orchestration run", false);
        }
    }

    fn move_pane_selection(&mut self, delta: isize) {
        let panes = self.visible_work_panes();
        if panes.is_empty() {
            return;
        }
        let len = panes.len() as isize;
        let cur = self.pane_state.selected().unwrap_or(0) as isize;
        let next = (cur + delta).rem_euclid(len) as usize;
        self.selection_cleared = false;
        self.preview_scroll = 0;
        self.pane_state.select(Some(next));
        self.selected_pane_id = Some(panes[next].pane_id.clone());
        self.refresh_preview();
    }

    fn scroll_pane_selection(&mut self, delta: isize) {
        let panes = self.visible_work_panes();
        if panes.is_empty() {
            return;
        }
        let cur = self.pane_state.selected().unwrap_or(0);
        let next = if delta >= 0 {
            cur.saturating_add(delta as usize).min(panes.len() - 1)
        } else {
            cur.saturating_sub((-delta) as usize)
        };
        self.selection_cleared = false;
        self.preview_scroll = 0;
        self.pane_state.select(Some(next));
        self.selected_pane_id = Some(panes[next].pane_id.clone());
        self.refresh_preview();
    }

    fn click_identity_for(&self, target: &HitTarget) -> Option<ClickIdentity> {
        match target {
            HitTarget::Project(idx) => self
                .projects
                .get(*idx)
                .map(|p| ClickIdentity::Project(p.path.clone())),
            HitTarget::Pane(idx) => self
                .sorted_work_panes()
                .get(*idx)
                .map(|p| ClickIdentity::Pane(p.pane_id.clone())),
            HitTarget::CenterPane(idx) => self
                .visible_work_panes()
                .get(*idx)
                .map(|p| ClickIdentity::Pane(p.pane_id.clone())),
            HitTarget::Bot(idx) => self
                .bots
                .get(*idx)
                .map(|b| ClickIdentity::Bot(b.name.clone())),
            other => Some(ClickIdentity::Target(other.clone())),
        }
    }

    pub fn handle_mouse(&mut self, mouse: MouseEvent) {
        if !self.mouse_enabled {
            return;
        }
        // Ignore drags and moves so terminal Shift-drag copy stays intact.
        if matches!(mouse.kind, MouseEventKind::Drag(_) | MouseEventKind::Moved) {
            return;
        }

        if let InputOverlay::DiffViewer(ref mut dv) = self.overlay {
            match mouse.kind {
                MouseEventKind::ScrollDown => {
                    if !dv.lines.is_empty() {
                        dv.cursor = (dv.cursor + 3).min(dv.lines.len() - 1);
                    }
                }
                MouseEventKind::ScrollUp => {
                    dv.cursor = dv.cursor.saturating_sub(3);
                }
                _ => {}
            }
            return;
        }

        if !matches!(self.overlay, InputOverlay::None) {
            return;
        }

        let pos = Position::new(mouse.column, mouse.row);
        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                if let Some((_, focus)) = self
                    .layout_rects
                    .regions
                    .iter()
                    .rev()
                    .find(|(rect, _)| rect.contains(pos))
                {
                    self.focus = *focus;
                }
                let hit = self
                    .layout_rects
                    .targets
                    .iter()
                    .rev()
                    .find(|(rect, _)| rect.contains(pos))
                    .map(|(_, target)| target.clone());
                let Some(target) = hit else {
                    self.last_click = None;
                    return;
                };
                let click_id = self.click_identity_for(&target);
                let is_double = click_id.as_ref().is_some_and(|cid| {
                    self.last_click.as_ref().is_some_and(|(t, prev)| {
                        prev == cid && t.elapsed() <= Duration::from_millis(350)
                    })
                });
                self.last_click = click_id.map(|cid| (Instant::now(), cid));

                match target {
                    HitTarget::Project(idx) => {
                        if let Some(proj) = self.projects.get(idx).cloned() {
                            if proj.path.is_dir() {
                                self.work_dir = proj.path.canonicalize().unwrap_or(proj.path);
                                self.work_dir_changed = true;
                                self.branch = git_branch(&self.work_dir);
                                self.refresh(true);
                                self.set_status(format!("Project: {}", self.dir_leaf()), false);
                            } else {
                                self.set_status("Project path not found", true);
                            }
                        }
                    }
                    HitTarget::Tab(tab) => {
                        self.tab = tab;
                        self.focus = if tab == ActiveTab::Bots {
                            Focus::Bots
                        } else {
                            Focus::Center
                        };
                        self.refresh(false);
                    }
                    HitTarget::Pane(idx) => {
                        let panes = self.sorted_work_panes();
                        if let Some(p) = panes.get(idx) {
                            let pid = p.pane_id.clone();
                            self.selection_cleared = false;
                            self.preview_scroll = 0;
                            self.selected_pane_id = Some(pid.clone());
                            self.sync_pane_selection();
                            self.refresh_preview();
                            if is_double {
                                match self.backend.focus_pane(&pid) {
                                    Ok(()) => {
                                        self.set_status(format!("Focused pane #{pid}"), false)
                                    }
                                    Err(e) => self.set_status(format!("Focus err: {e}"), true),
                                }
                            }
                        }
                    }
                    HitTarget::CenterPane(idx) => {
                        let panes = self.visible_work_panes();
                        if let Some(p) = panes.get(idx) {
                            let pid = p.pane_id.clone();
                            self.selection_cleared = false;
                            self.preview_scroll = 0;
                            self.pane_state.select(Some(idx));
                            self.selected_pane_id = Some(pid.clone());
                            self.refresh_preview();
                            if is_double {
                                match self.backend.focus_pane(&pid) {
                                    Ok(()) => {
                                        self.set_status(format!("Focused pane #{pid}"), false)
                                    }
                                    Err(e) => self.set_status(format!("Focus err: {e}"), true),
                                }
                            }
                        }
                    }
                    HitTarget::Bot(idx) => {
                        if idx < self.bots.len() {
                            self.selected_bot_idx = idx;
                            self.focus = Focus::Bots;
                            if is_double {
                                let name = self.bots[idx].name.clone();
                                self.cli_last_cmd = format!("t0 bot run {name}");
                                let _ = self.submit_bg_job(BgJob::Bot { name });
                            }
                        }
                    }
                    HitTarget::Profile(idx) => self.launch_profile_by_index(idx),
                    HitTarget::Shell(idx) => self.launch_shell_by_index(idx),
                    HitTarget::SplitRight => {
                        let args = self.default_shell_spawn();
                        self.do_launch("Shell (Right)", "", &args, ForceLayout::SplitRight);
                    }
                    HitTarget::SplitDown => {
                        let args = self.default_shell_spawn();
                        self.do_launch("Shell (Down)", "", &args, ForceLayout::SplitDown);
                    }
                    HitTarget::NewTab => {
                        let args = self.default_shell_spawn();
                        self.do_launch("Shell (Tab)", "", &args, ForceLayout::Tab);
                    }
                    HitTarget::ToggleMode => {
                        self.mode = self.mode.next();
                        self.set_status(format!("Mode: {}", self.mode.label()), false);
                    }
                    HitTarget::ToggleAccess => {
                        self.access_mode = self.access_mode.next();
                        self.set_status(format!("Access: {}", self.access_mode.label()), false);
                    }
                    HitTarget::ToggleZoom => self.toggle_zoom(),
                    HitTarget::OpenPalette => {
                        self.overlay =
                            InputOverlay::CommandPalette(PaletteState::new(PaletteMode::Actions));
                    }
                    HitTarget::ToggleGuide => {
                        self.overlay = InputOverlay::Onboarding { page: 0 };
                    }
                }
            }
            MouseEventKind::ScrollDown => {
                let hovered = self
                    .layout_rects
                    .regions
                    .iter()
                    .rev()
                    .find(|(rect, _)| rect.contains(pos))
                    .map(|(_, f)| *f)
                    .unwrap_or(self.focus);
                match hovered {
                    Focus::Preview => {
                        self.preview_scroll = self.preview_scroll.saturating_sub(3);
                    }
                    Focus::Bots => {
                        if !self.bots.is_empty() {
                            self.selected_bot_idx =
                                (self.selected_bot_idx + 3).min(self.bots.len() - 1);
                        }
                    }
                    Focus::Panes => self.scroll_pane_selection(3),
                    Focus::Center => match self.tab {
                        ActiveTab::Cli => self.cli_scroll = self.cli_scroll.saturating_add(3),
                        ActiveTab::Panes => self.scroll_pane_selection(3),
                        ActiveTab::Bots if !self.bots.is_empty() => {
                            self.selected_bot_idx =
                                (self.selected_bot_idx + 3).min(self.bots.len() - 1);
                        }
                        _ => {}
                    },
                    _ => {}
                }
            }
            MouseEventKind::ScrollUp => {
                let hovered = self
                    .layout_rects
                    .regions
                    .iter()
                    .rev()
                    .find(|(rect, _)| rect.contains(pos))
                    .map(|(_, f)| *f)
                    .unwrap_or(self.focus);
                match hovered {
                    Focus::Preview => {
                        self.preview_scroll = self.preview_scroll.saturating_add(3);
                    }
                    Focus::Bots => {
                        self.selected_bot_idx = self.selected_bot_idx.saturating_sub(3);
                    }
                    Focus::Panes => self.scroll_pane_selection(-3),
                    Focus::Center => match self.tab {
                        ActiveTab::Cli => self.cli_scroll = self.cli_scroll.saturating_sub(3),
                        ActiveTab::Panes => self.scroll_pane_selection(-3),
                        ActiveTab::Bots if !self.bots.is_empty() => {
                            self.selected_bot_idx = self.selected_bot_idx.saturating_sub(3);
                        }
                        _ => {}
                    },
                    _ => {}
                }
            }
            _ => {}
        }
    }

    fn handle_key(&mut self, code: KeyCode, mods: KeyModifiers) -> bool {
        // 1. Ctrl+C exits immediately.
        if mods.contains(KeyModifiers::CONTROL) && matches!(code, KeyCode::Char('c' | 'C')) {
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
                    self.set_status("Cancelled", false);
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
                            match save_err {
                                Some(e) => self.set_status(
                                    format!(
                                        "Err saving project (dir switched to {}): {e}",
                                        self.dir_leaf()
                                    ),
                                    true,
                                ),
                                None => self.set_status(format!("Dir: {}", self.dir_leaf()), false),
                            }
                        } else {
                            self.set_status("Path not found", true);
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
                    self.set_status("Cancelled", false);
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
                            self.set_status(format!("Project: {}", self.dir_leaf()), false);
                        } else {
                            self.set_status("Project path not found", true);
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
                    self.set_status("Cancelled", false);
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
                        self.set_status("Empty message", false);
                    } else if let Some(pid) = pid {
                        let payload = format!("{text}{}", line_ending());
                        match self.backend.send_text(&pid, &payload) {
                            Ok(()) => {
                                self.set_status(format!("Sent to #{pid}"), false);
                                self.refresh_preview();
                            }
                            Err(e) => self.set_status(format!("Send err: {e}"), true),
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
                                    self.set_status(msg, false);
                                    self.refresh(false);
                                }
                                Err(e) => self.set_status(format!("Reply err: {e}"), true),
                            }
                        } else {
                            self.set_status("Store unavailable", true);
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
                    self.set_status("Cancelled", false);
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
                                    self.set_status(msg, false);
                                    self.refresh(false);
                                }
                                Err(e) => self.set_status(format!("Gate err: {e}"), true),
                            }
                        } else {
                            self.set_status("Store unavailable", true);
                        }
                    } else {
                        self.set_status("Gate has no declared options", true);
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
                    self.set_status("Cancelled", false);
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
                                    self.set_status(msg, false);
                                    self.refresh(false);
                                }
                                Err(e) => self.set_status(format!("Fanout err: {e}"), true),
                            }
                        } else {
                            self.set_status("No configured profile", true);
                        }
                    } else {
                        self.set_status("Store unavailable", true);
                    }
                }
                _ => {}
            }
            return false;
        }

        match std::mem::replace(&mut self.overlay, InputOverlay::None) {
            InputOverlay::CommandPalette(mut st) => {
                match st.mode {
                    PaletteMode::T0 | PaletteMode::Shell => match code {
                        KeyCode::Esc => {
                            self.set_status("Cancelled", false);
                        }
                        KeyCode::Backspace => {
                            if st.query.is_empty() {
                                st.mode = PaletteMode::Actions;
                                st.selected = 0;
                                self.overlay = InputOverlay::CommandPalette(st);
                            } else {
                                st.query.pop();
                                self.overlay = InputOverlay::CommandPalette(st);
                            }
                        }
                        KeyCode::Char(c) if !c.is_control() => {
                            st.query.push(c);
                            self.overlay = InputOverlay::CommandPalette(st);
                        }
                        KeyCode::Enter => {
                            if st.mode == PaletteMode::T0 {
                                self.execute_palette_input(&st.query);
                            } else {
                                self.execute_shell_input(&st.query);
                            }
                        }
                        _ => {
                            self.overlay = InputOverlay::CommandPalette(st);
                        }
                    },
                    PaletteMode::Actions => {
                        let items = palette::rank_palette_actions(
                            &st.query,
                            &self.cfg,
                            self.tab,
                            self.last_wide,
                            self.mouse_enabled,
                            self.zoom_center,
                        );
                        let len = items.len();
                        match code {
                            KeyCode::Esc => {
                                self.set_status("Cancelled", false);
                            }
                            KeyCode::Down => {
                                if len > 0 {
                                    st.selected = (st.selected + 1) % len;
                                }
                                self.overlay = InputOverlay::CommandPalette(st);
                            }
                            KeyCode::Up => {
                                if len > 0 {
                                    st.selected = if st.selected == 0 {
                                        len - 1
                                    } else {
                                        st.selected - 1
                                    };
                                }
                                self.overlay = InputOverlay::CommandPalette(st);
                            }
                            KeyCode::Char('n') if mods.contains(KeyModifiers::CONTROL) => {
                                if len > 0 {
                                    st.selected = (st.selected + 1) % len;
                                }
                                self.overlay = InputOverlay::CommandPalette(st);
                            }
                            KeyCode::Char('p') if mods.contains(KeyModifiers::CONTROL) => {
                                if len > 0 {
                                    st.selected = if st.selected == 0 {
                                        len - 1
                                    } else {
                                        st.selected - 1
                                    };
                                }
                                self.overlay = InputOverlay::CommandPalette(st);
                            }
                            KeyCode::Backspace => {
                                st.query.pop();
                                st.selected = 0;
                                self.overlay = InputOverlay::CommandPalette(st);
                            }
                            KeyCode::Char(':') if st.query.is_empty() => {
                                st.mode = PaletteMode::T0;
                                st.selected = 0;
                                self.overlay = InputOverlay::CommandPalette(st);
                            }
                            KeyCode::Char('!') if st.query.is_empty() => {
                                st.mode = PaletteMode::Shell;
                                st.selected = 0;
                                self.overlay = InputOverlay::CommandPalette(st);
                            }
                            KeyCode::Char(c)
                                if !c.is_control()
                                    && !mods
                                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
                            {
                                st.query.push(c);
                                st.selected = 0;
                                self.overlay = InputOverlay::CommandPalette(st);
                            }
                            KeyCode::Enter => {
                                if let Some(item) =
                                    items.get(st.selected.min(len.saturating_sub(1)))
                                {
                                    let should_quit =
                                        self.execute_palette_action(item.action.clone(), &st.query);
                                    if should_quit {
                                        return true;
                                    }
                                }
                            }
                            _ => {
                                self.overlay = InputOverlay::CommandPalette(st);
                            }
                        }
                    }
                }
                return false;
            }
            InputOverlay::DiffViewer(mut dv) => {
                match code {
                    KeyCode::Esc | KeyCode::Char('v') | KeyCode::Char('q') => {}
                    KeyCode::Down | KeyCode::Char('j') => {
                        if !dv.lines.is_empty() {
                            dv.cursor = (dv.cursor + 1).min(dv.lines.len() - 1);
                        }
                        self.overlay = InputOverlay::DiffViewer(dv);
                    }
                    KeyCode::Up | KeyCode::Char('k') => {
                        dv.cursor = dv.cursor.saturating_sub(1);
                        self.overlay = InputOverlay::DiffViewer(dv);
                    }
                    KeyCode::PageDown => {
                        if !dv.lines.is_empty() {
                            dv.cursor = (dv.cursor + 10).min(dv.lines.len() - 1);
                        }
                        self.overlay = InputOverlay::DiffViewer(dv);
                    }
                    KeyCode::PageUp => {
                        dv.cursor = dv.cursor.saturating_sub(10);
                        self.overlay = InputOverlay::DiffViewer(dv);
                    }
                    KeyCode::Char('r') => {
                        let selected_line = dv.lines.get(dv.cursor);
                        let file_path = selected_line
                            .and_then(|l| l.file.clone())
                            .unwrap_or_else(|| "worktree".to_string());
                        let (line_num, deleted_old_line) = match selected_line {
                            Some(l) if l.kind == diff::DiffLineKind::Del => (None, l.old_line),
                            Some(l) => (l.new_line, None),
                            None => (None, None),
                        };
                        let dispatch_id = dv.dispatch_id.clone();
                        self.overlay = InputOverlay::DiffComment(DiffCommentState {
                            dispatch_id,
                            file_path,
                            line_num,
                            deleted_old_line,
                            severity_idx: 0,
                            send_to_pane: true,
                            body: String::new(),
                            focused_field: 0,
                            error: None,
                            return_to: Box::new(dv),
                        });
                    }
                    _ => {
                        self.overlay = InputOverlay::DiffViewer(dv);
                    }
                }
                return false;
            }
            InputOverlay::DiffComment(mut dc) => {
                const SEVERITIES: [&str; 4] = ["note", "minor", "major", "critical"];
                match code {
                    KeyCode::Esc => {
                        self.overlay = InputOverlay::DiffViewer(*dc.return_to);
                    }
                    KeyCode::Tab | KeyCode::Down => {
                        dc.focused_field = (dc.focused_field + 1) % 3;
                        self.overlay = InputOverlay::DiffComment(dc);
                    }
                    KeyCode::BackTab | KeyCode::Up => {
                        dc.focused_field = (dc.focused_field + 2) % 3;
                        self.overlay = InputOverlay::DiffComment(dc);
                    }
                    KeyCode::Left if dc.focused_field == 1 => {
                        dc.severity_idx = (dc.severity_idx + 3) % SEVERITIES.len();
                        self.overlay = InputOverlay::DiffComment(dc);
                    }
                    KeyCode::Right | KeyCode::Char(' ') if dc.focused_field == 1 => {
                        dc.severity_idx = (dc.severity_idx + 1) % SEVERITIES.len();
                        self.overlay = InputOverlay::DiffComment(dc);
                    }
                    KeyCode::Left | KeyCode::Right | KeyCode::Char(' ')
                        if dc.focused_field == 2 =>
                    {
                        dc.send_to_pane = !dc.send_to_pane;
                        self.overlay = InputOverlay::DiffComment(dc);
                    }
                    KeyCode::Backspace if dc.focused_field == 0 => {
                        dc.body.pop();
                        dc.error = None;
                        self.overlay = InputOverlay::DiffComment(dc);
                    }
                    KeyCode::Char(c)
                        if dc.focused_field == 0
                            && !c.is_control()
                            && !mods.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
                    {
                        dc.body.push(c);
                        dc.error = None;
                        self.overlay = InputOverlay::DiffComment(dc);
                    }
                    KeyCode::Enter => {
                        let trimmed = dc.body.trim();
                        if trimmed.is_empty() {
                            dc.error = Some("Comment body cannot be empty".into());
                            self.overlay = InputOverlay::DiffComment(dc);
                        } else {
                            let body = if let Some(old_ln) = dc.deleted_old_line {
                                format!("[deleted line L{old_ln}] {trimmed}")
                            } else {
                                trimmed.to_string()
                            };
                            let severity =
                                SEVERITIES[dc.severity_idx % SEVERITIES.len()].to_string();
                            let draft_copy = dc.clone();
                            match self.submit_bg_job(BgJob::Comment {
                                dispatch_id: dc.dispatch_id.clone(),
                                file_path: dc.file_path.clone(),
                                line_num: dc.line_num,
                                severity,
                                body,
                                send_to_pane: dc.send_to_pane,
                            }) {
                                Ok(()) => {
                                    self.pending_draft = Some(PendingDraft::Comment(draft_copy));
                                    self.overlay = InputOverlay::DiffViewer(*dc.return_to);
                                }
                                Err(err) => {
                                    dc.error = Some(err);
                                    self.overlay = InputOverlay::DiffComment(dc);
                                }
                            }
                        }
                    }
                    _ => {
                        self.overlay = InputOverlay::DiffComment(dc);
                    }
                }
                return false;
            }
            InputOverlay::NewAgent(mut na) => {
                match code {
                    KeyCode::Esc => {
                        self.set_status("Cancelled", false);
                    }
                    KeyCode::Tab | KeyCode::Down => {
                        na.focused_field = (na.focused_field + 1) % 5;
                        self.overlay = InputOverlay::NewAgent(na);
                    }
                    KeyCode::BackTab | KeyCode::Up => {
                        na.focused_field = (na.focused_field + 4) % 5;
                        self.overlay = InputOverlay::NewAgent(na);
                    }
                    KeyCode::Left if na.focused_field == 0 && !self.cfg.profiles.is_empty() => {
                        let n = self.cfg.profiles.len();
                        na.profile_idx = if na.profile_idx == 0 {
                            n - 1
                        } else {
                            na.profile_idx - 1
                        };
                        na.confirm_full_access = false;
                        na.error = None;
                        self.overlay = InputOverlay::NewAgent(na);
                    }
                    KeyCode::Right if na.focused_field == 0 && !self.cfg.profiles.is_empty() => {
                        na.profile_idx = (na.profile_idx + 1) % self.cfg.profiles.len();
                        na.confirm_full_access = false;
                        na.error = None;
                        self.overlay = InputOverlay::NewAgent(na);
                    }
                    KeyCode::Left | KeyCode::Right | KeyCode::Char(' ')
                        if na.focused_field == 1 =>
                    {
                        na.access_mode = na.access_mode.next();
                        na.confirm_full_access = false;
                        na.error = None;
                        self.overlay = InputOverlay::NewAgent(na);
                    }
                    KeyCode::Backspace => {
                        let changed = match na.focused_field {
                            2 => na.model.pop().is_some(),
                            3 => na.prompt.pop().is_some(),
                            4 => na.dir.pop().is_some(),
                            _ => false,
                        };
                        if changed {
                            na.confirm_full_access = false;
                        }
                        na.error = None;
                        self.overlay = InputOverlay::NewAgent(na);
                    }
                    KeyCode::Char(c)
                        if !c.is_control()
                            && !mods.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
                    {
                        match na.focused_field {
                            2 => {
                                na.model.push(c);
                                na.confirm_full_access = false;
                            }
                            3 => {
                                na.prompt.push(c);
                                na.confirm_full_access = false;
                            }
                            4 => {
                                na.dir.push(c);
                                na.confirm_full_access = false;
                            }
                            _ => {}
                        }
                        na.error = None;
                        self.overlay = InputOverlay::NewAgent(na);
                    }
                    KeyCode::Enter => {
                        let Some(prof) = self.cfg.profiles.get(na.profile_idx).cloned() else {
                            na.error = Some("No configured profile".into());
                            self.overlay = InputOverlay::NewAgent(na);
                            return false;
                        };
                        let raw_dir = na.dir.trim();
                        let target_dir = if raw_dir.is_empty() {
                            self.work_dir.clone()
                        } else {
                            expand_tilde(raw_dir)
                        };
                        if !target_dir.is_dir() {
                            na.error =
                                Some(format!("Directory not found: {}", target_dir.display()));
                            self.overlay = InputOverlay::NewAgent(na);
                            return false;
                        }
                        let model_trimmed = na.model.trim();
                        if !model_trimmed.is_empty()
                            && !model_trimmed.bytes().all(|b| {
                                b.is_ascii_alphanumeric()
                                    || matches!(b, b'-' | b'_' | b'.' | b':' | b'/')
                            })
                        {
                            na.error =
                                Some("Invalid model token (allowed: A-Z a-z 0-9 - _ . : /)".into());
                            self.overlay = InputOverlay::NewAgent(na);
                            return false;
                        }
                        if na.access_mode == AccessMode::FullAccess && !na.confirm_full_access {
                            na.confirm_full_access = true;
                            self.overlay = InputOverlay::NewAgent(na);
                            return false;
                        }

                        let opts = LaunchOptions {
                            access_mode: Some(na.access_mode),
                            model: (!model_trimmed.is_empty()).then(|| model_trimmed.to_string()),
                            ..Default::default()
                        };
                        let shell_cmd = build_profile_shell_command_with_options(&prof, &opts);
                        let spawn_args = build_profile_spawn_args_with_options(&prof, &opts);
                        // Always enforce a checked directory change when NewAgent reuses an idle shell.
                        let mut dir_changed = true;
                        match actions::launch_profile_structured(
                            self.backend.as_ref(),
                            &target_dir,
                            &mut dir_changed,
                            &prof.name,
                            &shell_cmd,
                            &spawn_args,
                            ForceLayout::UseMode(self.mode),
                        ) {
                            Ok(launch_res) => {
                                let prompt_trimmed = na.prompt.trim();
                                let mut status = launch_res.status;
                                let mut is_err = false;
                                if !prompt_trimmed.is_empty() {
                                    match launch_res.pane_id {
                                        None => {
                                            status = format!(
                                                "{status} (prompt deferred: pane id unavailable)"
                                            );
                                        }
                                        Some(pid) if !self.backend.capabilities().can_send => {
                                            status = format!(
                                                "{status} (prompt deferred: terminal cannot send text to #{pid})"
                                            );
                                        }
                                        Some(pid) if !self.backend.capabilities().can_list => {
                                            status = format!(
                                                "{status} (prompt deferred: cannot verify agent pane #{pid})"
                                            );
                                        }
                                        Some(pid) => match self.backend.list_panes() {
                                            Ok(panes) => {
                                                let is_agent = panes.iter().any(|p| {
                                                    p.pane_id == pid
                                                        && matches!(p.kind, PaneKind::Agent(_))
                                                });
                                                if is_agent {
                                                    match self.backend.send_text(
                                                        &pid,
                                                        &format!(
                                                            "{prompt_trimmed}{}",
                                                            line_ending()
                                                        ),
                                                    ) {
                                                        Ok(()) => {
                                                            status = format!(
                                                                "{status} (prompt sent to #{pid})"
                                                            );
                                                        }
                                                        Err(e) => {
                                                            is_err = true;
                                                            status = format!(
                                                                "{status} (prompt send err: {e})"
                                                            );
                                                        }
                                                    }
                                                } else {
                                                    status = format!(
                                                        "{status} (prompt deferred: pane #{pid} not an agent yet)"
                                                    );
                                                }
                                            }
                                            Err(e) => {
                                                is_err = true;
                                                status = format!(
                                                    "{status} (prompt deferred: list_panes err: {e})"
                                                );
                                            }
                                        },
                                    }
                                }
                                self.set_status(status, is_err);
                                self.refresh(false);
                            }
                            Err(e) => {
                                self.set_status(format!("Err: {e}"), true);
                            }
                        }
                    }
                    _ => {
                        self.overlay = InputOverlay::NewAgent(na);
                    }
                }
                return false;
            }
            InputOverlay::NewReviewLoop(mut rl) => {
                match code {
                    KeyCode::Esc => {
                        self.set_status("Cancelled", false);
                    }
                    KeyCode::Tab | KeyCode::Down => {
                        rl.focused_field = (rl.focused_field + 1) % 3;
                        self.overlay = InputOverlay::NewReviewLoop(rl);
                    }
                    KeyCode::BackTab | KeyCode::Up => {
                        rl.focused_field = (rl.focused_field + 2) % 3;
                        self.overlay = InputOverlay::NewReviewLoop(rl);
                    }
                    KeyCode::Left | KeyCode::Char('-') if rl.focused_field == 2 => {
                        rl.rounds = rl.rounds.saturating_sub(1).max(1);
                        self.overlay = InputOverlay::NewReviewLoop(rl);
                    }
                    KeyCode::Right | KeyCode::Char('+') | KeyCode::Char('=')
                        if rl.focused_field == 2 =>
                    {
                        rl.rounds = (rl.rounds + 1).min(3);
                        self.overlay = InputOverlay::NewReviewLoop(rl);
                    }
                    KeyCode::Char(c @ '1'..='3') if rl.focused_field == 2 => {
                        rl.rounds = (c as u32) - ('0' as u32);
                        self.overlay = InputOverlay::NewReviewLoop(rl);
                    }
                    KeyCode::Backspace => {
                        match rl.focused_field {
                            0 => {
                                rl.name.pop();
                            }
                            1 => {
                                rl.spec.pop();
                            }
                            _ => {}
                        }
                        rl.error = None;
                        self.overlay = InputOverlay::NewReviewLoop(rl);
                    }
                    KeyCode::Char(c)
                        if !c.is_control()
                            && !mods.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
                    {
                        match rl.focused_field {
                            0 => rl.name.push(c),
                            1 => rl.spec.push(c),
                            _ => {}
                        }
                        rl.error = None;
                        self.overlay = InputOverlay::NewReviewLoop(rl);
                    }
                    KeyCode::Enter => {
                        let name = rl.name.trim();
                        let spec = rl.spec.trim();
                        if !is_safe_review_base_name(name) {
                            rl.error = Some(
                            "Name must be 1..=55 chars [A-Za-z0-9_-] starting with alphanumeric"
                                .into(),
                        );
                            self.overlay = InputOverlay::NewReviewLoop(rl);
                        } else if spec.is_empty() {
                            rl.error = Some("Spec cannot be empty".into());
                            self.overlay = InputOverlay::NewReviewLoop(rl);
                        } else {
                            let draft_copy = rl.clone();
                            match self.submit_bg_job(BgJob::ReviewLoop {
                                run_id: rl.run_id.clone(),
                                name: name.to_string(),
                                spec: spec.to_string(),
                                rounds: rl.rounds.clamp(1, 3),
                            }) {
                                Ok(()) => {
                                    self.pending_draft = Some(PendingDraft::ReviewLoop(draft_copy));
                                }
                                Err(err) => {
                                    rl.error = Some(err);
                                    self.overlay = InputOverlay::NewReviewLoop(rl);
                                }
                            }
                        }
                    }
                    _ => {
                        self.overlay = InputOverlay::NewReviewLoop(rl);
                    }
                }
                return false;
            }
            InputOverlay::QrPairing { qr, addr } => {
                if !matches!(
                    code,
                    KeyCode::Esc | KeyCode::Enter | KeyCode::Char('q') | KeyCode::Char('Q')
                ) {
                    self.overlay = InputOverlay::QrPairing { qr, addr };
                }
                return false;
            }
            other => {
                self.overlay = other;
            }
        }

        // 3. Ctrl+K opens fuzzy command palette (MUST NOT fall through to 'k' navigation).
        if mods.contains(KeyModifiers::CONTROL) && matches!(code, KeyCode::Char('k' | 'K')) {
            self.overlay = InputOverlay::CommandPalette(PaletteState::new(PaletteMode::Actions));
            return false;
        }

        // 4. Never let modified keys (Ctrl/Alt/Super/Meta) fall through to single-char launchers.
        if mods.intersects(
            KeyModifiers::CONTROL
                | KeyModifiers::ALT
                | KeyModifiers::SUPER
                | KeyModifiers::HYPER
                | KeyModifiers::META,
        ) {
            return false;
        }

        match code {
            // 5. Palette modes: '/' actions, ':' t0 cmd, '!' shell cmd.
            KeyCode::Char('/') => {
                self.overlay =
                    InputOverlay::CommandPalette(PaletteState::new(PaletteMode::Actions));
            }
            KeyCode::Char(':') => {
                self.overlay = InputOverlay::CommandPalette(PaletteState::new(PaletteMode::T0));
            }
            KeyCode::Char('!') => {
                self.overlay = InputOverlay::CommandPalette(PaletteState::new(PaletteMode::Shell));
            }
            KeyCode::BackTab => {
                self.cycle_focus(true);
            }
            KeyCode::Tab => {
                self.tab = self.tab.next_for(self.last_wide);
                self.focus = if self.tab == ActiveTab::Bots {
                    Focus::Bots
                } else {
                    Focus::Center
                };
                self.refresh(false);
            }
            KeyCode::Char('z') if !self.key_owned_by_launcher('z') => {
                self.toggle_zoom();
            }
            KeyCode::Char('n') => {
                self.open_new_agent_modal();
            }
            KeyCode::Char('Q') => {
                let _ = self.submit_bg_job(BgJob::Pair);
            }
            KeyCode::Char('L') => {
                self.tab = ActiveTab::Launch;
                self.focus = Focus::Center;
                self.refresh(false);
            }
            KeyCode::Char('P') => {
                self.tab = ActiveTab::Panes;
                self.focus = Focus::Center;
                self.refresh(false);
            }
            KeyCode::Char('u') | KeyCode::Char('U') => {
                self.tab = ActiveTab::Usage;
                self.focus = Focus::Center;
                self.refresh(false);
            }
            KeyCode::Char('o') | KeyCode::Char('O') => {
                self.tab = ActiveTab::Orch;
                self.focus = Focus::Center;
                self.refresh(false);
            }
            KeyCode::Char('b') | KeyCode::Char('B') => {
                self.tab = ActiveTab::Bots;
                self.focus = Focus::Bots;
                self.refresh(false);
            }
            KeyCode::Char('C') if self.last_wide => {
                self.tab = ActiveTab::Cli;
                self.focus = Focus::Center;
                self.refresh(false);
            }
            KeyCode::Char('?') => {
                self.overlay = InputOverlay::Onboarding { page: 0 };
            }
            KeyCode::Char('q') => return true,
            KeyCode::Char('s') | KeyCode::Char('S') => {
                self.mode = self.mode.next();
                self.set_status(format!("Mode: {}", self.mode.label()), false);
            }
            KeyCode::Char('m') | KeyCode::Char('M') => {
                self.access_mode = self.access_mode.next();
                self.set_status(format!("Access: {}", self.access_mode.label()), false);
            }
            KeyCode::Char('R') if self.tab == ActiveTab::Usage => {
                let _ = self.submit_bg_job(BgJob::Quotas);
            }
            KeyCode::Char('r') | KeyCode::Char('R') => {
                self.refresh(true);
                self.set_status("Refreshed", false);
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
                self.move_pane_selection(1);
            }
            KeyCode::Up | KeyCode::Char('k') if self.tab == ActiveTab::Panes => {
                self.move_pane_selection(-1);
            }
            KeyCode::Enter if self.tab == ActiveTab::Panes => {
                if let Some(sel) = self.selected_work_pane() {
                    match self.backend.focus_pane(&sel.pane_id) {
                        Ok(()) => self.set_status(format!("Focused pane #{}", sel.pane_id), false),
                        Err(e) => self.set_status(format!("Focus err: {e}"), true),
                    }
                }
            }
            KeyCode::Char('x') if self.tab == ActiveTab::Panes => {
                if let Some(sel) = self.selected_work_pane() {
                    match self.backend.kill_pane(&sel.pane_id) {
                        Ok(()) => {
                            self.set_status(format!("Closed pane #{}", sel.pane_id), false);
                            self.refresh(false);
                        }
                        Err(e) => self.set_status(format!("Kill err: {e}"), true),
                    }
                }
            }
            KeyCode::Char('p') if self.tab == ActiveTab::Panes => {
                self.adopt_selected_pane_dir();
            }
            KeyCode::Char('v') if self.tab == ActiveTab::Panes => {
                self.preview_chat = !self.preview_chat;
                self.preview_scroll = 0;
                self.refresh_preview();
                let msg = if self.preview_chat {
                    "Preview: Chat"
                } else {
                    "Preview: Terminal"
                };
                self.set_status(msg, false);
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
                    self.set_status("No pane selected", true);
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
                let msg = if self.filter_project_only {
                    "Filter: current project"
                } else {
                    "Filter: all panes"
                };
                self.set_status(msg, false);
            }
            KeyCode::Char('i') if self.tab == ActiveTab::Orch => {
                self.open_orch_reply_modal();
            }
            KeyCode::Char('v') if self.tab == ActiveTab::Orch => {
                self.open_orch_diff();
            }
            KeyCode::Char('G') if self.tab == ActiveTab::Orch => {
                self.open_orch_gate_modal();
            }
            KeyCode::Char('F') if self.tab == ActiveTab::Orch => {
                self.open_orch_fanout_modal();
            }
            KeyCode::Char('W') if self.tab == ActiveTab::Orch => {
                self.open_new_review_loop_modal();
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
                    self.cli_last_cmd = format!("t0 bot run {}", bot.name);
                    let _ = self.submit_bg_job(BgJob::Bot { name: bot.name });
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
                self.set_status(msg, false);
                self.refresh(false);
            }
            Err(e) => {
                self.set_status(format!("Err: {e}"), true);
            }
        }
    }

    fn render(&mut self, f: &mut Frame) {
        render::render_app(self, f);
    }
}

fn is_safe_review_base_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 55
        && name.as_bytes()[0].is_ascii_alphanumeric()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

struct TerminalGuard;

impl TerminalGuard {
    fn enter(mouse_enabled: bool) -> Result<Self> {
        enable_raw_mode()?;
        let guard = Self;
        let mut stdout = io::stdout();
        execute!(stdout, EnterAlternateScreen)?;
        if mouse_enabled {
            execute!(stdout, EnableMouseCapture)?;
        }
        Ok(guard)
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let mut stdout = io::stdout();
        let _ = execute!(stdout, DisableMouseCapture);
        let _ = execute!(stdout, LeaveAlternateScreen, crossterm::cursor::Show);
        let _ = disable_raw_mode();
    }
}

pub fn run_cockpit_with_services(
    cfg: T0Config,
    config_path: Option<&Path>,
    backend: Box<dyn TerminalBackend>,
    work_dir: &Path,
    force_sidebar: bool,
    pairing_provider: Option<PairingProvider>,
) -> Result<PathBuf> {
    // Declare `app` BEFORE `TerminalGuard` so both normal exit and panic unwinding restore
    // the terminal first before `App`/`BackgroundWorker` shuts down.
    let mut app = App::new(cfg, backend, work_dir.to_path_buf());
    app.config_path = config_path.map(PathBuf::from);
    app.pairing_provider = pairing_provider;
    app.interactive_terminal = true;
    app.force_sidebar = force_sidebar;

    let guard = TerminalGuard::enter(true)?;
    let stdout = io::stdout();
    let term_backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(term_backend)?;

    let size = terminal.size()?;
    let wide = !force_sidebar && size.width >= 84 && size.height >= 20;
    app.last_wide = wide;
    app.tab = if wide {
        ActiveTab::Panes
    } else {
        ActiveTab::Launch
    };
    app.refresh(true);

    let tick = Duration::from_millis(100);
    let refresh_every = Duration::from_millis(1500);

    let res = loop {
        app.drain_bg_results();
        terminal.draw(|f| app.render(f))?;

        if event::poll(tick)? {
            match event::read()? {
                Event::Key(key) if key.kind == KeyEventKind::Press => {
                    if app.handle_key(key.code, key.modifiers) {
                        break Ok(app.work_dir.clone());
                    }
                }
                Event::Mouse(mouse) => {
                    app.handle_mouse(mouse);
                }
                Event::Resize(_, _) => {}
                _ => {}
            }
        }
        app.drain_bg_results();
        if app.last_refresh.elapsed() >= refresh_every {
            app.refresh(false);
        }
    };

    drop(terminal);
    drop(guard);
    if let Some(ref mut worker) = app.bg_worker {
        worker.shutdown();
    }
    res
}

pub fn run_cockpit(
    cfg: T0Config,
    config_path: Option<&Path>,
    backend: Box<dyn TerminalBackend>,
    work_dir: &Path,
    force_sidebar: bool,
) -> Result<PathBuf> {
    run_cockpit_with_services(cfg, config_path, backend, work_dir, force_sidebar, None)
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
                enforce_quota_guardrails: true,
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
                billing_mode: t0_core::BillingMode::Auto,
                daily_token_budget: None,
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
                enforce_quota_guardrails: true,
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
                enforce_quota_guardrails: true,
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
                billing_mode: t0_core::BillingMode::Auto,
                daily_token_budget: None,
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
        app.store = Some(Arc::new(store));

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
        app.drain_bg_results_blocking();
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
        app.drain_bg_results_blocking();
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
            billing_mode: t0_core::BillingMode::Auto,
            daily_token_budget: None,
        });

        let mut app = App::new(cfg, Box::new(SharedMock(rec.clone())), PathBuf::from("."));
        app.store = Some(Arc::new(store));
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
        app.store = Some(Arc::new(store));
        app.bots_dir = bots_dir;
        app.tab = ActiveTab::Orch;
        app.refresh(false);

        let _ = render_to_string(&mut app, 120, 35);

        // Open DiffViewer (`v`), scroll, render, close (`Esc`).
        app.handle_key(KeyCode::Char('v'), KeyModifiers::NONE);
        app.drain_bg_results_blocking();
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
            billing_mode: t0_core::BillingMode::Auto,
            daily_token_budget: None,
        });

        let rec = Arc::new(RecordingBackend::default());
        let mut app = App::new(cfg, Box::new(SharedMock(rec)), PathBuf::from("."));
        app.store = Some(Arc::new(store));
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
        app.store = Some(Arc::new(store));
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

    #[test]
    fn ctrl_k_opens_fuzzy_palette_without_moving_pane_selection() {
        let rec = Arc::new(RecordingBackend::default());
        {
            let mut panes = rec.panes.lock().unwrap();
            panes.push(PaneInfo {
                pane_id: "1".into(),
                tab_id: "0".into(),
                window_id: "0".into(),
                title: "first".into(),
                cwd: None,
                cols: 80,
                rows: 24,
                is_active: false,
                kind: PaneKind::IdleShell,
            });
            panes.push(PaneInfo {
                pane_id: "2".into(),
                tab_id: "0".into(),
                window_id: "0".into(),
                title: "second".into(),
                cwd: None,
                cols: 80,
                rows: 24,
                is_active: true,
                kind: PaneKind::Agent("claude".into()),
            });
        }

        let mut cfg = test_config();
        cfg.profiles.push(ProfileConfig {
            key: "k".into(),
            group: "TEST".into(),
            name: "k-profile".into(),
            provider: "codex".into(),
            shell_command: "codex".into(),
            spawn_args: vec!["codex".into()],
            home: None,
            env: BTreeMap::new(),
            access_mode: AccessMode::Supervised,
            billing_mode: t0_core::BillingMode::Auto,
            daily_token_budget: None,
        });

        let mut app = App::new(cfg, Box::new(SharedMock(rec.clone())), PathBuf::from("."));
        app.tab = ActiveTab::Panes;
        app.handle_key(KeyCode::Down, KeyModifiers::NONE);
        assert_eq!(app.selected_pane_id.as_deref(), Some("2"));

        // Ctrl+K must open Actions palette and NEVER fall through to 'k' pane navigation or profile launch.
        app.handle_key(KeyCode::Char('k'), KeyModifiers::CONTROL);
        assert!(matches!(
            app.overlay,
            InputOverlay::CommandPalette(ref st) if st.mode == PaletteMode::Actions
        ));
        assert_eq!(app.selected_pane_id.as_deref(), Some("2"));
        assert!(rec.sent.lock().unwrap().is_empty());

        let rendered = render_to_string(&mut app, 140, 40);
        assert!(
            rendered.contains("Command Palette"),
            "rendered:\n{rendered}"
        );
    }

    #[test]
    fn zoom_mode_respects_custom_z_profile_binding_and_expands_center() {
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

        let mut cfg_with_z = test_config();
        cfg_with_z.profiles.push(ProfileConfig {
            key: "z".into(),
            group: "CUSTOM".into(),
            name: "z-agent".into(),
            provider: "codex".into(),
            shell_command: "codex".into(),
            spawn_args: vec!["codex".into()],
            home: None,
            env: BTreeMap::new(),
            access_mode: AccessMode::Supervised,
            billing_mode: t0_core::BillingMode::Auto,
            daily_token_budget: None,
        });

        let mut app_custom = App::new(
            cfg_with_z,
            Box::new(SharedMock(rec.clone())),
            PathBuf::from("."),
        );
        app_custom.tab = ActiveTab::Panes;
        let _ = render_to_string(&mut app_custom, 140, 40);
        // With 'z' bound to a profile, pressing 'z' launches the profile instead of toggling zoom.
        app_custom.handle_key(KeyCode::Char('z'), KeyModifiers::NONE);
        assert!(!app_custom.zoom_center);
        assert_eq!(rec.sent.lock().unwrap().len(), 1);

        // Without 'z' bound, 'z' toggles zoom mode and hides rails while showing ZOOM badge.
        let mut app = App::new(test_config(), Box::new(SharedMock(rec)), PathBuf::from("."));
        app.tab = ActiveTab::Panes;
        app.handle_key(KeyCode::Char('z'), KeyModifiers::NONE);
        assert!(app.zoom_center);
        let zoomed = render_to_string(&mut app, 140, 40);
        assert!(zoomed.contains("ZOOM"), "zoomed:\n{zoomed}");
        assert!(!zoomed.contains("PROJECTS [p]"), "zoomed:\n{zoomed}");
        assert!(!zoomed.contains("QUICK LAUNCH"), "zoomed:\n{zoomed}");
    }

    #[test]
    fn mouse_click_selects_project_and_switches_tab_via_layout_rects() {
        let base = std::env::temp_dir().join(format!("t0-tui-mouse-{}", std::process::id()));
        let proj_a = base.join("alpha-mouse");
        let proj_b = base.join("beta-mouse");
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

        let proj_rect = app
            .layout_rects
            .targets
            .iter()
            .find_map(|(r, t)| (*t == HitTarget::Project(1)).then_some(*r))
            .expect("missing HitTarget::Project(1)");
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: proj_rect.x,
            row: proj_rect.y,
            modifiers: KeyModifiers::NONE,
        });
        assert_eq!(app.dir_leaf(), "beta-mouse");
        assert_eq!(app.focus, Focus::Projects);

        let orch_rect = app
            .layout_rects
            .targets
            .iter()
            .find_map(|(r, t)| (*t == HitTarget::Tab(ActiveTab::Orch)).then_some(*r))
            .expect("missing HitTarget::Tab(Orch)");
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: orch_rect.x,
            row: orch_rect.y,
            modifiers: KeyModifiers::NONE,
        });
        assert_eq!(app.tab, ActiveTab::Orch);

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn usage_view_renders_14_day_sparkline_and_cache_hit_ratio() {
        let store = Store::open_in_memory().unwrap();
        let today = chrono_free_today_utc();
        store
            .add_usage_daily(&today, "claude-work", "claude", 10_000, 2_000, 30_000, 500)
            .unwrap();

        let mut cfg = test_config();
        cfg.profiles.push(ProfileConfig {
            key: "1".into(),
            group: "CLAUDE".into(),
            name: "claude-work".into(),
            provider: "claude".into(),
            shell_command: "claude".into(),
            spawn_args: vec!["claude".into()],
            home: None,
            env: BTreeMap::new(),
            access_mode: AccessMode::Supervised,
            billing_mode: t0_core::BillingMode::ApiKey,
            daily_token_budget: Some(50_000),
        });

        let rec = Arc::new(RecordingBackend::default());
        let mut app = App::new(cfg, Box::new(SharedMock(rec)), PathBuf::from("."));
        app.store = Some(Arc::new(store));
        app.tab = ActiveTab::Usage;
        app.refresh(false);

        let rendered = render_to_string(&mut app, 140, 40);
        assert!(
            rendered.contains("Cache Hit: 75.0%"),
            "rendered:\n{rendered}"
        );
        assert!(
            rendered.contains("14d Fresh Tokens"),
            "rendered:\n{rendered}"
        );
        assert!(rendered.contains("DAILY BUDGETS"), "rendered:\n{rendered}");
        assert!(
            rendered.contains("RECENT TOKENS (14d)"),
            "rendered:\n{rendered}"
        );
    }

    fn chrono_free_today_utc() -> String {
        let analytics = t0_agents::compute_usage_analytics(&test_config(), &[], &[]);
        analytics.days[13].clone()
    }

    #[test]
    fn new_agent_and_new_review_loop_modals_validate_and_render() {
        let store = Store::open_in_memory().unwrap();
        store.create_run("r-rev", "Review Run", "Ship").unwrap();

        let mut cfg = test_config();
        cfg.profiles.push(ProfileConfig {
            key: "1".into(),
            group: "CLAUDE".into(),
            name: "claude-work".into(),
            provider: "claude".into(),
            shell_command: "claude".into(),
            spawn_args: vec!["claude".into()],
            home: None,
            env: BTreeMap::new(),
            access_mode: AccessMode::Supervised,
            billing_mode: t0_core::BillingMode::Auto,
            daily_token_budget: None,
        });

        let rec = Arc::new(RecordingBackend::default());
        let mut app = App::new(cfg, Box::new(SharedMock(rec.clone())), PathBuf::from("."));
        app.store = Some(Arc::new(store));
        app.tab = ActiveTab::Panes;

        // 1. NewAgent modal: cycle to FullAccess, require explicit second Enter confirmation, launch.
        app.handle_key(KeyCode::Char('n'), KeyModifiers::NONE);
        assert!(matches!(app.overlay, InputOverlay::NewAgent(_)));
        app.handle_key(KeyCode::Tab, KeyModifiers::NONE); // AccessMode
        app.handle_key(KeyCode::Right, KeyModifiers::NONE); // FullAccess
        app.handle_key(KeyCode::Tab, KeyModifiers::NONE); // Model
        for c in "sonnet-4".chars() {
            app.handle_key(KeyCode::Char(c), KeyModifiers::NONE);
        }
        // First Enter asks for FullAccess confirmation.
        app.handle_key(KeyCode::Enter, KeyModifiers::NONE);
        assert!(matches!(
            app.overlay,
            InputOverlay::NewAgent(ref na) if na.confirm_full_access
        ));
        let na_render = render_to_string(&mut app, 140, 40);
        assert!(
            na_render.contains("Confirm Full Access"),
            "na:\n{na_render}"
        );
        // Second Enter launches with --model sonnet-4 and --dangerously-skip-permissions.
        app.handle_key(KeyCode::Enter, KeyModifiers::NONE);
        assert!(matches!(app.overlay, InputOverlay::None));
        assert_eq!(rec.splits.lock().unwrap().len(), 1);

        // 2. NewReviewLoop modal: reject invalid base name, then create 2-round (5 tasks) loop.
        app.tab = ActiveTab::Orch;
        app.refresh(false);
        app.handle_key(KeyCode::Char('W'), KeyModifiers::NONE);
        assert!(matches!(app.overlay, InputOverlay::NewReviewLoop(_)));
        // Submit empty -> validation error stays in modal.
        app.handle_key(KeyCode::Enter, KeyModifiers::NONE);
        assert!(matches!(
            app.overlay,
            InputOverlay::NewReviewLoop(ref rl) if rl.error.is_some()
        ));
        for c in "auth-fix".chars() {
            app.handle_key(KeyCode::Char(c), KeyModifiers::NONE);
        }
        app.handle_key(KeyCode::Tab, KeyModifiers::NONE); // Spec
        for c in "Harden JWT check".chars() {
            app.handle_key(KeyCode::Char(c), KeyModifiers::NONE);
        }
        app.handle_key(KeyCode::Tab, KeyModifiers::NONE); // Rounds
        app.handle_key(KeyCode::Char('2'), KeyModifiers::NONE); // 2 rounds => 5 tasks
        let rl_render = render_to_string(&mut app, 140, 40);
        assert!(rl_render.contains("(5 tasks)"), "rl:\n{rl_render}");
        app.handle_key(KeyCode::Enter, KeyModifiers::NONE);
        app.drain_bg_results_blocking();
        assert_eq!(app.tasks.len(), 5);
    }

    #[test]
    fn diff_viewer_comment_on_deletion_sets_line_num_none_and_labels_old_line() {
        let store = Store::open_in_memory().unwrap();
        store.create_run("r1", "Run 1", "Obj").unwrap();
        store
            .create_task("t1", "r1", "Task 1", "Spec", &[])
            .unwrap();
        store
            .record_dispatch(&DispatchRecord {
                id: "d1".into(),
                task_id: "t1".into(),
                pane_id: None,
                profile: "codex".into(),
                worktree_path: None,
                branch: Some("t0/d1".into()),
                status: "completed".into(),
                started_at: 1,
                finished_at: Some(2),
                parent_dispatch_id: None,
                access_mode: Some("supervised".into()),
            })
            .unwrap();

        let rec = Arc::new(RecordingBackend::default());
        let mut app = App::new(test_config(), Box::new(SharedMock(rec)), PathBuf::from("."));
        app.store = Some(Arc::new(store));

        let raw_diff = "\
diff --git a/src/main.rs b/src/main.rs
--- a/src/main.rs
+++ b/src/main.rs
@@ -40,2 +40,2 @@
-old_fn();
+new_fn();
";
        app.overlay = InputOverlay::DiffViewer(DiffViewerState {
            dispatch_id: "d1".into(),
            title: "Diff d1".into(),
            status_short: String::new(),
            lines: diff::parse_unified_diff(raw_diff),
            truncated: false,
            cursor: 4, // "-old_fn();"
            scroll: 0,
        });
        app.handle_key(KeyCode::Char('r'), KeyModifiers::NONE);
        assert!(matches!(
            app.overlay,
            InputOverlay::DiffComment(ref dc)
                if dc.line_num.is_none() && dc.deleted_old_line == Some(40)
        ));
        for c in "check removal".chars() {
            app.handle_key(KeyCode::Char(c), KeyModifiers::NONE);
        }
        app.handle_key(KeyCode::Enter, KeyModifiers::NONE);
        app.drain_bg_results_blocking();

        let comments = app
            .store
            .as_ref()
            .unwrap()
            .list_review_comments("d1")
            .unwrap();
        assert_eq!(comments.len(), 1);
        assert_eq!(comments[0].line_num, None);
        assert!(
            comments[0]
                .body
                .contains("[deleted line L40] check removal"),
            "body={}",
            comments[0].body
        );
    }

    #[test]
    fn responsive_snapshots_do_not_panic_at_tiny_viewports() {
        let rec = Arc::new(RecordingBackend::default());
        let mut app = App::new(test_config(), Box::new(SharedMock(rec)), PathBuf::from("."));
        for (w, h) in [
            (140, 40),
            (100, 25),
            (84, 20),
            (83, 19),
            (48, 14),
            (32, 30),
            (24, 8),
        ] {
            for tab in [
                ActiveTab::Launch,
                ActiveTab::Panes,
                ActiveTab::Usage,
                ActiveTab::Orch,
                ActiveTab::Bots,
                ActiveTab::Cli,
            ] {
                app.tab = tab;
                let out = render_to_string(&mut app, w, h);
                assert!(!out.is_empty(), "empty output at {w}x{h}");
            }
        }
    }

    struct FailingSendMock {
        inner: Arc<RecordingBackend>,
        fail_after: std::sync::atomic::AtomicUsize,
    }

    impl TerminalBackend for FailingSendMock {
        fn name(&self) -> &'static str {
            "failing-mock"
        }
        fn capabilities(&self) -> Capabilities {
            SharedMock(self.inner.clone()).capabilities()
        }
        fn self_pane_id(&self) -> Option<String> {
            Some("0".into())
        }
        fn list_panes(&self) -> Result<Vec<PaneInfo>> {
            Ok(self.inner.panes.lock().unwrap().clone())
        }
        fn get_text(&self, p: &str, s: Option<i32>, e: bool) -> Result<String> {
            SharedMock(self.inner.clone()).get_text(p, s, e)
        }
        fn send_text(&self, _pane_id: &str, text: &str) -> Result<()> {
            let prev = self
                .fail_after
                .fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
            if prev == 0 {
                anyhow::bail!("mock send failed");
            }
            self.inner.sent.lock().unwrap().push(text.to_string());
            Ok(())
        }
        fn spawn_tab(&self, cwd: &Path, args: &[String]) -> Result<Option<String>> {
            SharedMock(self.inner.clone()).spawn_tab(cwd, args)
        }
        fn split_pane(
            &self,
            t: Option<&str>,
            d: SplitDirection,
            p: u8,
            c: &Path,
            a: &[String],
        ) -> Result<Option<String>> {
            SharedMock(self.inner.clone()).split_pane(t, d, p, c, a)
        }
        fn focus_pane(&self, p: &str) -> Result<()> {
            SharedMock(self.inner.clone()).focus_pane(p)
        }
        fn kill_pane(&self, p: &str) -> Result<()> {
            SharedMock(self.inner.clone()).kill_pane(p)
        }
    }

    #[test]
    fn new_agent_prompt_delivery_verifies_agent_pane_and_enforces_dir_change() {
        let base = std::env::temp_dir().join(format!("t0-tui-h2h4-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();

        let rec = Arc::new(RecordingBackend::default());
        rec.panes.lock().unwrap().push(PaneInfo {
            pane_id: "2".into(),
            tab_id: "0".into(),
            window_id: "0".into(),
            title: "pwsh".into(),
            cwd: None,
            cols: 120,
            rows: 40,
            is_active: false,
            kind: PaneKind::IdleShell,
        });

        let mut cfg = test_config();
        cfg.profiles.push(ProfileConfig {
            key: "1".into(),
            group: "CODEX".into(),
            name: "codex-work".into(),
            provider: "codex".into(),
            shell_command: "codex".into(),
            spawn_args: vec!["codex".into()],
            home: None,
            env: BTreeMap::new(),
            access_mode: AccessMode::Supervised,
            billing_mode: t0_core::BillingMode::Auto,
            daily_token_budget: None,
        });

        // 1. Work mode reusing IdleShell "2": must emit checked cd/Set-Location even when
        // target_dir == self.work_dir, AND must NOT send prompt to IdleShell!
        let mut app = App::new(cfg.clone(), Box::new(SharedMock(rec.clone())), base.clone());
        app.open_new_agent_modal();
        if let InputOverlay::NewAgent(ref mut na) = app.overlay {
            na.prompt = "fix tests".into();
        }
        app.handle_key(KeyCode::Enter, KeyModifiers::NONE);
        {
            let sent = rec.sent.lock().unwrap();
            assert_eq!(
                sent.len(),
                1,
                "prompt must not be sent to idle shell: {sent:?}"
            );
            #[cfg(windows)]
            assert!(
                sent[0].contains("Set-Location -LiteralPath")
                    && sent[0].contains("-ErrorAction Stop"),
                "missing checked Set-Location: {}",
                sent[0]
            );
            #[cfg(not(windows))]
            assert!(sent[0].starts_with("cd '"), "missing cd: {}", sent[0]);
        }
        assert!(
            app.status_msg.contains("prompt deferred"),
            "status_msg={}",
            app.status_msg
        );

        // 2. Tab mode where spawn_tab returns "20" and list_panes classifies "20" as Agent:
        // prompt IS delivered!
        rec.panes.lock().unwrap().push(PaneInfo {
            pane_id: "20".into(),
            tab_id: "1".into(),
            window_id: "0".into(),
            title: "codex".into(),
            cwd: None,
            cols: 120,
            rows: 40,
            is_active: false,
            kind: PaneKind::Agent("codex".into()),
        });
        app.mode = LaunchMode::Tab;
        app.open_new_agent_modal();
        if let InputOverlay::NewAgent(ref mut na) = app.overlay {
            na.prompt = "run audit".into();
        }
        app.handle_key(KeyCode::Enter, KeyModifiers::NONE);
        {
            let sent = rec.sent.lock().unwrap();
            assert_eq!(sent.len(), 2);
            assert!(sent[1].starts_with("run audit"));
        }
        assert!(
            app.status_msg.contains("prompt sent to #20"),
            "status_msg={}",
            app.status_msg
        );

        // 3. send_text failure on prompt surfaces error in status_msg.
        let rec_err = Arc::new(RecordingBackend::default());
        rec_err.panes.lock().unwrap().push(PaneInfo {
            pane_id: "20".into(),
            tab_id: "1".into(),
            window_id: "0".into(),
            title: "codex".into(),
            cwd: None,
            cols: 120,
            rows: 40,
            is_active: false,
            kind: PaneKind::Agent("codex".into()),
        });
        let failing = FailingSendMock {
            inner: rec_err,
            fail_after: std::sync::atomic::AtomicUsize::new(0),
        };
        let mut app_err = App::new(cfg, Box::new(failing), base.clone());
        app_err.mode = LaunchMode::Tab;
        app_err.open_new_agent_modal();
        if let InputOverlay::NewAgent(ref mut na) = app_err.overlay {
            na.prompt = "hello".into();
        }
        app_err.handle_key(KeyCode::Enter, KeyModifiers::NONE);
        assert!(app_err.status_is_error);
        assert!(
            app_err.status_msg.contains("prompt send err"),
            "status_msg={}",
            app_err.status_msg
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn filtered_sidebar_panes_matches_rendered_selection_and_action_target() {
        let base = std::env::temp_dir().join(format!("t0-tui-h3-{}", std::process::id()));
        let proj_a = base.join("alpha-proj");
        let proj_b = base.join("beta-proj");
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&proj_a).unwrap();
        std::fs::create_dir_all(&proj_b).unwrap();

        let rec = Arc::new(RecordingBackend::default());
        {
            let mut panes = rec.panes.lock().unwrap();
            // proj_a sorts BEFORE proj_b, or insert another proj_0 that would shift indices
            panes.push(PaneInfo {
                pane_id: "1".into(),
                tab_id: "0".into(),
                window_id: "0".into(),
                title: "agent-alpha".into(),
                cwd: Some(proj_a.to_string_lossy().to_string()),
                cols: 80,
                rows: 24,
                is_active: false,
                kind: PaneKind::Agent("codex".into()),
            });
            panes.push(PaneInfo {
                pane_id: "2".into(),
                tab_id: "0".into(),
                window_id: "0".into(),
                title: "agent-beta".into(),
                cwd: Some(proj_b.to_string_lossy().to_string()),
                cols: 80,
                rows: 24,
                is_active: false,
                kind: PaneKind::Agent("claude".into()),
            });
        }

        let mut app = App::new(test_config(), Box::new(SharedMock(rec)), proj_b.clone());
        app.force_sidebar = true;
        app.tab = ActiveTab::Panes;
        app.filter_project_only = true;
        app.selected_pane_id = None;
        app.selection_cleared = false;
        app.refresh(false);

        let rendered = render_to_string(&mut app, 48, 22);
        assert!(rendered.contains("agent-beta"), "rendered:\n{rendered}");
        assert!(!rendered.contains("agent-alpha"), "rendered:\n{rendered}");
        assert_eq!(
            app.selected_work_pane().map(|p| p.pane_id),
            Some("2".to_string())
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn bg_diff_and_pairing_do_not_clobber_active_modals() {
        let rec = Arc::new(RecordingBackend::default());
        let mut cfg = test_config();
        cfg.profiles.push(ProfileConfig {
            key: "1".into(),
            group: "CODEX".into(),
            name: "codex".into(),
            provider: "codex".into(),
            shell_command: "codex".into(),
            spawn_args: vec!["codex".into()],
            home: None,
            env: BTreeMap::new(),
            access_mode: AccessMode::Supervised,
            billing_mode: t0_core::BillingMode::Auto,
            daily_token_budget: None,
        });

        let mut app = App::new(cfg, Box::new(SharedMock(rec)), PathBuf::from("."));
        app.pairing_provider = Some(Arc::new(|| {
            std::thread::sleep(Duration::from_millis(80));
            Ok(("QR_DATA".into(), "http://100.64.0.1:7420".into()))
        }));

        // Trigger Pair, then open NewAgent modal before result drains.
        app.handle_key(KeyCode::Char('Q'), KeyModifiers::NONE);
        app.open_new_agent_modal();
        app.drain_bg_results_blocking();
        assert!(matches!(app.overlay, InputOverlay::NewAgent(_)));
        assert_eq!(app.status_msg, "Pairing ready (press Q)");
    }

    #[test]
    fn comment_and_review_loop_drafts_retained_on_busy_and_async_error() {
        let store = Store::open_in_memory().unwrap();
        store.create_run("r1", "Run 1", "Obj").unwrap();

        let rec = Arc::new(RecordingBackend::default());
        let mut app = App::new(test_config(), Box::new(SharedMock(rec)), PathBuf::from("."));
        app.store = Some(Arc::new(store));

        // 1. Busy worker keeps DiffComment draft open with inline error.
        app.pending = Some(PendingBgJob {
            label: "busy".into(),
            started: Instant::now(),
        });
        app.overlay = InputOverlay::DiffComment(DiffCommentState {
            dispatch_id: "d1".into(),
            file_path: "src/lib.rs".into(),
            line_num: Some(12),
            deleted_old_line: None,
            severity_idx: 1,
            send_to_pane: false,
            body: "keep my draft".into(),
            focused_field: 0,
            error: None,
            return_to: Box::new(DiffViewerState {
                dispatch_id: "d1".into(),
                title: "Diff d1".into(),
                status_short: String::new(),
                lines: Vec::new(),
                truncated: false,
                cursor: 0,
                scroll: 0,
            }),
        });
        app.handle_key(KeyCode::Enter, KeyModifiers::NONE);
        assert!(matches!(
            app.overlay,
            InputOverlay::DiffComment(ref dc)
                if dc.body == "keep my draft" && dc.error.as_deref() == Some("Busy: wait for current background action")
        ));

        // 2. Async error on ReviewLoop reopens NewReviewLoop modal with draft intact.
        app.pending = None;
        app.overlay = InputOverlay::NewReviewLoop(NewReviewLoopState {
            run_id: "missing-run".into(),
            name: "auth-fix".into(),
            spec: "Verify token check".into(),
            rounds: 2,
            focused_field: 0,
            error: None,
        });
        app.handle_key(KeyCode::Enter, KeyModifiers::NONE);
        app.drain_bg_results_blocking();
        assert!(matches!(
            app.overlay,
            InputOverlay::NewReviewLoop(ref rl)
                if rl.name == "auth-fix" && rl.spec == "Verify token check" && rl.rounds == 2 && rl.error.is_some()
        ));
    }

    #[test]
    fn scrolled_agents_list_hit_targets_match_scroll_offset() {
        let rec = Arc::new(RecordingBackend::default());
        {
            let mut panes = rec.panes.lock().unwrap();
            for idx in 0..12 {
                panes.push(PaneInfo {
                    pane_id: format!("{idx:02}"),
                    tab_id: "0".into(),
                    window_id: "0".into(),
                    title: format!("agent-{idx:02}"),
                    cwd: None,
                    cols: 80,
                    rows: 24,
                    is_active: false,
                    kind: PaneKind::Agent("codex".into()),
                });
            }
        }

        let mut app = App::new(test_config(), Box::new(SharedMock(rec)), PathBuf::from("."));
        app.tab = ActiveTab::Panes;
        // Select pane index 10 so list scrolls down when rendered at 120x22.
        for _ in 0..10 {
            app.handle_key(KeyCode::Down, KeyModifiers::NONE);
        }
        let _ = render_to_string(&mut app, 120, 22);
        let offset = app.pane_state.offset();
        assert!(offset > 0, "expected scrolled list offset > 0");

        let center_targets: Vec<(Rect, usize)> = app
            .layout_rects
            .targets
            .iter()
            .filter_map(|(r, t)| match t {
                HitTarget::CenterPane(i) => Some((*r, *i)),
                _ => None,
            })
            .collect();
        assert!(!center_targets.is_empty());
        assert_eq!(center_targets[0].1, offset);

        let first_rect = center_targets[0].0;
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: first_rect.x,
            row: first_rect.y,
            modifiers: KeyModifiers::NONE,
        });
        assert_eq!(
            app.selected_pane_id.as_deref(),
            Some(format!("{offset:02}").as_str())
        );
    }

    #[test]
    fn full_access_confirm_resets_on_edits_and_warning_stays_visible_with_long_prompt() {
        let mut cfg = test_config();
        cfg.profiles.push(ProfileConfig {
            key: "1".into(),
            group: "CODEX".into(),
            name: "codex-work".into(),
            provider: "codex".into(),
            shell_command: "codex".into(),
            spawn_args: vec!["codex".into()],
            home: None,
            env: BTreeMap::new(),
            access_mode: AccessMode::Supervised,
            billing_mode: t0_core::BillingMode::Auto,
            daily_token_budget: None,
        });
        cfg.profiles.push(ProfileConfig {
            key: "2".into(),
            group: "CLAUDE".into(),
            name: "claude-work".into(),
            provider: "claude".into(),
            shell_command: "claude".into(),
            spawn_args: vec!["claude".into()],
            home: None,
            env: BTreeMap::new(),
            access_mode: AccessMode::Supervised,
            billing_mode: t0_core::BillingMode::Auto,
            daily_token_budget: None,
        });

        let rec = Arc::new(RecordingBackend::default());
        let mut app = App::new(cfg, Box::new(SharedMock(rec)), PathBuf::from("."));
        app.open_new_agent_modal();
        if let InputOverlay::NewAgent(ref mut na) = app.overlay {
            na.access_mode = AccessMode::FullAccess;
            na.prompt = "x".repeat(220);
        }
        // Trigger confirmation prompt.
        app.handle_key(KeyCode::Enter, KeyModifiers::NONE);
        assert!(matches!(
            app.overlay,
            InputOverlay::NewAgent(ref na) if na.confirm_full_access
        ));

        // Even with a 220-char prompt at 84x20, provider-aware Codex warning stays visible!
        let rendered = render_to_string(&mut app, 84, 20);
        assert!(
            rendered.contains("--dangerously-bypass-approvals-and-sandbox"),
            "rendered:\n{rendered}"
        );

        // Editing model resets confirm_full_access.
        if let InputOverlay::NewAgent(ref mut na) = app.overlay {
            na.focused_field = 2;
        }
        app.handle_key(KeyCode::Char('o'), KeyModifiers::NONE);
        assert!(matches!(
            app.overlay,
            InputOverlay::NewAgent(ref na) if !na.confirm_full_access
        ));

        // Re-confirm, then change profile -> resets confirm_full_access.
        app.handle_key(KeyCode::Enter, KeyModifiers::NONE);
        assert!(matches!(
            app.overlay,
            InputOverlay::NewAgent(ref na) if na.confirm_full_access
        ));
        if let InputOverlay::NewAgent(ref mut na) = app.overlay {
            na.focused_field = 0;
        }
        app.handle_key(KeyCode::Right, KeyModifiers::NONE);
        assert!(matches!(
            app.overlay,
            InputOverlay::NewAgent(ref na) if !na.confirm_full_access
        ));
    }

    #[test]
    fn colon_pair_routes_to_redacted_qr_and_never_populates_cli_output() {
        let rec = Arc::new(RecordingBackend::default());
        let mut app = App::new(test_config(), Box::new(SharedMock(rec)), PathBuf::from("."));
        app.pairing_provider = Some(Arc::new(|| {
            Ok(("████\n█  █\n████".into(), "http://100.64.0.1:7420".into()))
        }));

        app.handle_key(KeyCode::Char(':'), KeyModifiers::NONE);
        for c in "pair".chars() {
            app.handle_key(KeyCode::Char(c), KeyModifiers::NONE);
        }
        app.handle_key(KeyCode::Enter, KeyModifiers::NONE);
        app.drain_bg_results_blocking();

        assert!(matches!(app.overlay, InputOverlay::QrPairing { .. }));
        assert!(app.cli_output.is_empty());

        // `pair --json` through generic CLI is refused.
        app.overlay = InputOverlay::None;
        app.handle_key(KeyCode::Char(':'), KeyModifiers::NONE);
        for c in "pair --json".chars() {
            app.handle_key(KeyCode::Char(c), KeyModifiers::NONE);
        }
        app.handle_key(KeyCode::Enter, KeyModifiers::NONE);
        app.drain_bg_results_blocking();
        assert_eq!(app.cli_ok, Some(false));
        assert!(app.cli_output.contains("refusing to run 'pair'"));
    }

    #[test]
    fn tiny_viewports_and_empty_qr_do_not_panic_and_small_qr_shows_resize_notice() {
        let rec = Arc::new(RecordingBackend::default());
        let mut app = App::new(test_config(), Box::new(SharedMock(rec)), PathBuf::from("."));

        // Tiny / degenerate viewports across every active modal.
        let overlays: Vec<fn(&mut App)> = vec![
            |a| a.overlay = InputOverlay::None,
            |a| a.overlay = InputOverlay::ChangeDir { buf: "/tmp".into() },
            |a| a.overlay = InputOverlay::Onboarding { page: 1 },
            |a| a.overlay = InputOverlay::ProjectPicker { selected: 0 },
            |a| {
                a.overlay = InputOverlay::SendPrompt {
                    pane_id: Some("1".into()),
                    run_id: None,
                    reply_to: None,
                    buf: "hi".into(),
                }
            },
            |a| {
                a.overlay = InputOverlay::GateConfirm {
                    gate_id: "g".into(),
                    run_id: "r".into(),
                    question: "q".into(),
                    options: vec!["yes".into()],
                    selected: 0,
                }
            },
            |a| {
                a.overlay = InputOverlay::FanoutConfirm {
                    run_id: "r".into(),
                    profile_name: "p".into(),
                    repo_root: PathBuf::from("."),
                    access_mode: AccessMode::Supervised,
                    max_workers: 4,
                }
            },
            |a| a.overlay = InputOverlay::CommandPalette(PaletteState::new(PaletteMode::Actions)),
            |a| {
                a.overlay = InputOverlay::DiffViewer(DiffViewerState {
                    dispatch_id: "d1".into(),
                    title: "Diff d1".into(),
                    status_short: " M a.rs".into(),
                    lines: diff::parse_unified_diff(
                        "--- a/a.rs\n+++ b/a.rs\n@@ -1 +1 @@\n-a\n+b\n",
                    ),
                    truncated: true,
                    cursor: 0,
                    scroll: 0,
                })
            },
            |a| {
                a.overlay = InputOverlay::NewAgent(NewAgentState {
                    profile_idx: 0,
                    access_mode: AccessMode::FullAccess,
                    model: String::new(),
                    prompt: String::new(),
                    dir: ".".into(),
                    focused_field: 0,
                    confirm_full_access: true,
                    error: None,
                })
            },
            |a| {
                a.overlay = InputOverlay::NewReviewLoop(NewReviewLoopState {
                    run_id: "r1".into(),
                    name: "fix".into(),
                    spec: "spec".into(),
                    rounds: 1,
                    focused_field: 0,
                    error: None,
                })
            },
            |a| {
                a.overlay = InputOverlay::QrPairing {
                    qr: String::new(),
                    addr: "http://100.64.0.1:7420".into(),
                }
            },
        ];

        for make_overlay in overlays {
            make_overlay(&mut app);
            for (w, h) in [(0, 0), (1, 1), (2, 2), (83, 19)] {
                let _ = render_to_string(&mut app, w, h);
            }
        }

        // Truncation metadata renders in DiffViewer footer without polluting parsed diff lines.
        let truncated_lines =
            diff::parse_unified_diff("--- a/a.rs\n+++ b/a.rs\n@@ -1 +1 @@\n-a\n+b\n");
        assert!(
            truncated_lines
                .iter()
                .all(|l| !l.text.contains("truncated"))
        );
        app.overlay = InputOverlay::DiffViewer(DiffViewerState {
            dispatch_id: "d1".into(),
            title: "Diff d1".into(),
            status_short: String::new(),
            lines: truncated_lines,
            truncated: true,
            cursor: 0,
            scroll: 0,
        });
        let diff_out = render_to_string(&mut app, 120, 30);
        assert!(
            diff_out.contains("[truncated at 32 KiB]"),
            "diff_out:\n{diff_out}"
        );

        // Empty QR payload renders cleanly; undersized terminal for 21-line QR shows resize notice.
        app.overlay = InputOverlay::QrPairing {
            qr: (0..21)
                .map(|_| "#".repeat(42))
                .collect::<Vec<_>>()
                .join("\n"),
            addr: "http://100.64.0.1:7420".into(),
        };
        let small_qr = render_to_string(&mut app, 50, 14);
        assert!(
            small_qr.contains("Resize terminal to view scannable QR"),
            "small_qr:\n{small_qr}"
        );
    }

    #[test]
    fn mouse_wheel_bounded_on_three_items_double_click_identity_and_sidebar_bots() {
        let base = std::env::temp_dir().join(format!("t0-tui-m10-{}", std::process::id()));
        let bots_dir = base.join("bots");
        let _ = std::fs::remove_dir_all(&base);
        for name in ["alpha", "beta"] {
            std::fs::create_dir_all(bots_dir.join(name)).unwrap();
            std::fs::write(
                bots_dir.join(name).join("bot.toml"),
                format!("name = \"{name}\"\nprofile = \"codex\"\nenabled = true\n"),
            )
            .unwrap();
        }

        let rec = Arc::new(RecordingBackend::default());
        {
            let mut panes = rec.panes.lock().unwrap();
            for id in ["1", "2", "3"] {
                panes.push(PaneInfo {
                    pane_id: id.into(),
                    tab_id: "0".into(),
                    window_id: "0".into(),
                    title: format!("p{id}"),
                    cwd: None,
                    cols: 80,
                    rows: 24,
                    is_active: false,
                    kind: PaneKind::Agent("codex".into()),
                });
            }
        }

        let mut app = App::new(
            test_config(),
            Box::new(SharedMock(rec.clone())),
            PathBuf::from("."),
        );
        app.bots_dir = bots_dir;
        app.tab = ActiveTab::Panes;
        app.refresh(false);
        let _ = render_to_string(&mut app, 140, 40);

        // ScrollDown by 3 on 3 panes clamps to index 2 (never modulo-wraps back to 0!).
        let center_rect = app
            .layout_rects
            .regions
            .iter()
            .find_map(|(r, f)| (*f == Focus::Center).then_some(*r))
            .unwrap();
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: center_rect.x + 1,
            row: center_rect.y + 1,
            modifiers: KeyModifiers::NONE,
        });
        assert_eq!(app.pane_state.selected(), Some(2));
        assert_eq!(app.selected_pane_id.as_deref(), Some("3"));

        // Stable double-click identity: click CenterPane(0) ("1"), then replace pane "1" with "00"
        // at index 0 -> second click at CenterPane(0) is NOT treated as double-click on "00".
        let row0 = app
            .layout_rects
            .targets
            .iter()
            .find_map(|(r, t)| (*t == HitTarget::CenterPane(0)).then_some(*r))
            .unwrap();
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: row0.x,
            row: row0.y,
            modifiers: KeyModifiers::NONE,
        });
        assert_eq!(app.selected_pane_id.as_deref(), Some("1"));
        rec.panes.lock().unwrap()[0].pane_id = "00".into();
        app.refresh(false);
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: row0.x,
            row: row0.y,
            modifiers: KeyModifiers::NONE,
        });
        assert_eq!(app.selected_pane_id.as_deref(), Some("00"));
        assert!(
            !app.status_msg.starts_with("Focused pane"),
            "must not fire double-click on different pane identity: {}",
            app.status_msg
        );

        // Sidebar Bots hit targets use inner() of Borders::TOP (x == 1, full inner width).
        app.force_sidebar = true;
        app.tab = ActiveTab::Bots;
        let _ = render_to_string(&mut app, 44, 24);
        let bot0 = app
            .layout_rects
            .targets
            .iter()
            .find_map(|(r, t)| (*t == HitTarget::Bot(0)).then_some(*r))
            .expect("missing Bot(0) target in sidebar");
        assert_eq!(bot0.x, 1);
        assert_eq!(bot0.width, 42);

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn status_is_error_resets_and_open_t0_editor_vs_run_t0_query() {
        let rec = Arc::new(RecordingBackend::default());
        let mut cfg = test_config();
        cfg.profiles.push(ProfileConfig {
            key: "z".into(),
            group: "CUSTOM".into(),
            name: "z-agent".into(),
            provider: "codex".into(),
            shell_command: "codex".into(),
            spawn_args: vec!["codex".into()],
            home: None,
            env: BTreeMap::new(),
            access_mode: AccessMode::Supervised,
            billing_mode: t0_core::BillingMode::Auto,
            daily_token_budget: None,
        });

        let mut app = App::new(cfg, Box::new(SharedMock(rec)), PathBuf::from("."));

        // L1: previous failed CLI command does not bleed Coral onto subsequent Refresh.
        app.cli_ok = Some(false);
        app.set_status("Err: failed", true);
        assert!(app.status_is_error);
        app.handle_key(KeyCode::Char('r'), KeyModifiers::NONE);
        assert!(!app.status_is_error);
        assert_eq!(app.status_msg, "Refreshed");

        // L2: onboarding page 1 hides [z] Zoom Center when 'z' is owned by launcher.
        app.overlay = InputOverlay::Onboarding { page: 1 };
        let guide = render_to_string(&mut app, 100, 30);
        assert!(!guide.contains("[z] Zoom Center"), "guide:\n{guide}");

        // L3: selecting "Run t0 Subcommand (:)" opens PaletteMode::T0 instead of running `t0 Subcommand`.
        app.overlay = InputOverlay::CommandPalette(PaletteState::new(PaletteMode::Actions));
        for c in "Subcommand".chars() {
            app.handle_key(KeyCode::Char(c), KeyModifiers::NONE);
        }
        app.handle_key(KeyCode::Enter, KeyModifiers::NONE);
        assert!(matches!(
            app.overlay,
            InputOverlay::CommandPalette(ref st) if st.mode == PaletteMode::T0 && st.query.is_empty()
        ));
    }
}
