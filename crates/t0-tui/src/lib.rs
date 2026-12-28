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
    widgets::{Block, Borders, List, ListItem, ListState, Paragraph},
};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use t0_core::{LaunchMode, T0Config, expand_tilde, git_branch, tailscale_ip};
use t0_terminal::{
    PaneInfo, PaneKind, TerminalBackend,
    launch::{ForceLayout, launch_in_work_area, work_panes_in_current_tab},
};

// Matte neutral graphite palette (zero neon slop)
const BG: Color = Color::Rgb(12, 12, 14);
const SURFACE: Color = Color::Rgb(20, 20, 23);
const BORDER: Color = Color::Rgb(42, 42, 48);
const FG: Color = Color::Rgb(244, 244, 245);
const FG_SEC: Color = Color::Rgb(161, 161, 170);
const FG_DIM: Color = Color::Rgb(99, 99, 110);
const SEL_BG: Color = Color::Rgb(34, 34, 40);
const GREEN: Color = Color::Rgb(16, 185, 129);
const AMBER: Color = Color::Rgb(234, 179, 8);
const SKY: Color = Color::Rgb(14, 165, 233);
const RED: Color = Color::Rgb(239, 68, 68);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActiveTab {
    Launch,
    Panes,
}

enum InputOverlay {
    None,
    ChangeDir { buf: String },
}

pub struct App {
    cfg: T0Config,
    backend: Box<dyn TerminalBackend>,
    work_dir: PathBuf,
    work_dir_changed: bool,
    branch: Option<String>,
    ts_ip: Option<String>,
    mode: LaunchMode,
    tab: ActiveTab,
    all_panes: Vec<PaneInfo>,
    pane_state: ListState,
    status_msg: String,
    overlay: InputOverlay,
    last_refresh: Instant,
}

impl App {
    pub fn new(cfg: T0Config, backend: Box<dyn TerminalBackend>, work_dir: PathBuf) -> Self {
        let mode = cfg.general.default_mode;
        let branch = git_branch(&work_dir);
        let ts_ip = tailscale_ip();
        let mut app = Self {
            cfg,
            backend,
            work_dir,
            work_dir_changed: false,
            branch,
            ts_ip,
            mode,
            tab: ActiveTab::Launch,
            all_panes: Vec::new(),
            pane_state: ListState::default(),
            status_msg: String::new(),
            overlay: InputOverlay::None,
            last_refresh: Instant::now() - Duration::from_secs(10),
        };
        app.refresh(false);
        app
    }

    fn refresh(&mut self, update_env: bool) {
        if self.backend.capabilities().can_list {
            if let Ok(panes) = self.backend.list_panes() {
                self.all_panes = panes;
            }
        }
        if update_env {
            self.branch = git_branch(&self.work_dir);
            self.ts_ip = tailscale_ip();
        }
        let work_len = self.work_panes().len();
        if work_len == 0 {
            self.pane_state.select(None);
        } else if let Some(sel) = self.pane_state.selected() {
            if sel >= work_len {
                self.pane_state.select(Some(work_len - 1));
            }
        } else {
            self.pane_state.select(Some(0));
        }
        self.last_refresh = Instant::now();
    }

    fn work_panes(&self) -> Vec<PaneInfo> {
        work_panes_in_current_tab(self.backend.as_ref(), &self.all_panes)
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
                self.tab = match self.tab {
                    ActiveTab::Launch => ActiveTab::Panes,
                    ActiveTab::Panes => ActiveTab::Launch,
                };
                self.refresh(false);
            }
            KeyCode::Char('q') | KeyCode::Char('Q') => return true,
            KeyCode::Char('s') | KeyCode::Char('S') => {
                self.mode = self.mode.next();
                self.status_msg = format!("Mode: {}", self.mode.label());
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
                let len = self.work_panes().len();
                if len > 0 {
                    let next = self.pane_state.selected().map(|i| (i + 1) % len).unwrap_or(0);
                    self.pane_state.select(Some(next));
                }
            }
            KeyCode::Up | KeyCode::Char('k') if self.tab == ActiveTab::Panes => {
                let len = self.work_panes().len();
                if len > 0 {
                    let prev = self
                        .pane_state
                        .selected()
                        .map(|i| if i == 0 { len - 1 } else { i - 1 })
                        .unwrap_or(0);
                    self.pane_state.select(Some(prev));
                }
            }
            KeyCode::Enter if self.tab == ActiveTab::Panes => {
                let panes = self.work_panes();
                if let Some(sel) = self.pane_state.selected().and_then(|i| panes.get(i)) {
                    match self.backend.focus_pane(&sel.pane_id) {
                        Ok(()) => self.status_msg = format!("Focused pane #{}", sel.pane_id),
                        Err(e) => self.status_msg = format!("Focus err: {e}"),
                    }
                }
            }
            KeyCode::Char('x') if self.tab == ActiveTab::Panes => {
                let panes = self.work_panes();
                if let Some(sel) = self.pane_state.selected().and_then(|i| panes.get(i)) {
                    match self.backend.kill_pane(&sel.pane_id) {
                        Ok(()) => {
                            self.status_msg = format!("Closed pane #{}", sel.pane_id);
                            self.refresh(false);
                        }
                        Err(e) => self.status_msg = format!("Kill err: {e}"),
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
                    self.do_launch(
                        &prof.name,
                        &prof.shell_command,
                        &prof.spawn_args,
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
                Constraint::Length(6), // Header card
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
        }
        self.render_footer(f, chunks[3]);

        if let InputOverlay::ChangeDir { ref buf } = self.overlay {
            let popup = centered_rect(area, area.width.saturating_sub(2).max(16), 3);
            let input = Paragraph::new(buf.as_str())
                .style(Style::default().fg(FG).bg(SURFACE))
                .block(
                    Block::default()
                        .title(" WorkDir (Enter / Esc) ")
                        .borders(Borders::ALL)
                        .border_style(Style::default().fg(SKY))
                        .style(Style::default().bg(SURFACE)),
                );
            f.render_widget(input, popup);
        }
    }

    fn render_header(&self, f: &mut Frame, area: Rect) {
        let work = self.work_panes();
        let idle = work.iter().filter(|p| p.kind == PaneKind::IdleShell).count();
        let agents = work
            .iter()
            .filter(|p| matches!(p.kind, PaneKind::Agent(_)))
            .count();

        let mode_color = match self.mode {
            LaunchMode::Work => GREEN,
            LaunchMode::Split => AMBER,
            LaunchMode::Tab => SKY,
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
                Span::styled("● ", Style::default().fg(GREEN)),
                Span::styled(
                    format!("{ip}:{}", self.cfg.server.port),
                    Style::default().fg(FG_SEC),
                ),
                Span::styled(
                    format!("  {}", self.backend.name()),
                    Style::default().fg(FG_DIM),
                ),
            ]),
            None => Line::from(vec![
                Span::styled("○ ", Style::default().fg(FG_DIM)),
                Span::styled(
                    format!("local  {}", self.backend.name()),
                    Style::default().fg(FG_DIM),
                ),
            ]),
        };

        let lines = vec![
            Line::from(dir_spans),
            Line::from(vec![
                Span::styled(format!("panes:{}", work.len()), Style::default().fg(FG_SEC)),
                Span::styled(format!(" agents:{agents}"), Style::default().fg(SKY)),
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
        let l_style = if self.tab == ActiveTab::Launch {
            Style::default().fg(FG).bg(SEL_BG).add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(FG_DIM)
        };
        let p_style = if self.tab == ActiveTab::Panes {
            Style::default().fg(FG).bg(SEL_BG).add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(FG_DIM)
        };
        let line = Line::from(vec![
            Span::styled(" Launch ", l_style),
            Span::raw(" "),
            Span::styled(" Panes ", p_style),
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
            let key_color = match p.provider.as_str() {
                "codex" => GREEN,
                "claude" => AMBER,
                "agy" => SKY,
                _ => FG_SEC,
            };
            lines.push(Line::from(vec![
                Span::styled(format!(" [{}] ", p.key), Style::default().fg(key_color)),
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
            Span::styled(" [q] ", Style::default().fg(RED)),
            Span::styled("shell here", Style::default().fg(FG)),
        ]));

        f.render_widget(Paragraph::new(lines), area);
    }

    fn render_panes(&mut self, f: &mut Frame, area: Rect) {
        let work = self.work_panes();
        if work.is_empty() {
            let msg = if self.backend.capabilities().can_list {
                "No work panes in this tab.\nPress 1-9 or d/e to open one."
            } else {
                "Host terminal has no pane list IPC.\nUse Launch tab (1-9, d/e/t) to spawn."
            };
            f.render_widget(
                Paragraph::new(msg).style(Style::default().fg(FG_DIM)),
                area,
            );
            return;
        }

        let items: Vec<ListItem> = work
            .iter()
            .map(|p| {
                let (dot, color) = match &p.kind {
                    PaneKind::Agent(_) => ("●", GREEN),
                    PaneKind::Tool(_) => ("●", SKY),
                    PaneKind::BusyShell => ("◐", AMBER),
                    PaneKind::IdleShell => ("○", FG_DIM),
                    PaneKind::Sidebar => ("▪", FG_DIM),
                };
                let title = if p.title.is_empty() {
                    "(shell)".to_string()
                } else {
                    p.title.clone()
                };
                ListItem::new(Line::from(vec![
                    Span::styled(format!("{dot} "), Style::default().fg(color)),
                    Span::styled(format!("#{} ", p.pane_id), Style::default().fg(FG_DIM)),
                    Span::styled(title, Style::default().fg(FG)),
                ]))
            })
            .collect();

        let list = List::new(items)
            .highlight_style(Style::default().bg(SEL_BG).add_modifier(Modifier::BOLD))
            .block(
                Block::default()
                    .title(Span::styled(
                        " Enter:focus  x:kill ",
                        Style::default().fg(FG_DIM),
                    ))
                    .borders(Borders::TOP)
                    .border_style(Style::default().fg(BORDER)),
            );
        f.render_stateful_widget(list, area, &mut self.pane_state);
    }

    fn render_footer(&self, f: &mut Frame, area: Rect) {
        let mut lines = vec![
            Line::from(vec![
                Span::styled("^Sp+hjkl ", Style::default().fg(FG_SEC)),
                Span::styled("move  ", Style::default().fg(FG_DIM)),
                Span::styled("^Sp+z ", Style::default().fg(FG_SEC)),
                Span::styled("zoom", Style::default().fg(FG_DIM)),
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
                format!("> {}", self.status_msg),
                Style::default().fg(GREEN),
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

pub fn run_sidebar(
    cfg: T0Config,
    backend: Box<dyn TerminalBackend>,
    work_dir: &Path,
) -> Result<PathBuf> {
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen)?;
    let term_backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(term_backend)?;

    let mut app = App::new(cfg, backend, work_dir.to_path_buf());
    let tick = Duration::from_millis(250);
    let refresh_every = Duration::from_millis(1500);

    let res = loop {
        terminal.draw(|f| app.render(f))?;

        if event::poll(tick)? {
            if let Event::Key(key) = event::read()? {
                if key.kind == KeyEventKind::Press && app.handle_key(key.code, key.modifiers) {
                    break Ok(app.work_dir.clone());
                }
            }
        }
        if app.last_refresh.elapsed() >= refresh_every {
            app.refresh(false);
        }
    };

    disable_raw_mode()?;
    execute!(terminal.backend_mut(), LeaveAlternateScreen)?;
    terminal.show_cursor()?;
    res
}
