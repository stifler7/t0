use anyhow::Result;
use crossterm::{
    event::{self, Event, KeyCode, KeyEventKind, KeyModifiers},
    execute,
    terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode},
};
use ratatui::{
    Frame, Terminal,
    backend::CrosstermBackend,
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Clear, List, ListItem, ListState, Paragraph, Wrap},
};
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
}

impl ActiveTab {
    fn next(self) -> Self {
        match self {
            Self::Launch => Self::Panes,
            Self::Panes => Self::Usage,
            Self::Usage => Self::Orch,
            Self::Orch => Self::Bots,
            Self::Bots => Self::Launch,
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
    ChangeDir { buf: String },
    Onboarding { page: usize },
}

pub fn onboarded_marker_path() -> PathBuf {
    expand_tilde("~/.t0/.onboarded")
}

pub fn should_show_first_run_onboarding() -> bool {
    !onboarded_marker_path().exists()
}

fn cwd_project_leaf(cwd: Option<&str>) -> String {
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

fn quota_bar(used_percent: f64) -> String {
    let clamped = used_percent.clamp(0.0, 100.0);
    let filled = ((clamped / 10.0).round() as usize).min(10);
    let empty = 10usize.saturating_sub(filled);
    format!("{}{}", "█".repeat(filled), "░".repeat(empty))
}

pub struct App {
    cfg: T0Config,
    backend: Box<dyn TerminalBackend>,
    store: Option<Store>,
    work_dir: PathBuf,
    work_dir_changed: bool,
    branch: Option<String>,
    ts_ip: Option<String>,
    mode: LaunchMode,
    access_mode: AccessMode,
    tab: ActiveTab,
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
            backend,
            store,
            work_dir,
            work_dir_changed: false,
            branch,
            ts_ip,
            mode,
            access_mode,
            tab: ActiveTab::Launch,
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
        if update_env {
            self.branch = git_branch(&self.work_dir);
            self.ts_ip = tailscale_ip();
        }
        self.sync_pane_selection();
        self.last_refresh = Instant::now();
    }

    fn sync_pane_selection(&mut self) {
        let work = self.sorted_work_panes();
        if work.is_empty() {
            self.pane_state.select(None);
            self.selected_pane_id = None;
            return;
        }
        if let Some(ref target_id) = self.selected_pane_id
            && let Some(idx) = work.iter().position(|p| &p.pane_id == target_id)
        {
            self.pane_state.select(Some(idx));
            return;
        }
        let idx = self
            .pane_state
            .selected()
            .map(|i| i.min(work.len() - 1))
            .unwrap_or(0);
        self.pane_state.select(Some(idx));
        self.selected_pane_id = Some(work[idx].pane_id.clone());
    }

    fn selected_work_pane(&self) -> Option<PaneInfo> {
        let work = self.sorted_work_panes();
        if let Some(ref target_id) = self.selected_pane_id
            && let Some(pane) = work.iter().find(|p| &p.pane_id == target_id)
        {
            return Some(pane.clone());
        }
        self.pane_state
            .selected()
            .and_then(|i| work.get(i).cloned())
    }

    fn work_panes(&self) -> Vec<PaneInfo> {
        work_panes_in_current_tab(self.backend.as_ref(), &self.all_panes)
    }

    fn sorted_work_panes(&self) -> Vec<PaneInfo> {
        let mut panes = self.work_panes();
        panes.sort_by(|a, b| {
            let la = cwd_project_leaf(a.cwd.as_deref()).to_ascii_lowercase();
            let lb = cwd_project_leaf(b.cwd.as_deref()).to_ascii_lowercase();
            la.cmp(&lb).then_with(|| a.pane_id.cmp(&b.pane_id))
        });
        panes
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

    fn dir_leaf(&self) -> String {
        self.work_dir
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| self.work_dir.to_string_lossy().to_string())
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
                            self.status_msg = format!("Dir: {}", self.dir_leaf());
                        } else {
                            self.status_msg = "Path not found".into();
                        }
                    }
                }
                KeyCode::Backspace => {
                    buf.pop();
                }
                KeyCode::Char(c) => {
                    buf.push(c);
                }
                _ => {}
            }
            return false;
        }

        match code {
            KeyCode::Tab => {
                self.tab = self.tab.next();
                self.refresh(false);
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
            KeyCode::Down | KeyCode::Char('j') if self.tab == ActiveTab::Panes => {
                let panes = self.sorted_work_panes();
                if !panes.is_empty() {
                    let next = self
                        .pane_state
                        .selected()
                        .map(|i| (i + 1) % panes.len())
                        .unwrap_or(0);
                    self.pane_state.select(Some(next));
                    self.selected_pane_id = Some(panes[next].pane_id.clone());
                }
            }
            KeyCode::Up | KeyCode::Char('k') if self.tab == ActiveTab::Panes => {
                let panes = self.sorted_work_panes();
                if !panes.is_empty() {
                    let prev = self
                        .pane_state
                        .selected()
                        .map(|i| if i == 0 { panes.len() - 1 } else { i - 1 })
                        .unwrap_or(0);
                    self.pane_state.select(Some(prev));
                    self.selected_pane_id = Some(panes[prev].pane_id.clone());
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
                            self.status_msg = format!("Project: {}", self.dir_leaf());
                        } else {
                            self.status_msg = "Pane dir not found".into();
                        }
                    } else {
                        self.status_msg = "Pane has no cwd".into();
                    }
                }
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
        let area = f.area();
        let bg_block = Block::default().style(Style::default().bg(BG));
        f.render_widget(bg_block, area);

        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(7), // Header card
                Constraint::Length(2), // Tab bar
                Constraint::Min(8),    // Main content
                Constraint::Length(4), // Footer keybinds / status
            ])
            .margin(1)
            .split(area);

        self.render_header(f, chunks[0]);
        self.render_tabs(f, chunks[1]);
        match self.tab {
            ActiveTab::Launch => self.render_launch(f, chunks[2]),
            ActiveTab::Panes => self.render_panes(f, chunks[2]),
            ActiveTab::Usage => self.render_usage(f, chunks[2]),
            ActiveTab::Orch => self.render_orch(f, chunks[2]),
            ActiveTab::Bots => self.render_bots(f, chunks[2]),
        }
        self.render_footer(f, chunks[3]);

        match self.overlay {
            InputOverlay::None => {}
            InputOverlay::ChangeDir { ref buf } => {
                let popup = centered_rect(area, area.width.saturating_sub(2).max(16), 3);
                f.render_widget(Clear, popup);
                let input = Paragraph::new(buf.as_str())
                    .style(Style::default().fg(FG).bg(SURFACE))
                    .block(
                        Block::default()
                            .title(" WorkDir (Enter / Esc) ")
                            .borders(Borders::ALL)
                            .border_style(Style::default().fg(MINT))
                            .style(Style::default().bg(SURFACE)),
                    );
                f.render_widget(input, popup);
            }
            InputOverlay::Onboarding { page } => {
                self.render_onboarding(f, area, page);
            }
        }
    }

    fn render_onboarding(&self, f: &mut Frame, area: Rect, page: usize) {
        let popup = centered_rect(
            area,
            area.width.saturating_sub(2).max(24),
            area.height.saturating_sub(4).clamp(11, 18),
        );
        f.render_widget(Clear, popup);

        let (heading, body_lines): (&str, Vec<&str>) = match page {
            0 => (
                "What is t0",
                vec![
                    "Terminal Zero. Harness Zero. Electron Zero.",
                    "",
                    "t0 launches unmodified AI CLIs in real",
                    "terminal panes with SQLite WAL state,",
                    "report-only hooks, and local MCP.",
                ],
            ),
            1 => (
                "Projects, Agents & Access",
                vec![
                    "[L] Launch profiles (1-9) & shells",
                    "[c] Change dir   [s] Work/Split/Tab",
                    "[m] Access Mode: Read-Only / Supervised",
                    "    / Full Access (bypasses prompts)",
                    "[P] Panes by project  [p] Adopt dir",
                ],
            ),
            2 => (
                "Usage, Bots & MCP",
                vec![
                    "[U] 14-day tokens & quotas (80%/95%)",
                    "[B] Bots (~/.t0/bots) & recent runs",
                    "`t0 bot run` / Telegram & webhooks",
                    "",
                    "`t0 mcp` exposes panes, orch & bots.",
                ],
            ),
            3 => (
                "Orch, Fan-out & Review",
                vec![
                    "[O] 1 orchestrator + parallel workers",
                    "`t0 orch fanout` spawns ready tasks;",
                    "`t0 orch review-loop` pairs builders",
                    "with reviewers (`diff` & `comment`).",
                    "Includes live A2A comms & gates.",
                ],
            ),
            _ => (
                "Mobile & Host Federation",
                vec![
                    "`t0 daemon --qr` starts the 6-tab PWA",
                    "over Tailscale (Agents/Chat/Orch/",
                    "Bots/Term/Usage) with Diff review.",
                    "",
                    "Use `--host <name>` across machines.",
                ],
            ),
        };

        let mut lines = vec![
            Line::from(Span::styled(
                heading,
                Style::default().fg(MINT).add_modifier(Modifier::BOLD),
            )),
            Line::raw(""),
        ];
        for l in body_lines {
            lines.push(Line::from(Span::styled(l, Style::default().fg(FG))));
        }
        lines.push(Line::raw(""));
        lines.push(Line::from(vec![
            Span::styled("<-/-> ", Style::default().fg(FG_SEC)),
            Span::styled("page  ", Style::default().fg(FG_DIM)),
            Span::styled("1-5 ", Style::default().fg(FG_SEC)),
            Span::styled("jump  ", Style::default().fg(FG_DIM)),
            Span::styled("Esc/? ", Style::default().fg(FG_SEC)),
            Span::styled("close", Style::default().fg(FG_DIM)),
        ]));

        let card = Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .style(Style::default().fg(FG).bg(SURFACE))
            .block(
                Block::default()
                    .title(Span::styled(
                        format!(" t0 Guide ({}/5) ", page.min(4) + 1),
                        Style::default().fg(MINT).add_modifier(Modifier::BOLD),
                    ))
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(MINT))
                    .style(Style::default().bg(SURFACE)),
            );
        f.render_widget(card, popup);
    }

    fn render_header(&self, f: &mut Frame, area: Rect) {
        let work = self.work_panes();
        let idle = work
            .iter()
            .filter(|p| p.kind == PaneKind::IdleShell)
            .count();
        let agents = work
            .iter()
            .filter(|p| matches!(p.kind, PaneKind::Agent(_)))
            .count();

        let mode_color = match self.mode {
            LaunchMode::Work => MINT,
            LaunchMode::Split | LaunchMode::Tab => FG,
        };
        let access_color = match self.access_mode {
            AccessMode::FullAccess => CORAL,
            AccessMode::Supervised => MINT,
            AccessMode::ReadOnly => FG_SEC,
        };

        let mut dir_spans = vec![Span::styled(
            self.dir_leaf(),
            Style::default().fg(FG).add_modifier(Modifier::BOLD),
        )];
        if let Some(ref b) = self.branch {
            dir_spans.push(Span::styled(format!(" [{b}]"), Style::default().fg(FG_SEC)));
        }

        let ts_line = match &self.ts_ip {
            Some(ip) => Line::from(vec![
                Span::styled(
                    format!("{ip}:{}", self.cfg.server.port),
                    Style::default().fg(FG_SEC),
                ),
                Span::styled(
                    format!("  {}", self.backend.name()),
                    Style::default().fg(FG_DIM),
                ),
            ]),
            None => Line::from(Span::styled(
                format!("local  {}", self.backend.name()),
                Style::default().fg(FG_DIM),
            )),
        };

        let lines = vec![
            Line::from(dir_spans),
            Line::from(vec![
                Span::styled(format!("panes:{}", work.len()), Style::default().fg(FG_SEC)),
                Span::styled(format!(" agents:{agents}"), Style::default().fg(FG)),
                Span::styled(format!(" idle:{idle}"), Style::default().fg(FG_DIM)),
            ]),
            Line::from(vec![
                Span::styled("mode:", Style::default().fg(FG_DIM)),
                Span::styled(
                    self.mode.label(),
                    Style::default().fg(mode_color).add_modifier(Modifier::BOLD),
                ),
                Span::styled(" [s]", Style::default().fg(FG_DIM)),
            ]),
            Line::from(vec![
                Span::styled("access:", Style::default().fg(FG_DIM)),
                Span::styled(
                    self.access_mode.label(),
                    Style::default()
                        .fg(access_color)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(" [m]", Style::default().fg(FG_DIM)),
            ]),
            ts_line,
        ];

        let card = Paragraph::new(lines).block(
            Block::default()
                .title(Span::styled(
                    " t0 ",
                    Style::default().fg(FG).add_modifier(Modifier::BOLD),
                ))
                .borders(Borders::ALL)
                .border_style(Style::default().fg(BORDER))
                .style(Style::default().bg(SURFACE)),
        );
        f.render_widget(card, area);
    }

    fn render_tabs(&self, f: &mut Frame, area: Rect) {
        let style_for = |t: ActiveTab| {
            if self.tab == t {
                Style::default()
                    .fg(FG)
                    .bg(SEL_BG)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(FG_DIM)
            }
        };
        let line = Line::from(vec![
            Span::styled(" L ", style_for(ActiveTab::Launch)),
            Span::styled(" P ", style_for(ActiveTab::Panes)),
            Span::styled(" U ", style_for(ActiveTab::Usage)),
            Span::styled(" O ", style_for(ActiveTab::Orch)),
            Span::styled(" B ", style_for(ActiveTab::Bots)),
            Span::styled("  [Tab]", Style::default().fg(FG_DIM)),
        ]);
        f.render_widget(Paragraph::new(line), area);
    }

    fn render_launch(&self, f: &mut Frame, area: Rect) {
        let mut lines: Vec<Line> = Vec::new();
        let mut last_group = String::new();

        for p in &self.cfg.profiles {
            if p.group != last_group {
                if !lines.is_empty() {
                    lines.push(Line::raw(""));
                }
                lines.push(Line::from(Span::styled(
                    p.group.clone(),
                    Style::default().fg(FG_DIM).add_modifier(Modifier::BOLD),
                )));
                last_group = p.group.clone();
            }
            lines.push(Line::from(vec![
                Span::styled(format!(" [{}] ", p.key), Style::default().fg(FG_SEC)),
                Span::styled(p.name.clone(), Style::default().fg(FG)),
            ]));
        }

        if !self.cfg.shells.is_empty() {
            lines.push(Line::raw(""));
            lines.push(Line::from(Span::styled(
                "SHELLS",
                Style::default().fg(FG_DIM).add_modifier(Modifier::BOLD),
            )));
            for s in &self.cfg.shells {
                lines.push(Line::from(vec![
                    Span::styled(format!(" [{}] ", s.key), Style::default().fg(FG_SEC)),
                    Span::styled(s.name.clone(), Style::default().fg(FG)),
                ]));
            }
        }

        lines.push(Line::raw(""));
        lines.push(Line::from(Span::styled(
            "LAYOUT",
            Style::default().fg(FG_DIM).add_modifier(Modifier::BOLD),
        )));
        lines.push(Line::from(vec![
            Span::styled(" [d] ", Style::default().fg(FG_SEC)),
            Span::styled("split right", Style::default().fg(FG)),
        ]));
        lines.push(Line::from(vec![
            Span::styled(" [e] ", Style::default().fg(FG_SEC)),
            Span::styled("split down", Style::default().fg(FG)),
        ]));
        lines.push(Line::from(vec![
            Span::styled(" [t] ", Style::default().fg(FG_SEC)),
            Span::styled("new tab", Style::default().fg(FG)),
        ]));
        lines.push(Line::from(vec![
            Span::styled(" [c] ", Style::default().fg(FG_SEC)),
            Span::styled("cd dir", Style::default().fg(FG)),
        ]));
        lines.push(Line::from(vec![
            Span::styled(" [r] ", Style::default().fg(FG_SEC)),
            Span::styled("refresh", Style::default().fg(FG)),
        ]));
        lines.push(Line::from(vec![
            Span::styled(" [q] ", Style::default().fg(FG_SEC)),
            Span::styled("quit", Style::default().fg(FG)),
        ]));

        f.render_widget(Paragraph::new(lines), area);
    }

    fn render_panes(&mut self, f: &mut Frame, area: Rect) {
        let work = self.sorted_work_panes();
        if work.is_empty() {
            let msg = if self.backend.capabilities().can_list {
                "No work panes in this tab.\nPress 1-9 or d/e to open one."
            } else {
                "Host terminal has no pane list IPC.\nUse Launch tab (1-9, d/e/t) to spawn."
            };
            f.render_widget(Paragraph::new(msg).style(Style::default().fg(FG_DIM)), area);
            return;
        }

        let items: Vec<ListItem> = work
            .iter()
            .map(|p| {
                let project = cwd_project_leaf(p.cwd.as_deref());
                let badge = self
                    .pane_states
                    .get(&p.pane_id)
                    .map(|st| match st.state.as_str() {
                        "waiting_approval" => ("APPR ", MINT),
                        "waiting_question" => ("ASK ", FG),
                        "working" => ("WORK ", MINT),
                        "done" => ("DONE ", FG_SEC),
                        "error" => ("ERR ", CORAL),
                        _ => ("", FG_DIM),
                    });
                let title = if p.title.is_empty() {
                    "(shell)".to_string()
                } else {
                    p.title.clone()
                };
                let mut spans = vec![
                    Span::styled(format!("#{} ", p.pane_id), Style::default().fg(FG_DIM)),
                    Span::styled(format!("[{project}] "), Style::default().fg(FG_SEC)),
                ];
                if let Some((tag, tcolor)) = badge
                    && !tag.is_empty()
                {
                    spans.push(Span::styled(
                        tag,
                        Style::default().fg(tcolor).add_modifier(Modifier::BOLD),
                    ));
                }
                spans.push(Span::styled(title, Style::default().fg(FG)));
                ListItem::new(Line::from(spans))
            })
            .collect();

        let list = List::new(items)
            .highlight_style(Style::default().bg(SEL_BG).add_modifier(Modifier::BOLD))
            .block(
                Block::default()
                    .title(Span::styled(
                        " Enter:focus  p:project  x:kill ",
                        Style::default().fg(FG_DIM),
                    ))
                    .borders(Borders::TOP)
                    .border_style(Style::default().fg(BORDER)),
            );
        f.render_stateful_widget(list, area, &mut self.pane_state);
    }

    fn render_usage(&self, f: &mut Frame, area: Rect) {
        let mut lines: Vec<Line> = Vec::new();
        lines.push(Line::from(Span::styled(
            "QUOTAS",
            Style::default().fg(FG_DIM).add_modifier(Modifier::BOLD),
        )));
        if self.quotas.is_empty() {
            lines.push(Line::from(Span::styled(
                " No quota readings yet.",
                Style::default().fg(FG_DIM),
            )));
            lines.push(Line::from(Span::styled(
                " Run `t0 usage --quotas`",
                Style::default().fg(FG_DIM),
            )));
        } else {
            for q in self.quotas.iter().take(10) {
                let (color, tag) = if q.used_percent >= 95.0 {
                    (CORAL, " PAUSE")
                } else if q.used_percent >= 80.0 {
                    (FG, " WARN")
                } else {
                    (MINT, "")
                };
                let bar = quota_bar(q.used_percent);
                lines.push(Line::from(vec![
                    Span::styled(format!(" {:<10} ", q.profile), Style::default().fg(FG)),
                    Span::styled(format!("{bar} "), Style::default().fg(color)),
                    Span::styled(
                        format!("{:>5.1}%", q.used_percent),
                        Style::default()
                            .fg(color)
                            .add_modifier(if q.used_percent >= 80.0 {
                                Modifier::BOLD
                            } else {
                                Modifier::empty()
                            }),
                    ),
                    Span::styled(
                        format!(" {}{tag}", q.window_name),
                        Style::default().fg(if q.used_percent >= 95.0 {
                            CORAL
                        } else {
                            FG_DIM
                        }),
                    ),
                ]));
            }
        }

        lines.push(Line::raw(""));
        lines.push(Line::from(Span::styled(
            "RECENT TOKENS (14d)",
            Style::default().fg(FG_DIM).add_modifier(Modifier::BOLD),
        )));
        if self.usage_daily.is_empty() {
            lines.push(Line::from(Span::styled(
                " Run `t0 usage` to scan",
                Style::default().fg(FG_DIM),
            )));
        } else {
            for row in self.usage_daily.iter().take(8) {
                let total_k = (row.input_tokens + row.output_tokens) / 1000;
                lines.push(Line::from(vec![
                    Span::styled(
                        format!(" {} ", row.day.get(5..).unwrap_or(&row.day)),
                        Style::default().fg(FG_DIM),
                    ),
                    Span::styled(format!("{:<10} ", row.profile), Style::default().fg(FG)),
                    Span::styled(format!("{total_k}k"), Style::default().fg(FG)),
                ]));
            }
        }

        let block = Paragraph::new(lines).block(
            Block::default()
                .title(Span::styled(" Usage ", Style::default().fg(FG_DIM)))
                .borders(Borders::TOP)
                .border_style(Style::default().fg(BORDER)),
        );
        f.render_widget(block, area);
    }

    fn render_orch(&self, f: &mut Frame, area: Rect) {
        let mut lines: Vec<Line> = Vec::new();
        lines.push(Line::from(Span::styled(
            "RUNS & TASKS",
            Style::default().fg(FG_DIM).add_modifier(Modifier::BOLD),
        )));
        if self.runs.is_empty() {
            lines.push(Line::from(Span::styled(
                " No orchestration runs.",
                Style::default().fg(FG_DIM),
            )));
            lines.push(Line::from(Span::styled(
                " Run `t0 orch run-create --help`",
                Style::default().fg(FG_DIM),
            )));
        } else {
            for r in self.runs.iter().take(4) {
                lines.push(Line::from(vec![
                    Span::styled(format!(" {} ", r.id), Style::default().fg(FG_SEC)),
                    Span::styled(r.name.clone(), Style::default().fg(FG)),
                ]));
                for t in self.tasks.iter().filter(|t| t.run_id == r.id).take(5) {
                    let color = match t.status.as_str() {
                        "completed" => FG_SEC,
                        "running" | "leased" => MINT,
                        "ready" => FG,
                        "failed" => CORAL,
                        _ => FG_DIM,
                    };
                    let dispatch = t
                        .owner_dispatch_id
                        .as_deref()
                        .and_then(|did| self.dispatches.iter().find(|d| d.id == did))
                        .or_else(|| self.dispatches.iter().rfind(|d| d.task_id == t.id));
                    let prefix = if t.parent_task_id.is_some() {
                        format!("     ↳ [{}] ", t.status)
                    } else {
                        format!("   [{}] ", t.status)
                    };
                    let mut spans = vec![Span::styled(prefix, Style::default().fg(color))];
                    if let Some(ref role) = t.role
                        && !role.trim().is_empty()
                    {
                        spans.push(Span::styled(
                            format!("[{role}] "),
                            Style::default().fg(FG_SEC),
                        ));
                    }
                    spans.push(Span::styled(t.name.clone(), Style::default().fg(FG_SEC)));
                    if let Some(d) = dispatch {
                        let mut meta = vec![d.profile.clone()];
                        if let Some(ref pid) = d.pane_id {
                            meta.push(format!("#{pid}"));
                        }
                        if let Some(ref br) = d.branch {
                            meta.push(br.clone());
                        }
                        spans.push(Span::styled(
                            format!(" ({})", meta.join(" ")),
                            Style::default().fg(FG_DIM),
                        ));
                        if let Some(ref am) = d.access_mode
                            && !am.trim().is_empty()
                        {
                            let (short, am_color) = match am.as_str() {
                                "read_only" => ("ro", FG_SEC),
                                "supervised" => ("sup", MINT),
                                "full_access" => ("full", CORAL),
                                other => (other, FG_DIM),
                            };
                            spans.push(Span::styled(
                                format!(" [{short}]"),
                                Style::default().fg(am_color),
                            ));
                        }
                    }
                    lines.push(Line::from(spans));
                }
            }
        }

        if !self.messages.is_empty() {
            lines.push(Line::raw(""));
            lines.push(Line::from(Span::styled(
                "A2A COMMS",
                Style::default().fg(FG).add_modifier(Modifier::BOLD),
            )));
            let mut sorted_msgs: Vec<&MessageRecord> = self.messages.iter().collect();
            sorted_msgs.sort_by_key(|m| m.id);
            let start = sorted_msgs.len().saturating_sub(6);
            for m in &sorted_msgs[start..] {
                let (tag, tcolor) = match m.kind.as_str() {
                    "ask" => (
                        format!("[ask #{}]", m.id),
                        if m.consumed { FG_DIM } else { MINT },
                    ),
                    "reply" => (
                        match m.reply_to {
                            Some(id) => format!("[reply ->#{id}]"),
                            None => "[reply]".to_string(),
                        },
                        FG_SEC,
                    ),
                    "done" => ("[done]".to_string(), MINT),
                    "failed" => ("[failed]".to_string(), CORAL),
                    other => (format!("[{other}]"), FG_DIM),
                };
                let mut spans = vec![Span::styled(
                    format!(" {tag} "),
                    Style::default().fg(tcolor).add_modifier(Modifier::BOLD),
                )];
                if let Some(ref tid) = m.task_id {
                    spans.push(Span::styled(
                        format!("{tid}: "),
                        Style::default().fg(FG_DIM),
                    ));
                }
                spans.push(Span::styled(m.body.clone(), Style::default().fg(FG)));
                lines.push(Line::from(spans));
            }
        }

        let open_gates: Vec<_> = self
            .gates
            .iter()
            .filter(|g| g.resolution.is_none())
            .collect();
        if !open_gates.is_empty() {
            lines.push(Line::raw(""));
            lines.push(Line::from(Span::styled(
                "APPROVALS",
                Style::default().fg(FG).add_modifier(Modifier::BOLD),
            )));
            for g in open_gates.iter().take(4) {
                lines.push(Line::from(vec![
                    Span::styled(format!(" ? {} ", g.id), Style::default().fg(MINT)),
                    Span::styled(g.question.clone(), Style::default().fg(FG)),
                ]));
            }
        }

        let block = Paragraph::new(lines).block(
            Block::default()
                .title(Span::styled(" Orch & A2A ", Style::default().fg(FG_DIM)))
                .borders(Borders::TOP)
                .border_style(Style::default().fg(BORDER)),
        );
        f.render_widget(block, area);
    }

    fn render_bots(&self, f: &mut Frame, area: Rect) {
        let mut lines: Vec<Line> = Vec::new();
        lines.push(Line::from(Span::styled(
            "BOTS",
            Style::default().fg(FG_DIM).add_modifier(Modifier::BOLD),
        )));
        if self.bots.is_empty() {
            lines.push(Line::from(Span::styled(
                " No bots under ~/.t0/bots/",
                Style::default().fg(FG_DIM),
            )));
            lines.push(Line::from(Span::styled(
                " Run `t0 bot init <name>`",
                Style::default().fg(FG_DIM),
            )));
        } else {
            for b in self.bots.iter().take(8) {
                let (state_lbl, state_color) = if b.enabled {
                    ("on", MINT)
                } else {
                    ("off", FG_DIM)
                };
                let sched = b.schedule.as_deref().unwrap_or("manual");
                lines.push(Line::from(vec![
                    Span::styled(format!(" {} ", b.name), Style::default().fg(FG)),
                    Span::styled(format!("[{}] ", b.profile), Style::default().fg(FG_SEC)),
                    Span::styled(format!("{sched} "), Style::default().fg(FG_DIM)),
                    Span::styled(state_lbl, Style::default().fg(state_color)),
                ]));
            }
        }

        lines.push(Line::raw(""));
        lines.push(Line::from(Span::styled(
            "RECENT RUNS",
            Style::default().fg(FG_DIM).add_modifier(Modifier::BOLD),
        )));
        if self.bot_runs.is_empty() {
            lines.push(Line::from(Span::styled(
                " No bot runs recorded.",
                Style::default().fg(FG_DIM),
            )));
        } else {
            for r in self.bot_runs.iter().take(10) {
                let scolor = match r.status.as_str() {
                    "ok" | "done" | "completed" => MINT,
                    "failed" | "error" => CORAL,
                    "running" => FG,
                    _ => FG_DIM,
                };
                let mut spans = vec![
                    Span::styled(
                        format!(" [{}] ", r.status),
                        Style::default().fg(scolor).add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(format!("{} ", r.bot_name), Style::default().fg(FG)),
                    Span::styled(format!("({})", r.trigger), Style::default().fg(FG_DIM)),
                ];
                if let Some(ref pid) = r.pane_id {
                    spans.push(Span::styled(
                        format!(" #{pid}"),
                        Style::default().fg(FG_SEC),
                    ));
                }
                if let Some(ref summary) = r.summary
                    && !summary.trim().is_empty()
                {
                    let trimmed: String = summary.trim().chars().take(28).collect();
                    spans.push(Span::styled(
                        format!(" {trimmed}"),
                        Style::default().fg(FG_DIM),
                    ));
                }
                lines.push(Line::from(spans));
            }
        }

        let block = Paragraph::new(lines).block(
            Block::default()
                .title(Span::styled(" Bots ", Style::default().fg(FG_DIM)))
                .borders(Borders::TOP)
                .border_style(Style::default().fg(BORDER)),
        );
        f.render_widget(block, area);
    }

    fn render_footer(&self, f: &mut Frame, area: Rect) {
        let mut lines = vec![
            Line::from(vec![
                Span::styled("^Sp+hjkl ", Style::default().fg(FG_SEC)),
                Span::styled("move  ", Style::default().fg(FG_DIM)),
                Span::styled("^Sp+z ", Style::default().fg(FG_SEC)),
                Span::styled("zoom  ", Style::default().fg(FG_DIM)),
                Span::styled("[?] ", Style::default().fg(FG_SEC)),
                Span::styled("guide", Style::default().fg(FG_DIM)),
            ]),
            Line::from(vec![
                Span::styled("^Sp+x ", Style::default().fg(FG_SEC)),
                Span::styled("close  ", Style::default().fg(FG_DIM)),
                Span::styled("^Sp+m ", Style::default().fg(FG_SEC)),
                Span::styled("menu", Style::default().fg(FG_DIM)),
            ]),
        ];
        if !self.status_msg.is_empty() {
            lines.push(Line::from(Span::styled(
                self.status_msg.clone(),
                Style::default().fg(MINT),
            )));
        }
        let foot = Paragraph::new(lines).block(
            Block::default()
                .borders(Borders::TOP)
                .border_style(Style::default().fg(BORDER)),
        );
        f.render_widget(foot, area);
    }
}

fn centered_rect(r: Rect, width: u16, height: u16) -> Rect {
    let w = width.min(r.width);
    let h = height.min(r.height);
    Rect {
        x: r.x + r.width.saturating_sub(w) / 2,
        y: r.y + r.height.saturating_sub(h) / 2,
        width: w,
        height: h,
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

pub fn run_sidebar(
    cfg: T0Config,
    backend: Box<dyn TerminalBackend>,
    work_dir: &Path,
) -> Result<PathBuf> {
    enable_raw_mode()?;
    let _guard = TerminalGuard;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen)?;
    let term_backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(term_backend)?;

    let mut app = App::new(cfg, backend, work_dir.to_path_buf());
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::sync::{Arc, Mutex};
    use t0_core::{GeneralConfig, HooksConfig, ProfileConfig, ServerConfig};
    use t0_terminal::{Capabilities, SplitDirection};

    #[derive(Default)]
    struct RecordingBackend {
        sent: Mutex<Vec<String>>,
        splits: Mutex<Vec<Vec<String>>>,
        panes: Mutex<Vec<PaneInfo>>,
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
            Ok(String::new())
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

        let backend = ratatui::backend::TestBackend::new(76, 28);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| app.render(f)).unwrap();

        let buf = terminal.backend().buffer();
        let mut rendered = String::new();
        for y in 0..buf.area.height {
            for x in 0..buf.area.width {
                rendered.push_str(buf[(x, y)].symbol());
            }
            rendered.push('\n');
        }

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

        let backend = ratatui::backend::TestBackend::new(60, 30);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| app.render(f)).unwrap();

        let buf = terminal.backend().buffer();
        let mut rendered = String::new();
        for y in 0..buf.area.height {
            for x in 0..buf.area.width {
                rendered.push_str(buf[(x, y)].symbol());
            }
            rendered.push('\n');
        }
        assert!(!rendered.contains("msg-02-old"), "rendered:\n{rendered}");
        assert!(rendered.contains("msg-10"), "rendered:\n{rendered}");
        assert!(rendered.contains("msg-15"), "rendered:\n{rendered}");

        app.tab = ActiveTab::Usage;
        terminal.draw(|f| app.render(f)).unwrap();
        let buf2 = terminal.backend().buffer();
        let mut rendered_usage = String::new();
        for y in 0..buf2.area.height {
            for x in 0..buf2.area.width {
                rendered_usage.push_str(buf2[(x, y)].symbol());
            }
            rendered_usage.push('\n');
        }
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

        let backend = ratatui::backend::TestBackend::new(64, 24);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| app.render(f)).unwrap();

        let buf = terminal.backend().buffer();
        let mut rendered = String::new();
        for y in 0..buf.area.height {
            for x in 0..buf.area.width {
                rendered.push_str(buf[(x, y)].symbol());
            }
            rendered.push('\n');
        }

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
}
