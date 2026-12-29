use crate::{
    ActiveTab, App, BG, BORDER, CORAL, DiffCommentState, DiffViewerState, FG, FG_DIM, FG_SEC,
    Focus, HitTarget, InputOverlay, MINT, NewAgentState, NewReviewLoopState, SEL_BG, SURFACE,
    background, cwd_project_leaf, diff, palette, quota_bar,
};
use ratatui::{
    Frame,
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{
        Block, BorderType, Borders, Clear, List, ListItem, ListState, Paragraph, Sparkline, Wrap,
    },
};
use t0_agents::{
    GuardrailDecision, QuotaStatus, compute_usage_analytics, evaluate_quota_guardrail,
};
use t0_core::{AccessMode, LaunchMode};
use t0_store::MessageRecord;
use t0_terminal::PaneKind;

pub(crate) fn render_app(app: &mut App, f: &mut Frame) {
    app.layout_rects.regions.clear();
    app.layout_rects.targets.clear();

    let area = f.area();
    let bg_block = Block::default().style(Style::default().bg(BG));
    f.render_widget(bg_block, area);

    let wide = !app.force_sidebar && area.width >= 84 && area.height >= 20;
    app.last_wide = wide;

    if wide {
        render_cockpit(app, f, area);
    } else {
        render_sidebar(app, f, area);
    }

    render_overlay(app, f, area);
}

fn same_dir(a: &std::path::Path, b: &std::path::Path) -> bool {
    #[cfg(windows)]
    {
        a.to_string_lossy()
            .eq_ignore_ascii_case(&b.to_string_lossy())
    }
    #[cfg(not(windows))]
    {
        a == b
    }
}

fn panel_block<'a>(title: Line<'a>, focused: bool) -> Block<'a> {
    Block::default()
        .title(title)
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(if focused { MINT } else { BORDER }))
        .style(Style::default().bg(SURFACE))
}

fn modal_block<'a>(title: impl Into<Line<'a>>) -> Block<'a> {
    Block::default()
        .title(title)
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(MINT))
        .style(Style::default().bg(SURFACE))
}

fn fmt_tokens(n: u64) -> String {
    if n >= 1_000_000 {
        format!("{:.1}M", n as f64 / 1_000_000.0)
    } else if n >= 1_000 {
        format!("{:.1}k", n as f64 / 1_000.0)
    } else {
        n.to_string()
    }
}

fn render_cockpit(app: &mut App, f: &mut Frame, area: Rect) {
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3), // Top bar
            Constraint::Min(10),   // 3-column or zoomed body
            Constraint::Length(3), // Bottom keybar
        ])
        .split(area);

    render_cockpit_topbar(app, f, rows[0]);

    if app.zoom_center {
        render_cockpit_center(app, f, rows[1]);
    } else {
        let left_w = ((area.width as u32 * 26 / 100) as u16).clamp(24, 32);
        let right_w = ((area.width as u32 * 24 / 100) as u16).clamp(22, 28);
        let cols = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([
                Constraint::Length(left_w),
                Constraint::Min(36),
                Constraint::Length(right_w),
            ])
            .split(rows[1]);

        render_cockpit_left_rail(app, f, cols[0]);
        render_cockpit_center(app, f, cols[1]);
        render_cockpit_right_rail(app, f, cols[2]);
    }

    render_cockpit_keybar(app, f, rows[2]);
}

fn render_cockpit_topbar(app: &mut App, f: &mut Frame, area: Rect) {
    let work = app.work_panes();
    let idle = work
        .iter()
        .filter(|p| p.kind == PaneKind::IdleShell)
        .count();
    let agents = work
        .iter()
        .filter(|p| matches!(p.kind, PaneKind::Agent(_)))
        .count();

    let mode_color = match app.mode {
        LaunchMode::Work => MINT,
        LaunchMode::Split | LaunchMode::Tab => FG,
    };
    let access_color = match app.access_mode {
        AccessMode::FullAccess => CORAL,
        AccessMode::Supervised => MINT,
        AccessMode::ReadOnly => FG_SEC,
    };

    let mut spans = vec![
        Span::styled(
            " t0 v0.4.0 ",
            Style::default().fg(MINT).add_modifier(Modifier::BOLD),
        ),
        Span::styled("│ ", Style::default().fg(BORDER)),
        Span::styled(
            app.dir_leaf(),
            Style::default().fg(FG).add_modifier(Modifier::BOLD),
        ),
    ];
    if let Some(ref b) = app.branch {
        spans.push(Span::styled(format!(" [{b}]"), Style::default().fg(FG_SEC)));
    }
    spans.push(Span::styled(" │ ", Style::default().fg(BORDER)));
    spans.push(Span::styled("Mode:", Style::default().fg(FG_DIM)));
    spans.push(Span::styled(
        app.mode.label(),
        Style::default().fg(mode_color).add_modifier(Modifier::BOLD),
    ));
    spans.push(Span::styled(" [s] │ ", Style::default().fg(FG_DIM)));
    spans.push(Span::styled("Access:", Style::default().fg(FG_DIM)));
    spans.push(Span::styled(
        app.access_mode.label(),
        Style::default()
            .fg(access_color)
            .add_modifier(Modifier::BOLD),
    ));
    spans.push(Span::styled(" [m] │ ", Style::default().fg(FG_DIM)));
    spans.push(Span::styled(
        format!("{}p/{agents}a/{idle}i", work.len()),
        Style::default().fg(FG_SEC),
    ));
    if app.zoom_center {
        spans.push(Span::styled(" │ ", Style::default().fg(BORDER)));
        spans.push(Span::styled(
            " ZOOM ",
            Style::default()
                .fg(BG)
                .bg(MINT)
                .add_modifier(Modifier::BOLD),
        ));
    }
    spans.push(Span::styled(" │ ", Style::default().fg(BORDER)));
    let ts_label = match &app.ts_ip {
        Some(ip) => format!("{ip}:{} ({})", app.cfg.server.port, app.backend.name()),
        None => format!("local ({})", app.backend.name()),
    };
    spans.push(Span::styled(ts_label, Style::default().fg(FG_SEC)));

    let bar = Paragraph::new(Line::from(spans)).block(
        Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(BORDER))
            .style(Style::default().bg(SURFACE)),
    );
    f.render_widget(bar, area);
}

fn render_cockpit_left_rail(app: &mut App, f: &mut Frame, area: Rect) {
    let split = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Percentage(45), Constraint::Percentage(55)])
        .split(area);

    // Top: PROJECTS
    app.layout_rects.regions.push((split[0], Focus::Projects));
    let cur_norm = std::fs::canonicalize(&app.work_dir).unwrap_or_else(|_| app.work_dir.clone());
    let proj_items: Vec<ListItem> = if app.projects.is_empty() {
        vec![ListItem::new(Line::from(Span::styled(
            " (no projects)",
            Style::default().fg(FG_DIM),
        )))]
    } else {
        let inner_y = split[0].y.saturating_add(1);
        let inner_h = split[0].height.saturating_sub(2);
        let inner_x = split[0].x.saturating_add(1);
        let inner_w = split[0].width.saturating_sub(2);
        for idx in 0..app.projects.len().min(inner_h as usize) {
            if inner_w > 0 {
                app.layout_rects.targets.push((
                    Rect::new(inner_x, inner_y + idx as u16, inner_w, 1),
                    HitTarget::Project(idx),
                ));
            }
        }
        app.projects
            .iter()
            .map(|proj| {
                let is_cur = same_dir(&proj.path, &cur_norm) || same_dir(&proj.path, &app.work_dir);
                let marker = if is_cur {
                    ("● ", MINT)
                } else if proj.saved {
                    ("★ ", FG_SEC)
                } else {
                    ("  ", FG_DIM)
                };
                let mut spans = vec![
                    Span::styled(marker.0, Style::default().fg(marker.1)),
                    Span::styled(
                        proj.name.clone(),
                        Style::default()
                            .fg(if is_cur { FG } else { FG_SEC })
                            .add_modifier(if is_cur {
                                Modifier::BOLD
                            } else {
                                Modifier::empty()
                            }),
                    ),
                ];
                if let Some(ref b) = proj.branch {
                    spans.push(Span::styled(format!(" [{b}]"), Style::default().fg(FG_DIM)));
                }
                if proj.pane_count > 0 {
                    spans.push(Span::styled(
                        format!(" {}p", proj.pane_count),
                        Style::default().fg(MINT),
                    ));
                }
                let item = ListItem::new(Line::from(spans));
                if is_cur {
                    item.style(Style::default().bg(SEL_BG))
                } else {
                    item
                }
            })
            .collect()
    };

    let proj_list = List::new(proj_items).block(panel_block(
        Line::from(Span::styled(
            " PROJECTS [p] ",
            Style::default()
                .fg(if app.focus == Focus::Projects {
                    MINT
                } else {
                    FG_SEC
                })
                .add_modifier(Modifier::BOLD),
        )),
        app.focus == Focus::Projects,
    ));
    f.render_widget(proj_list, split[0]);

    // Bottom: PANES
    app.layout_rects.regions.push((split[1], Focus::Panes));
    let panes = app.sorted_work_panes();
    let pane_items: Vec<ListItem> = if panes.is_empty() {
        vec![ListItem::new(Line::from(Span::styled(
            " (no work panes)",
            Style::default().fg(FG_DIM),
        )))]
    } else {
        let inner_y = split[1].y.saturating_add(1);
        let inner_h = split[1].height.saturating_sub(2);
        let inner_x = split[1].x.saturating_add(1);
        let inner_w = split[1].width.saturating_sub(2);
        for idx in 0..panes.len().min(inner_h as usize) {
            if inner_w > 0 {
                app.layout_rects.targets.push((
                    Rect::new(inner_x, inner_y + idx as u16, inner_w, 1),
                    HitTarget::Pane(idx),
                ));
            }
        }
        panes
            .iter()
            .map(|p| {
                let is_sel = app.selected_pane_id.as_deref() == Some(p.pane_id.as_str());
                let badge = pane_status_badge(app, &p.pane_id);
                let title = if p.title.is_empty() {
                    "(shell)".to_string()
                } else {
                    p.title.clone()
                };
                let mut spans = vec![Span::styled(
                    format!("#{} ", p.pane_id),
                    Style::default().fg(FG_DIM),
                )];
                if let Some((tag, tcolor)) = badge {
                    spans.push(Span::styled(
                        format!("{tag} "),
                        Style::default().fg(tcolor).add_modifier(Modifier::BOLD),
                    ));
                }
                spans.push(Span::styled(
                    title,
                    Style::default().fg(if is_sel { FG } else { FG_SEC }),
                ));
                let item = ListItem::new(Line::from(spans));
                if is_sel {
                    item.style(Style::default().bg(SEL_BG))
                } else {
                    item
                }
            })
            .collect()
    };

    let pane_list = List::new(pane_items).block(panel_block(
        Line::from(Span::styled(
            " PANES ",
            Style::default()
                .fg(if app.focus == Focus::Panes {
                    MINT
                } else {
                    FG_SEC
                })
                .add_modifier(Modifier::BOLD),
        )),
        app.focus == Focus::Panes,
    ));
    f.render_widget(pane_list, split[1]);
}

fn render_cockpit_center(app: &mut App, f: &mut Frame, area: Rect) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(2), Constraint::Min(6)])
        .split(area);

    app.layout_rects.regions.push((chunks[0], Focus::Tabs));
    let tab_style = |t: ActiveTab| {
        if app.tab == t {
            Style::default()
                .fg(MINT)
                .bg(SEL_BG)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(FG_DIM)
        }
    };

    let mut tabs: Vec<(ActiveTab, &str)> = Vec::new();
    if app.tab == ActiveTab::Launch {
        tabs.push((ActiveTab::Launch, " [L] Launch "));
    }
    tabs.extend([
        (ActiveTab::Panes, " [P] Agents "),
        (ActiveTab::Orch, " [O] Orch & A2A "),
        (ActiveTab::Bots, " [B] Bots "),
        (ActiveTab::Usage, " [U] Usage "),
        (ActiveTab::Cli, " [C] CLI "),
    ]);

    let mut tab_spans = Vec::new();
    let mut cursor_x = chunks[0].x;
    for (idx, (t, label)) in tabs.iter().enumerate() {
        if idx > 0 {
            tab_spans.push(Span::styled("│", Style::default().fg(BORDER)));
            cursor_x = cursor_x.saturating_add(1);
        }
        let w = label.chars().count() as u16;
        if cursor_x < chunks[0].x.saturating_add(chunks[0].width) && chunks[0].height > 0 {
            let clamped_w = w.min(chunks[0].x.saturating_add(chunks[0].width) - cursor_x);
            if clamped_w > 0 {
                app.layout_rects.targets.push((
                    Rect::new(cursor_x, chunks[0].y, clamped_w, 1),
                    HitTarget::Tab(*t),
                ));
            }
        }
        cursor_x = cursor_x.saturating_add(w);
        tab_spans.push(Span::styled(*label, tab_style(*t)));
    }

    let tab_bar = Paragraph::new(Line::from(tab_spans)).block(
        Block::default()
            .borders(Borders::BOTTOM)
            .border_style(Style::default().fg(BORDER)),
    );
    f.render_widget(tab_bar, chunks[0]);

    match app.tab {
        ActiveTab::Panes => render_cockpit_agents(app, f, chunks[1]),
        ActiveTab::Orch => {
            app.layout_rects.regions.push((chunks[1], Focus::Center));
            render_orch_content(app, f, chunks[1], true);
        }
        ActiveTab::Bots => {
            app.layout_rects.regions.push((chunks[1], Focus::Bots));
            render_bots_content(app, f, chunks[1], true);
        }
        ActiveTab::Usage => {
            app.layout_rects.regions.push((chunks[1], Focus::Center));
            render_usage_content(app, f, chunks[1], true);
        }
        ActiveTab::Cli => {
            app.layout_rects.regions.push((chunks[1], Focus::Center));
            render_cli_content(app, f, chunks[1]);
        }
        ActiveTab::Launch => {
            app.layout_rects.regions.push((chunks[1], Focus::Center));
            render_launch_content(app, f, chunks[1], true);
        }
    }
}

fn render_cockpit_agents(app: &mut App, f: &mut Frame, area: Rect) {
    let split = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Percentage(42), Constraint::Percentage(58)])
        .split(area);

    app.layout_rects.regions.push((split[0], Focus::Center));
    app.layout_rects.regions.push((split[1], Focus::Preview));

    let visible = app.visible_work_panes();
    let filter_badge = if app.filter_project_only {
        " [proj-only]"
    } else {
        ""
    };
    let list_title =
        format!(" Agents{filter_badge} (Enter:focus i:send y:appr N:deny x:kill F:filter) ");

    if visible.is_empty() {
        let msg = if app.backend.capabilities().can_list {
            if app.filter_project_only {
                "No panes in current project. Press [F] to show all panes."
            } else {
                "No work panes in this tab. Press [n] or 1-9 in Quick Launch."
            }
        } else {
            "Host terminal has no pane list IPC. Use Quick Launch (1-9, d/e/t)."
        };
        let empty = Paragraph::new(msg)
            .style(Style::default().fg(FG_DIM))
            .block(panel_block(
                Line::from(Span::styled(list_title, Style::default().fg(FG_SEC))),
                app.focus == Focus::Center,
            ));
        f.render_widget(empty, split[0]);
    } else {
        let block = panel_block(
            Line::from(Span::styled(list_title, Style::default().fg(FG_SEC))),
            app.focus == Focus::Center,
        );
        let inner = block.inner(split[0]);
        let items: Vec<ListItem> = visible
            .iter()
            .map(|p| {
                let project = cwd_project_leaf(p.cwd.as_deref());
                let badge = pane_status_badge(app, &p.pane_id);
                let title = if p.title.is_empty() {
                    "(shell)".to_string()
                } else {
                    p.title.clone()
                };
                let mut spans = vec![
                    Span::styled(format!("#{} ", p.pane_id), Style::default().fg(FG_DIM)),
                    Span::styled(format!("[{project}] "), Style::default().fg(FG_SEC)),
                ];
                if let Some((tag, tcolor)) = badge {
                    spans.push(Span::styled(
                        format!("{tag} "),
                        Style::default().fg(tcolor).add_modifier(Modifier::BOLD),
                    ));
                }
                spans.push(Span::styled(title, Style::default().fg(FG)));
                ListItem::new(Line::from(spans))
            })
            .collect();

        let list = List::new(items)
            .highlight_style(Style::default().bg(SEL_BG).add_modifier(Modifier::BOLD))
            .block(block);
        f.render_stateful_widget(list, split[0], &mut app.pane_state);

        let offset = app.pane_state.offset();
        let visible_rows = (inner.height as usize).min(visible.len().saturating_sub(offset));
        if inner.width > 0 {
            for row in 0..visible_rows {
                app.layout_rects.targets.push((
                    Rect::new(inner.x, inner.y + row as u16, inner.width, 1),
                    HitTarget::CenterPane(offset + row),
                ));
            }
        }
    }

    // Bottom preview: live terminal output or confined chat transcript
    let inner_h = split[1].height.saturating_sub(2) as usize;
    let preview_focused = app.focus == Focus::Preview;
    if app.preview_chat {
        let title = " Chat Transcript [v:terminal] ";
        let lines: Vec<Line> = if app.preview_chat_lines.is_empty() {
            vec![Line::from(Span::styled(
                "No confined chat transcript for selected pane.",
                Style::default().fg(FG_DIM),
            ))]
        } else {
            let max_end = app.preview_chat_lines.len();
            let offset = (app.preview_scroll as usize).min(max_end.saturating_sub(inner_h.max(1)));
            let end = max_end.saturating_sub(offset);
            let start = end.saturating_sub(inner_h.max(1));
            app.preview_chat_lines[start..end]
                .iter()
                .map(|l| {
                    let color = if l.starts_with("you >") {
                        MINT
                    } else if l.starts_with("[err]") {
                        CORAL
                    } else if l.starts_with("[ok]") {
                        FG_SEC
                    } else if l.starts_with("[?]") {
                        MINT
                    } else {
                        FG
                    };
                    Line::from(Span::styled(l.as_str(), Style::default().fg(color)))
                })
                .collect()
        };
        let card = Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .block(panel_block(
                Line::from(Span::styled(title, Style::default().fg(MINT))),
                preview_focused,
            ));
        f.render_widget(card, split[1]);
    } else {
        let title = " Terminal Output [v:chat] ";
        let lines: Vec<Line> = if app.preview_text.trim().is_empty() {
            vec![Line::from(Span::styled(
                "No terminal output captured for selected pane.",
                Style::default().fg(FG_DIM),
            ))]
        } else {
            let raw_lines: Vec<&str> = app.preview_text.lines().collect();
            let max_end = raw_lines.len();
            let offset = (app.preview_scroll as usize).min(max_end.saturating_sub(inner_h.max(1)));
            let end = max_end.saturating_sub(offset);
            let start = end.saturating_sub(inner_h.max(1));
            raw_lines[start..end]
                .iter()
                .map(|l| Line::from(Span::styled(*l, Style::default().fg(FG))))
                .collect()
        };
        let card = Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .block(panel_block(
                Line::from(Span::styled(title, Style::default().fg(FG_SEC))),
                preview_focused,
            ));
        f.render_widget(card, split[1]);
    }
}

fn render_cli_content(app: &App, f: &mut Frame, area: Rect) {
    let badge = match app.cli_ok {
        Some(true) => Span::styled(
            " OK ",
            Style::default().fg(MINT).add_modifier(Modifier::BOLD),
        ),
        Some(false) => Span::styled(
            " ERR ",
            Style::default().fg(CORAL).add_modifier(Modifier::BOLD),
        ),
        None => Span::styled(" IDLE ", Style::default().fg(FG_DIM)),
    };

    let header_cmd = if app.cli_last_cmd.is_empty() {
        "Press [:] for `t0 <args>` or [!] for `<shell>`".to_string()
    } else {
        app.cli_last_cmd.clone()
    };

    let mut lines = vec![
        Line::from(vec![
            badge,
            Span::styled(" ", Style::default()),
            Span::styled(
                header_cmd,
                Style::default().fg(FG).add_modifier(Modifier::BOLD),
            ),
        ]),
        Line::from(Span::styled(
            "─".repeat(area.width.saturating_sub(4).max(12) as usize),
            Style::default().fg(BORDER),
        )),
    ];

    if app.cli_output.is_empty() {
        lines.push(Line::from(Span::styled(
            "Examples: `:usage --quotas`, `:panes`, `:orch runs`, `!git status`",
            Style::default().fg(FG_DIM),
        )));
    } else {
        for l in app.cli_output.lines() {
            lines.push(Line::from(Span::styled(l, Style::default().fg(FG_SEC))));
        }
    }

    let card = Paragraph::new(lines)
        .wrap(Wrap { trim: false })
        .scroll((app.cli_scroll, 0))
        .block(panel_block(
            Line::from(Span::styled(
                " CLI Output (:t0 !shell j/k:scroll) ",
                Style::default().fg(FG_SEC),
            )),
            app.focus == Focus::Center,
        ));
    f.render_widget(card, area);
}

fn render_cockpit_right_rail(app: &mut App, f: &mut Frame, area: Rect) {
    let split = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Percentage(58), Constraint::Percentage(42)])
        .split(area);

    // Top: QUICK LAUNCH
    app.layout_rects
        .regions
        .push((split[0], Focus::QuickLaunch));
    let mut launch_lines: Vec<Line> = Vec::new();
    let mut last_group = String::new();
    let inner_x = split[0].x.saturating_add(1);
    let inner_y = split[0].y.saturating_add(1);
    let inner_w = split[0].width.saturating_sub(2);
    let inner_h = split[0].height.saturating_sub(2) as usize;

    let mut push_target = |row_idx: usize, target: HitTarget| {
        if row_idx < inner_h && inner_w > 0 {
            app.layout_rects.targets.push((
                Rect::new(inner_x, inner_y + row_idx as u16, inner_w, 1),
                target,
            ));
        }
    };

    for (idx, p) in app.cfg.profiles.iter().enumerate() {
        if p.group != last_group {
            launch_lines.push(Line::from(Span::styled(
                p.group.clone(),
                Style::default().fg(FG_DIM).add_modifier(Modifier::BOLD),
            )));
            last_group = p.group.clone();
        }
        push_target(launch_lines.len(), HitTarget::Profile(idx));
        launch_lines.push(Line::from(vec![
            Span::styled(format!("[{}] ", p.key), Style::default().fg(MINT)),
            Span::styled(p.name.clone(), Style::default().fg(FG)),
        ]));
    }
    if !app.cfg.shells.is_empty() {
        launch_lines.push(Line::from(Span::styled(
            "SHELLS",
            Style::default().fg(FG_DIM).add_modifier(Modifier::BOLD),
        )));
        for (idx, s) in app.cfg.shells.iter().enumerate() {
            push_target(launch_lines.len(), HitTarget::Shell(idx));
            launch_lines.push(Line::from(vec![
                Span::styled(format!("[{}] ", s.key), Style::default().fg(FG_SEC)),
                Span::styled(s.name.clone(), Style::default().fg(FG)),
            ]));
        }
    }
    launch_lines.push(Line::from(Span::styled(
        "SPLIT / TAB",
        Style::default().fg(FG_DIM).add_modifier(Modifier::BOLD),
    )));
    launch_lines.push(Line::from(vec![
        Span::styled("[d]", Style::default().fg(FG_SEC)),
        Span::styled(" right ", Style::default().fg(FG_DIM)),
        Span::styled("[e]", Style::default().fg(FG_SEC)),
        Span::styled(" down ", Style::default().fg(FG_DIM)),
        Span::styled("[t]", Style::default().fg(FG_SEC)),
        Span::styled(" tab", Style::default().fg(FG_DIM)),
    ]));

    let quick = Paragraph::new(launch_lines).block(panel_block(
        Line::from(Span::styled(
            " QUICK LAUNCH ",
            Style::default()
                .fg(if app.focus == Focus::QuickLaunch {
                    MINT
                } else {
                    FG_SEC
                })
                .add_modifier(Modifier::BOLD),
        )),
        app.focus == Focus::QuickLaunch,
    ));
    f.render_widget(quick, split[0]);

    // Bottom: QUOTAS (top 5 compact 10-cell bars)
    app.layout_rects.regions.push((split[1], Focus::Quotas));
    let mut q_lines: Vec<Line> = Vec::new();
    if app.quotas.is_empty() {
        q_lines.push(Line::from(Span::styled(
            "No quota readings.",
            Style::default().fg(FG_DIM),
        )));
        q_lines.push(Line::from(Span::styled(
            "Press [U] then [R]",
            Style::default().fg(FG_DIM),
        )));
    } else {
        for q in app.quotas.iter().take(5) {
            let color = if q.used_percent >= 95.0 {
                CORAL
            } else if q.used_percent >= 80.0 {
                FG
            } else {
                MINT
            };
            let bar = quota_bar(q.used_percent);
            q_lines.push(Line::from(vec![
                Span::styled(format!("{} ", q.profile), Style::default().fg(FG)),
                Span::styled(
                    format!("{:>4.0}%", q.used_percent),
                    Style::default().fg(color).add_modifier(Modifier::BOLD),
                ),
            ]));
            q_lines.push(Line::from(vec![
                Span::styled(bar, Style::default().fg(color)),
                Span::styled(format!(" {}", q.window_name), Style::default().fg(FG_DIM)),
            ]));
        }
    }

    let quotas_card = Paragraph::new(q_lines).block(panel_block(
        Line::from(Span::styled(
            " QUOTAS ",
            Style::default()
                .fg(if app.focus == Focus::Quotas {
                    MINT
                } else {
                    FG_SEC
                })
                .add_modifier(Modifier::BOLD),
        )),
        app.focus == Focus::Quotas,
    ));
    f.render_widget(quotas_card, split[1]);
}

fn render_cockpit_keybar(app: &App, f: &mut Frame, area: Rect) {
    let mut items: Vec<(&str, &str)> = vec![("^K", "palette")];
    if !app.key_owned_by_launcher('z') {
        items.push(("z", "zoom"));
    }
    items.push(("n", "new"));
    items.push(("Q", "qr"));

    match app.tab {
        ActiveTab::Panes => {
            items.extend([
                ("Enter", "focus"),
                ("i", "send"),
                ("v", "chat"),
                ("y/N", "appr"),
                ("x", "kill"),
                ("F", "filter"),
            ]);
        }
        ActiveTab::Orch => {
            items.extend([
                ("i", "reply"),
                ("v", "diff"),
                ("G", "gate"),
                ("F", "fanout"),
                ("W", "review"),
            ]);
        }
        ActiveTab::Bots => {
            items.extend([("j/k", "sel"), ("Enter", "run")]);
        }
        ActiveTab::Usage => {
            items.extend([("R", "quotas"), ("r", "refresh")]);
        }
        ActiveTab::Cli => {
            items.extend([(":", "t0"), ("!", "shell"), ("j/k", "scroll")]);
        }
        ActiveTab::Launch => {
            items.extend([("1-9", "launch"), ("d/e/t", "split"), ("s/m", "mode")]);
        }
    }
    items.push(("?", "guide"));
    items.push(("q", "quit"));

    let max_w = area.width.saturating_sub(2) as usize;
    let mut used_w = 1usize; // leading space
    let mut hint_spans = vec![Span::raw(" ")];
    for (k, lbl) in items {
        let seg_len = 1 + k.chars().count() + 1 + lbl.chars().count() + 1;
        if used_w + seg_len > max_w {
            break;
        }
        hint_spans.push(Span::styled(format!("[{k}]"), Style::default().fg(MINT)));
        hint_spans.push(Span::styled(format!("{lbl} "), Style::default().fg(FG_DIM)));
        used_w += seg_len;
    }

    let status_line = if let Some(ref pending) = app.pending {
        let spin = background::spinner_frame(pending.started);
        let mut spans = vec![
            Span::styled(
                format!(" {spin} "),
                Style::default().fg(MINT).add_modifier(Modifier::BOLD),
            ),
            Span::styled(pending.label.clone(), Style::default().fg(MINT)),
        ];
        if !app.status_msg.is_empty() {
            spans.push(Span::styled("  │ ", Style::default().fg(BORDER)));
            spans.push(Span::styled(
                app.status_msg.clone(),
                Style::default().fg(FG_SEC),
            ));
        }
        Line::from(spans)
    } else {
        let status_color = if app.status_is_error { CORAL } else { MINT };
        Line::from(Span::styled(
            format!(" {}", app.status_msg),
            Style::default().fg(status_color),
        ))
    };

    let bar = Paragraph::new(vec![Line::from(hint_spans), status_line]).block(
        Block::default()
            .borders(Borders::TOP)
            .border_style(Style::default().fg(BORDER)),
    );
    f.render_widget(bar, area);
}

fn pane_status_badge(app: &App, pane_id: &str) -> Option<(&'static str, Color)> {
    app.pane_states
        .get(pane_id)
        .and_then(|st| match st.state.as_str() {
            "waiting_approval" => Some(("APPR", MINT)),
            "waiting_question" => Some(("ASK", FG)),
            "working" => Some(("WORK", MINT)),
            "done" => Some(("DONE", FG_SEC)),
            "error" => Some(("ERR", CORAL)),
            _ => None,
        })
}

fn render_sidebar(app: &mut App, f: &mut Frame, area: Rect) {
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

    render_sidebar_header(app, f, chunks[0]);
    render_sidebar_tabs(app, f, chunks[1]);
    match app.tab {
        ActiveTab::Launch => render_launch_content(app, f, chunks[2], false),
        ActiveTab::Panes => render_sidebar_panes(app, f, chunks[2]),
        ActiveTab::Usage => render_usage_content(app, f, chunks[2], false),
        ActiveTab::Orch => render_orch_content(app, f, chunks[2], false),
        ActiveTab::Bots => render_bots_content(app, f, chunks[2], false),
        ActiveTab::Cli => render_cli_content(app, f, chunks[2]),
    }
    render_sidebar_footer(app, f, chunks[3]);
}

fn render_sidebar_header(app: &App, f: &mut Frame, area: Rect) {
    let work = app.work_panes();
    let idle = work
        .iter()
        .filter(|p| p.kind == PaneKind::IdleShell)
        .count();
    let agents = work
        .iter()
        .filter(|p| matches!(p.kind, PaneKind::Agent(_)))
        .count();

    let mode_color = match app.mode {
        LaunchMode::Work => MINT,
        LaunchMode::Split | LaunchMode::Tab => FG,
    };
    let access_color = match app.access_mode {
        AccessMode::FullAccess => CORAL,
        AccessMode::Supervised => MINT,
        AccessMode::ReadOnly => FG_SEC,
    };

    let mut dir_spans = vec![Span::styled(
        app.dir_leaf(),
        Style::default().fg(FG).add_modifier(Modifier::BOLD),
    )];
    if let Some(ref b) = app.branch {
        dir_spans.push(Span::styled(format!(" [{b}]"), Style::default().fg(FG_SEC)));
    }

    let ts_line = match &app.ts_ip {
        Some(ip) => Line::from(vec![
            Span::styled(
                format!("{ip}:{}", app.cfg.server.port),
                Style::default().fg(FG_SEC),
            ),
            Span::styled(
                format!("  {}", app.backend.name()),
                Style::default().fg(FG_DIM),
            ),
        ]),
        None => Line::from(Span::styled(
            format!("local  {}", app.backend.name()),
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
                app.mode.label(),
                Style::default().fg(mode_color).add_modifier(Modifier::BOLD),
            ),
            Span::styled(" [s]", Style::default().fg(FG_DIM)),
        ]),
        Line::from(vec![
            Span::styled("access:", Style::default().fg(FG_DIM)),
            Span::styled(
                app.access_mode.label(),
                Style::default()
                    .fg(access_color)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(" [m]", Style::default().fg(FG_DIM)),
        ]),
        ts_line,
    ];

    let card = Paragraph::new(lines).block(panel_block(
        Line::from(Span::styled(
            " t0 ",
            Style::default().fg(FG).add_modifier(Modifier::BOLD),
        )),
        false,
    ));
    f.render_widget(card, area);
}

fn render_sidebar_tabs(app: &mut App, f: &mut Frame, area: Rect) {
    let style_for = |t: ActiveTab| {
        if app.tab == t {
            Style::default()
                .fg(FG)
                .bg(SEL_BG)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(FG_DIM)
        }
    };
    let tabs = [
        (ActiveTab::Launch, " L "),
        (ActiveTab::Panes, " P "),
        (ActiveTab::Usage, " U "),
        (ActiveTab::Orch, " O "),
        (ActiveTab::Bots, " B "),
    ];
    let mut x = area.x;
    for (t, lbl) in tabs {
        let w = lbl.chars().count() as u16;
        if x < area.x.saturating_add(area.width) && area.height > 0 {
            let cw = w.min(area.x.saturating_add(area.width) - x);
            if cw > 0 {
                app.layout_rects
                    .targets
                    .push((Rect::new(x, area.y, cw, 1), HitTarget::Tab(t)));
            }
        }
        x = x.saturating_add(w);
    }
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

fn render_launch_content(app: &App, f: &mut Frame, area: Rect, cockpit: bool) {
    let mut lines: Vec<Line> = Vec::new();
    let mut last_group = String::new();

    for p in &app.cfg.profiles {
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

    if !app.cfg.shells.is_empty() {
        lines.push(Line::raw(""));
        lines.push(Line::from(Span::styled(
            "SHELLS",
            Style::default().fg(FG_DIM).add_modifier(Modifier::BOLD),
        )));
        for s in &app.cfg.shells {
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
    for (k, lbl) in [
        ("n", "new agent"),
        ("d", "split right"),
        ("e", "split down"),
        ("t", "new tab"),
        ("c", "cd dir"),
        ("r", "refresh"),
        ("q", "quit"),
    ] {
        lines.push(Line::from(vec![
            Span::styled(format!(" [{k}] "), Style::default().fg(FG_SEC)),
            Span::styled(lbl, Style::default().fg(FG)),
        ]));
    }

    if cockpit {
        let card = Paragraph::new(lines).block(panel_block(
            Line::from(Span::styled(" Quick Launch ", Style::default().fg(FG_SEC))),
            app.focus == Focus::Center,
        ));
        f.render_widget(card, area);
    } else {
        f.render_widget(Paragraph::new(lines), area);
    }
}

fn render_sidebar_panes(app: &mut App, f: &mut Frame, area: Rect) {
    let work = app.visible_work_panes();
    if work.is_empty() {
        let msg = if app.backend.capabilities().can_list {
            if app.filter_project_only {
                "No panes in current project.\nPress [F] to show all panes."
            } else {
                "No work panes in this tab.\nPress 1-9 or d/e to open one."
            }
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
            let badge = pane_status_badge(app, &p.pane_id);
            let title = if p.title.is_empty() {
                "(shell)".to_string()
            } else {
                p.title.clone()
            };
            let mut spans = vec![
                Span::styled(format!("#{} ", p.pane_id), Style::default().fg(FG_DIM)),
                Span::styled(format!("[{project}] "), Style::default().fg(FG_SEC)),
            ];
            if let Some((tag, tcolor)) = badge {
                spans.push(Span::styled(
                    format!("{tag} "),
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
    f.render_stateful_widget(list, area, &mut app.pane_state);
}

fn render_usage_content(app: &App, f: &mut Frame, area: Rect, cockpit: bool) {
    let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let quota_statuses: Vec<QuotaStatus> = app
        .quotas
        .iter()
        .map(|r| QuotaStatus {
            profile: r.profile.clone(),
            provider: r.provider.clone(),
            window_name: r.window_name.clone(),
            used_percent: r.used_percent,
            reset_at: r.reset_at.clone(),
            source: r.source.clone(),
            guardrail: evaluate_quota_guardrail(r.used_percent),
            stale: now_secs.saturating_sub(r.recorded_at) > 15 * 60,
        })
        .collect();
    let analytics = compute_usage_analytics(&app.cfg, &app.usage_daily, &quota_statuses);

    let title = if cockpit {
        " Usage & Quotas (R:refresh quotas) "
    } else {
        " Usage "
    };
    let outer_block = if cockpit {
        panel_block(
            Line::from(Span::styled(title, Style::default().fg(FG_DIM))),
            app.focus == Focus::Center,
        )
    } else {
        Block::default()
            .title(Span::styled(title, Style::default().fg(FG_DIM)))
            .borders(Borders::TOP)
            .border_style(Style::default().fg(BORDER))
    };
    let inner = outer_block.inner(area);
    f.render_widget(outer_block, area);

    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let spark_h = if inner.height >= 8 { 3 } else { 0 };
    let sections = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Length(spark_h),
            Constraint::Min(1),
        ])
        .split(inner);

    let cache_pct = match analytics.cache_hit_ratio {
        Some(r) => format!("{:.1}%", r * 100.0),
        None => "n/a".to_string(),
    };
    let summary_line = Line::from(vec![
        Span::styled("Today: ", Style::default().fg(FG_DIM)),
        Span::styled(
            fmt_tokens(analytics.today_tokens),
            Style::default().fg(MINT).add_modifier(Modifier::BOLD),
        ),
        Span::styled(" fresh  │  Cache Hit: ", Style::default().fg(FG_DIM)),
        Span::styled(
            cache_pct,
            Style::default().fg(FG).add_modifier(Modifier::BOLD),
        ),
    ]);
    f.render_widget(Paragraph::new(summary_line), sections[0]);

    if spark_h > 0 && sections[1].width > 0 && sections[1].height > 0 {
        let spark = Sparkline::default()
            .data(analytics.daily_tokens)
            .style(Style::default().fg(MINT))
            .block(
                Block::default()
                    .title(Span::styled(
                        " 14d Fresh Tokens ",
                        Style::default().fg(FG_DIM),
                    ))
                    .borders(Borders::BOTTOM)
                    .border_style(Style::default().fg(BORDER)),
            );
        f.render_widget(spark, sections[1]);
    }

    let mut lines: Vec<Line> = Vec::new();
    lines.push(Line::from(Span::styled(
        "QUOTAS",
        Style::default().fg(FG_DIM).add_modifier(Modifier::BOLD),
    )));
    if app.quotas.is_empty() {
        lines.push(Line::from(Span::styled(
            " No quota readings yet.",
            Style::default().fg(FG_DIM),
        )));
        lines.push(Line::from(Span::styled(
            if cockpit {
                " Press [R] or run `t0 usage --quotas`"
            } else {
                " Run `t0 usage --quotas`"
            },
            Style::default().fg(FG_DIM),
        )));
    } else {
        for q in app.quotas.iter().take(6) {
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

    let budgeted: Vec<_> = analytics
        .profiles
        .iter()
        .filter(|p| p.daily_token_budget.is_some() || p.today_tokens > 0)
        .collect();
    if !budgeted.is_empty() {
        lines.push(Line::raw(""));
        lines.push(Line::from(Span::styled(
            "DAILY BUDGETS",
            Style::default().fg(FG_DIM).add_modifier(Modifier::BOLD),
        )));
        for p in budgeted.iter().take(6) {
            let mut spans = vec![
                Span::styled(format!(" {:<10} ", p.profile), Style::default().fg(FG)),
                Span::styled(
                    format!("{} ", fmt_tokens(p.today_tokens)),
                    Style::default().fg(FG_SEC),
                ),
            ];
            if let Some(budget) = p.daily_token_budget {
                let pct = p.budget_used_pct.unwrap_or(100.0);
                let bcolor = match p.guardrail {
                    GuardrailDecision::Pause(_) => CORAL,
                    GuardrailDecision::Warn(_) => FG,
                    GuardrailDecision::Allow => MINT,
                };
                spans.push(Span::styled(
                    format!("{} ", quota_bar(pct)),
                    Style::default().fg(bcolor),
                ));
                spans.push(Span::styled(
                    format!("/{} ({:.0}%)", fmt_tokens(budget), pct),
                    Style::default().fg(bcolor),
                ));
            }
            lines.push(Line::from(spans));
        }
    }

    lines.push(Line::raw(""));
    lines.push(Line::from(Span::styled(
        "RECENT TOKENS (14d)",
        Style::default().fg(FG_DIM).add_modifier(Modifier::BOLD),
    )));
    if app.usage_daily.is_empty() {
        lines.push(Line::from(Span::styled(
            " Run `t0 usage` to scan",
            Style::default().fg(FG_DIM),
        )));
    } else {
        for row in app.usage_daily.iter().take(6) {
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

    f.render_widget(Paragraph::new(lines), sections[2]);
}

fn render_orch_content(app: &App, f: &mut Frame, area: Rect, cockpit: bool) {
    let mut lines: Vec<Line> = Vec::new();
    lines.push(Line::from(Span::styled(
        "RUNS & TASKS",
        Style::default().fg(FG_DIM).add_modifier(Modifier::BOLD),
    )));
    if app.runs.is_empty() {
        lines.push(Line::from(Span::styled(
            " No orchestration runs.",
            Style::default().fg(FG_DIM),
        )));
        lines.push(Line::from(Span::styled(
            " Run `t0 orch run-create --help`",
            Style::default().fg(FG_DIM),
        )));
    } else {
        for r in app.runs.iter().take(4) {
            lines.push(Line::from(vec![
                Span::styled(format!(" {} ", r.id), Style::default().fg(FG_SEC)),
                Span::styled(r.name.clone(), Style::default().fg(FG)),
            ]));
            for t in app.tasks.iter().filter(|t| t.run_id == r.id).take(5) {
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
                    .and_then(|did| app.dispatches.iter().find(|d| d.id == did))
                    .or_else(|| app.dispatches.iter().rfind(|d| d.task_id == t.id));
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

    if !app.messages.is_empty() {
        lines.push(Line::raw(""));
        lines.push(Line::from(Span::styled(
            "A2A COMMS",
            Style::default().fg(FG).add_modifier(Modifier::BOLD),
        )));
        let mut sorted_msgs: Vec<&MessageRecord> = app.messages.iter().collect();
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

    let open_gates: Vec<_> = app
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

    let title = if cockpit {
        " Orch & A2A (i:reply G:gate F:fanout W:review v:diff) "
    } else {
        " Orch & A2A "
    };
    let block = if cockpit {
        panel_block(
            Line::from(Span::styled(title, Style::default().fg(FG_DIM))),
            app.focus == Focus::Center,
        )
    } else {
        Block::default()
            .title(Span::styled(title, Style::default().fg(FG_DIM)))
            .borders(Borders::TOP)
            .border_style(Style::default().fg(BORDER))
    };
    f.render_widget(Paragraph::new(lines).block(block), area);
}

fn render_bots_content(app: &mut App, f: &mut Frame, area: Rect, cockpit: bool) {
    let title = if cockpit {
        " Bots (j/k:select Enter:run) "
    } else {
        " Bots "
    };
    let block = if cockpit {
        panel_block(
            Line::from(Span::styled(title, Style::default().fg(FG_DIM))),
            matches!(app.focus, Focus::Bots | Focus::Center),
        )
    } else {
        Block::default()
            .title(Span::styled(title, Style::default().fg(FG_DIM)))
            .borders(Borders::TOP)
            .border_style(Style::default().fg(BORDER))
    };
    let inner = block.inner(area);

    let mut lines: Vec<Line> = Vec::new();
    lines.push(Line::from(Span::styled(
        "BOTS",
        Style::default().fg(FG_DIM).add_modifier(Modifier::BOLD),
    )));
    if app.bots.is_empty() {
        lines.push(Line::from(Span::styled(
            " No bots under ~/.t0/bots/",
            Style::default().fg(FG_DIM),
        )));
        lines.push(Line::from(Span::styled(
            " Run `t0 bot init <name>`",
            Style::default().fg(FG_DIM),
        )));
    } else {
        let window_size = (area.height.saturating_sub(7) as usize).clamp(3, 8);
        let sel = app.selected_bot_idx.min(app.bots.len().saturating_sub(1));
        let start = if sel >= window_size {
            (sel + 1 - window_size).min(app.bots.len().saturating_sub(window_size))
        } else {
            0
        };
        let end = (start + window_size).min(app.bots.len());
        if start > 0 {
            lines.push(Line::from(Span::styled(
                format!(" ... {start} above"),
                Style::default().fg(FG_DIM),
            )));
        }
        let inner_bottom = inner.y.saturating_add(inner.height);
        for (idx, b) in app.bots.iter().enumerate().take(end).skip(start) {
            let (state_lbl, state_color) = if b.enabled {
                ("on", MINT)
            } else {
                ("off", FG_DIM)
            };
            let sched = b.schedule.as_deref().unwrap_or("manual");
            let selected = idx == sel;
            let prefix = if selected { "> " } else { "  " };
            let row_style = if selected {
                Style::default().bg(SEL_BG)
            } else {
                Style::default()
            };
            let row_y = inner.y.saturating_add(lines.len() as u16);
            if row_y < inner_bottom && inner.width > 0 {
                app.layout_rects.targets.push((
                    Rect::new(inner.x, row_y, inner.width, 1),
                    HitTarget::Bot(idx),
                ));
            }
            lines.push(
                Line::from(vec![
                    Span::styled(prefix, Style::default().fg(MINT)),
                    Span::styled(format!("{} ", b.name), Style::default().fg(FG)),
                    Span::styled(format!("[{}] ", b.profile), Style::default().fg(FG_SEC)),
                    Span::styled(format!("{sched} "), Style::default().fg(FG_DIM)),
                    Span::styled(state_lbl, Style::default().fg(state_color)),
                ])
                .style(row_style),
            );
        }
        if end < app.bots.len() {
            lines.push(Line::from(Span::styled(
                format!(" ... {} more", app.bots.len() - end),
                Style::default().fg(FG_DIM),
            )));
        }
    }

    lines.push(Line::raw(""));
    lines.push(Line::from(Span::styled(
        "RECENT RUNS",
        Style::default().fg(FG_DIM).add_modifier(Modifier::BOLD),
    )));
    if app.bot_runs.is_empty() {
        lines.push(Line::from(Span::styled(
            " No bot runs recorded.",
            Style::default().fg(FG_DIM),
        )));
    } else {
        for r in app.bot_runs.iter().take(10) {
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

    f.render_widget(Paragraph::new(lines).block(block), area);
}

fn render_sidebar_footer(app: &App, f: &mut Frame, area: Rect) {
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
    if let Some(ref pending) = app.pending {
        let spin = background::spinner_frame(pending.started);
        lines.push(Line::from(Span::styled(
            format!("{spin} {}", pending.label),
            Style::default().fg(MINT),
        )));
    } else if !app.status_msg.is_empty() {
        let status_color = if app.status_is_error { CORAL } else { MINT };
        lines.push(Line::from(Span::styled(
            app.status_msg.clone(),
            Style::default().fg(status_color),
        )));
    }
    let foot = Paragraph::new(lines).block(
        Block::default()
            .borders(Borders::TOP)
            .border_style(Style::default().fg(BORDER)),
    );
    f.render_widget(foot, area);
}

fn render_overlay(app: &mut App, f: &mut Frame, area: Rect) {
    match app.overlay {
        InputOverlay::None => {}
        InputOverlay::ChangeDir { ref buf } => {
            let popup = centered_rect(area, area.width.saturating_sub(2).clamp(16, 76), 3);
            f.render_widget(Clear, popup);
            let input = Paragraph::new(buf.as_str())
                .style(Style::default().fg(FG).bg(SURFACE))
                .block(modal_block(" WorkDir (Enter / Esc) "));
            f.render_widget(input, popup);
        }
        InputOverlay::Onboarding { page } => {
            render_onboarding(f, area, page, app.key_owned_by_launcher('z'));
        }
        InputOverlay::ProjectPicker { selected } => {
            let popup = centered_rect(
                area,
                area.width.saturating_sub(6).clamp(24, 72),
                area.height.saturating_sub(4).clamp(8, 16),
            );
            f.render_widget(Clear, popup);
            let items: Vec<ListItem> = if app.projects.is_empty() {
                vec![ListItem::new(Line::from(Span::styled(
                    "No projects found",
                    Style::default().fg(FG_DIM),
                )))]
            } else {
                app.projects
                    .iter()
                    .map(|p| {
                        let mut spans = vec![Span::styled(
                            p.name.clone(),
                            Style::default().fg(FG).add_modifier(Modifier::BOLD),
                        )];
                        if let Some(ref b) = p.branch {
                            spans.push(Span::styled(format!(" [{b}]"), Style::default().fg(MINT)));
                        }
                        spans.push(Span::styled(
                            format!(" {}p  {}", p.pane_count, p.path.display()),
                            Style::default().fg(FG_DIM),
                        ));
                        ListItem::new(Line::from(spans))
                    })
                    .collect()
            };
            let mut st = ListState::default();
            if !app.projects.is_empty() {
                st.select(Some(selected.min(app.projects.len() - 1)));
            }
            let list = List::new(items)
                .highlight_style(Style::default().bg(SEL_BG).add_modifier(Modifier::BOLD))
                .block(modal_block(Span::styled(
                    " Switch Project (j/k Enter Esc) ",
                    Style::default().fg(MINT).add_modifier(Modifier::BOLD),
                )));
            f.render_stateful_widget(list, popup, &mut st);
        }
        InputOverlay::SendPrompt {
            ref pane_id,
            ref run_id,
            reply_to,
            ref buf,
        } => {
            let popup = centered_rect(area, area.width.saturating_sub(6).clamp(24, 76), 3);
            f.render_widget(Clear, popup);
            let title = if let Some(pid) = pane_id {
                format!(" Send to Pane #{pid} (Enter / Esc) ")
            } else if let (Some(rid), Some(aid)) = (run_id, reply_to) {
                format!(" Reply to Ask #{aid} in Run {rid} (Enter / Esc) ")
            } else if let Some(rid) = run_id {
                format!(" Reply & Wake Run {rid} (Enter / Esc) ")
            } else {
                " Send Prompt (Enter / Esc) ".to_string()
            };
            let input = Paragraph::new(buf.as_str())
                .style(Style::default().fg(FG).bg(SURFACE))
                .block(modal_block(Span::styled(title, Style::default().fg(MINT))));
            f.render_widget(input, popup);
        }
        InputOverlay::GateConfirm {
            ref gate_id,
            ref run_id,
            ref question,
            ref options,
            selected,
        } => {
            let popup = centered_rect(
                area,
                area.width.saturating_sub(6).clamp(28, 76),
                area.height.saturating_sub(4).clamp(10, 18),
            );
            f.render_widget(Clear, popup);
            let outer = modal_block(Span::styled(
                format!(" Resolve Gate {gate_id} (j/k Enter Esc) "),
                Style::default().fg(MINT).add_modifier(Modifier::BOLD),
            ));
            let inner = outer.inner(popup);
            f.render_widget(outer, popup);

            let split = Layout::default()
                .direction(Direction::Vertical)
                .constraints([Constraint::Length(3), Constraint::Min(3)])
                .split(inner);

            let header = Paragraph::new(vec![
                Line::from(vec![
                    Span::styled("Run: ", Style::default().fg(FG_DIM)),
                    Span::styled(
                        run_id.as_str(),
                        Style::default().fg(FG_SEC).add_modifier(Modifier::BOLD),
                    ),
                ]),
                Line::from(Span::styled(question.as_str(), Style::default().fg(FG))),
            ])
            .wrap(Wrap { trim: false });
            f.render_widget(header, split[0]);

            let items: Vec<ListItem> = if options.is_empty() {
                vec![ListItem::new(Line::from(Span::styled(
                    "Gate has no declared options",
                    Style::default().fg(CORAL),
                )))]
            } else {
                options
                    .iter()
                    .enumerate()
                    .map(|(idx, opt)| {
                        let prefix = if idx == selected { "> " } else { "  " };
                        ListItem::new(Line::from(vec![
                            Span::styled(prefix, Style::default().fg(MINT)),
                            Span::styled(opt.as_str(), Style::default().fg(FG)),
                        ]))
                    })
                    .collect()
            };
            let mut st = ListState::default();
            if !options.is_empty() {
                st.select(Some(selected.min(options.len() - 1)));
            }
            let list = List::new(items)
                .highlight_style(Style::default().bg(SEL_BG).add_modifier(Modifier::BOLD));
            f.render_stateful_widget(list, split[1], &mut st);
        }
        InputOverlay::FanoutConfirm {
            ref run_id,
            ref profile_name,
            ref repo_root,
            access_mode,
            max_workers,
        } => {
            let popup = centered_rect(area, area.width.saturating_sub(6).clamp(32, 76), 9);
            f.render_widget(Clear, popup);
            let lines = vec![
                Line::from(vec![
                    Span::styled("Run:      ", Style::default().fg(FG_DIM)),
                    Span::styled(
                        run_id.as_str(),
                        Style::default().fg(MINT).add_modifier(Modifier::BOLD),
                    ),
                ]),
                Line::from(vec![
                    Span::styled("Repo:     ", Style::default().fg(FG_DIM)),
                    Span::styled(repo_root.display().to_string(), Style::default().fg(FG)),
                ]),
                Line::from(vec![
                    Span::styled("Profile:  ", Style::default().fg(FG_DIM)),
                    Span::styled(profile_name.as_str(), Style::default().fg(FG_SEC)),
                ]),
                Line::from(vec![
                    Span::styled("Access:   ", Style::default().fg(FG_DIM)),
                    Span::styled(
                        access_mode.label(),
                        Style::default().fg(if access_mode == AccessMode::FullAccess {
                            CORAL
                        } else {
                            MINT
                        }),
                    ),
                ]),
                Line::from(vec![
                    Span::styled("Workers:  ", Style::default().fg(FG_DIM)),
                    Span::styled(format!("max {max_workers}"), Style::default().fg(FG)),
                ]),
                Line::raw(""),
                Line::from(Span::styled(
                    "Press Enter to spawn ready workers, Esc to cancel.",
                    Style::default().fg(FG_DIM),
                )),
            ];
            let card = Paragraph::new(lines)
                .wrap(Wrap { trim: false })
                .block(modal_block(Span::styled(
                    " Confirm Fanout (Enter / Esc) ",
                    Style::default().fg(MINT).add_modifier(Modifier::BOLD),
                )));
            f.render_widget(card, popup);
        }
        InputOverlay::CommandPalette(ref st) => {
            render_command_palette(app, f, area, st);
        }
        InputOverlay::DiffViewer(ref mut dv) => {
            render_diff_viewer(f, area, dv);
        }
        InputOverlay::DiffComment(ref dc) => {
            render_diff_comment(f, area, dc);
        }
        InputOverlay::NewAgent(ref na) => {
            render_new_agent(app, f, area, na);
        }
        InputOverlay::NewReviewLoop(ref rl) => {
            render_new_review_loop(f, area, rl);
        }
        InputOverlay::QrPairing { ref qr, ref addr } => {
            render_qr_pairing(f, area, qr, addr);
        }
    }
}

fn render_command_palette(app: &App, f: &mut Frame, area: Rect, st: &palette::PaletteState) {
    match st.mode {
        palette::PaletteMode::T0 | palette::PaletteMode::Shell => {
            let popup = centered_rect(area, area.width.saturating_sub(6).clamp(24, 78), 3);
            f.render_widget(Clear, popup);
            let (prefix, title) = if st.mode == palette::PaletteMode::T0 {
                (
                    ":",
                    " Command Palette (`t0 <args>` | Backspace on empty for Actions) ",
                )
            } else {
                (
                    "!",
                    " Shell Command (`!<cmd>` | Backspace on empty for Actions) ",
                )
            };
            let input = Paragraph::new(format!("{prefix}{}", st.query))
                .style(Style::default().fg(FG).bg(SURFACE))
                .block(modal_block(Span::styled(
                    title,
                    Style::default().fg(MINT).add_modifier(Modifier::BOLD),
                )));
            f.render_widget(input, popup);
        }
        palette::PaletteMode::Actions => {
            let items = palette::rank_palette_actions(
                &st.query,
                &app.cfg,
                app.tab,
                app.last_wide,
                app.mouse_enabled,
                app.zoom_center,
            );
            let popup_h = area.height.saturating_sub(4).clamp(8, 18);
            let popup = centered_rect(area, area.width.saturating_sub(6).clamp(28, 78), popup_h);
            f.render_widget(Clear, popup);

            let outer = modal_block(Span::styled(
                " Command Palette (↑/↓ Enter | :t0 !shell Esc) ",
                Style::default().fg(MINT).add_modifier(Modifier::BOLD),
            ));
            let inner = outer.inner(popup);
            f.render_widget(outer, popup);
            if inner.width == 0 || inner.height < 2 {
                return;
            }

            let split = Layout::default()
                .direction(Direction::Vertical)
                .constraints([Constraint::Length(2), Constraint::Min(1)])
                .split(inner);

            let query_line = Line::from(vec![
                Span::styled("> ", Style::default().fg(MINT).add_modifier(Modifier::BOLD)),
                Span::styled(st.query.as_str(), Style::default().fg(FG)),
            ]);
            f.render_widget(
                Paragraph::new(query_line).block(
                    Block::default()
                        .borders(Borders::BOTTOM)
                        .border_style(Style::default().fg(BORDER)),
                ),
                split[0],
            );

            let list_items: Vec<ListItem> = items
                .iter()
                .map(|it| {
                    ListItem::new(Line::from(vec![
                        Span::styled(
                            format!("[{:<9}] ", it.category),
                            Style::default().fg(FG_DIM),
                        ),
                        Span::styled(it.label.clone(), Style::default().fg(FG)),
                        Span::styled(
                            if it.shortcut == "-" {
                                String::new()
                            } else {
                                format!("  [{}]", it.shortcut)
                            },
                            Style::default().fg(MINT),
                        ),
                    ]))
                })
                .collect();
            let mut list_state = ListState::default();
            if !items.is_empty() {
                list_state.select(Some(st.selected.min(items.len() - 1)));
            }
            let list = List::new(list_items)
                .highlight_style(Style::default().bg(SEL_BG).add_modifier(Modifier::BOLD));
            f.render_stateful_widget(list, split[1], &mut list_state);
        }
    }
}

fn render_diff_viewer(f: &mut Frame, area: Rect, dv: &mut DiffViewerState) {
    let popup = centered_rect(
        area,
        area.width.saturating_sub(4).clamp(24, 110),
        area.height.saturating_sub(4).clamp(10, 34),
    );
    f.render_widget(Clear, popup);

    let outer = modal_block(Span::styled(
        format!(" {} (j/k:move r:comment Esc/v/q:close) ", dv.title),
        Style::default().fg(MINT).add_modifier(Modifier::BOLD),
    ));
    let inner = outer.inner(popup);
    f.render_widget(outer, popup);
    if inner.width == 0 || inner.height < 2 {
        return;
    }

    let split = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(1), Constraint::Length(1)])
        .split(inner);

    let view_h = split[0].height as usize;
    if !dv.lines.is_empty() {
        dv.cursor = dv.cursor.min(dv.lines.len() - 1);
        let scroll_u = dv.scroll as usize;
        if dv.cursor < scroll_u {
            dv.scroll = dv.cursor as u16;
        } else if view_h > 0 && dv.cursor >= scroll_u + view_h {
            dv.scroll = (dv.cursor + 1 - view_h) as u16;
        }
    }

    if dv.lines.is_empty() {
        let empty_msg = if !dv.status_short.trim().is_empty() {
            dv.status_short.clone()
        } else {
            "(clean worktree — no uncommitted diff)".to_string()
        };
        let body = Paragraph::new(empty_msg)
            .style(Style::default().fg(FG_DIM))
            .wrap(Wrap { trim: false });
        f.render_widget(body, split[0]);
    } else {
        let rendered_lines: Vec<Line> = dv
            .lines
            .iter()
            .enumerate()
            .map(|(idx, dl)| {
                let mut style = diff::diff_line_style(dl.kind);
                if idx == dv.cursor {
                    style = style.bg(SEL_BG);
                }
                let text = match dl.kind {
                    diff::DiffLineKind::Add
                    | diff::DiffLineKind::Del
                    | diff::DiffLineKind::Context => {
                        let old_s = dl
                            .old_line
                            .map(|n| format!("{n:>4}"))
                            .unwrap_or_else(|| "    ".to_string());
                        let new_s = dl
                            .new_line
                            .map(|n| format!("{n:>4}"))
                            .unwrap_or_else(|| "    ".to_string());
                        format!("{old_s} {new_s} {}", dl.text)
                    }
                    _ => dl.text.clone(),
                };
                Line::from(Span::styled(text, style)).style(style)
            })
            .collect();

        let body = Paragraph::new(rendered_lines).scroll((dv.scroll, 0));
        f.render_widget(body, split[0]);
    }

    let cur_file = dv
        .lines
        .get(dv.cursor)
        .and_then(|l| l.file.as_deref())
        .unwrap_or("-");
    let mut footer_spans = vec![
        Span::styled(format!("File: {cur_file}  "), Style::default().fg(FG_SEC)),
        Span::styled("[r]", Style::default().fg(MINT)),
        Span::styled(" comment  ", Style::default().fg(FG_DIM)),
        Span::styled("[j/k]", Style::default().fg(MINT)),
        Span::styled(" cursor  ", Style::default().fg(FG_DIM)),
        Span::styled("[Esc]", Style::default().fg(MINT)),
        Span::styled(" close", Style::default().fg(FG_DIM)),
    ];
    if dv.truncated {
        footer_spans.push(Span::styled(
            "  [truncated at 32 KiB]",
            Style::default().fg(CORAL),
        ));
    }
    let footer = Paragraph::new(Line::from(footer_spans));
    f.render_widget(footer, split[1]);
}

fn render_diff_comment(f: &mut Frame, area: Rect, dc: &DiffCommentState) {
    let popup = centered_rect(
        area,
        area.width.saturating_sub(6).clamp(32, 78),
        area.height.saturating_sub(4).clamp(11, 15),
    );
    f.render_widget(Clear, popup);

    let sevs = ["note", "minor", "major", "critical"];
    let sev = sevs[dc.severity_idx % sevs.len()];
    let sev_color = match sev {
        "critical" | "major" => CORAL,
        "minor" => FG,
        _ => MINT,
    };
    let loc = match (dc.line_num, dc.deleted_old_line) {
        (Some(ln), _) => format!("{}:{ln}", dc.file_path),
        (None, Some(old_ln)) => format!("{} [deleted L{old_ln}]", dc.file_path),
        (None, None) => dc.file_path.clone(),
    };

    let field_marker = |idx: usize| {
        if dc.focused_field == idx {
            ("> ", MINT)
        } else {
            ("  ", FG_DIM)
        }
    };

    let (m0, c0) = field_marker(0);
    let (m1, c1) = field_marker(1);
    let (m2, c2) = field_marker(2);

    let mut lines = vec![
        Line::from(vec![
            Span::styled("Dispatch: ", Style::default().fg(FG_DIM)),
            Span::styled(dc.dispatch_id.as_str(), Style::default().fg(FG_SEC)),
            Span::styled("  Target: ", Style::default().fg(FG_DIM)),
            Span::styled(loc, Style::default().fg(MINT)),
        ]),
        Line::raw(""),
        Line::from(vec![
            Span::styled(m0, Style::default().fg(c0)),
            Span::styled("Comment:  ", Style::default().fg(FG_DIM)),
            Span::styled(dc.body.as_str(), Style::default().fg(FG)),
        ]),
        Line::from(vec![
            Span::styled(m1, Style::default().fg(c1)),
            Span::styled("Severity: ", Style::default().fg(FG_DIM)),
            Span::styled(
                format!("< {sev} >"),
                Style::default().fg(sev_color).add_modifier(Modifier::BOLD),
            ),
        ]),
        Line::from(vec![
            Span::styled(m2, Style::default().fg(c2)),
            Span::styled("Delivery: ", Style::default().fg(FG_DIM)),
            Span::styled(
                if dc.send_to_pane {
                    "[x] Send to agent pane"
                } else {
                    "[ ] Save to SQLite only"
                },
                Style::default().fg(if dc.send_to_pane { MINT } else { FG_SEC }),
            ),
        ]),
    ];
    if let Some(ref err) = dc.error {
        lines.push(Line::raw(""));
        lines.push(Line::from(Span::styled(
            err.as_str(),
            Style::default().fg(CORAL),
        )));
    }
    lines.push(Line::raw(""));
    lines.push(Line::from(Span::styled(
        "Tab:field  Left/Right:cycle  Enter:submit  Esc:back",
        Style::default().fg(FG_DIM),
    )));

    let card = Paragraph::new(lines)
        .wrap(Wrap { trim: false })
        .block(modal_block(Span::styled(
            " Review Comment (Enter / Esc) ",
            Style::default().fg(MINT).add_modifier(Modifier::BOLD),
        )));
    f.render_widget(card, popup);
}

fn render_new_agent(app: &App, f: &mut Frame, area: Rect, na: &NewAgentState) {
    let popup = centered_rect(
        area,
        area.width.saturating_sub(6).clamp(32, 78),
        area.height.saturating_sub(4).clamp(13, 17),
    );
    f.render_widget(Clear, popup);

    let outer = modal_block(Span::styled(
        " New Agent (Enter / Esc) ",
        Style::default().fg(MINT).add_modifier(Modifier::BOLD),
    ));
    let inner = outer.inner(popup);
    f.render_widget(outer, popup);
    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let prof = app.cfg.profiles.get(na.profile_idx);
    let prof_label = prof
        .map(|p| format!("< {} ({}) >", p.name, p.provider))
        .unwrap_or_else(|| "(no profiles configured)".to_string());
    let access_color = match na.access_mode {
        AccessMode::FullAccess => CORAL,
        AccessMode::Supervised => MINT,
        AccessMode::ReadOnly => FG_SEC,
    };

    let fm = |idx: usize| {
        if na.focused_field == idx {
            ("> ", MINT)
        } else {
            ("  ", FG_DIM)
        }
    };
    let (m0, c0) = fm(0);
    let (m1, c1) = fm(1);
    let (m2, c2) = fm(2);
    let (m3, c3) = fm(3);
    let (m4, c4) = fm(4);

    let field_lines = vec![
        Line::from(vec![
            Span::styled(m0, Style::default().fg(c0)),
            Span::styled("Profile: ", Style::default().fg(FG_DIM)),
            Span::styled(
                prof_label,
                Style::default().fg(FG).add_modifier(Modifier::BOLD),
            ),
        ]),
        Line::from(vec![
            Span::styled(m1, Style::default().fg(c1)),
            Span::styled("Access:  ", Style::default().fg(FG_DIM)),
            Span::styled(
                format!("< {} >", na.access_mode.label()),
                Style::default()
                    .fg(access_color)
                    .add_modifier(Modifier::BOLD),
            ),
        ]),
        Line::from(vec![
            Span::styled(m2, Style::default().fg(c2)),
            Span::styled("Model:   ", Style::default().fg(FG_DIM)),
            Span::styled(
                if na.model.is_empty() {
                    "(default)".to_string()
                } else {
                    na.model.clone()
                },
                Style::default().fg(if na.model.is_empty() { FG_DIM } else { FG }),
            ),
        ]),
        Line::from(vec![
            Span::styled(m3, Style::default().fg(c3)),
            Span::styled("Prompt:  ", Style::default().fg(FG_DIM)),
            Span::styled(
                if na.prompt.is_empty() {
                    "(optional)".to_string()
                } else {
                    na.prompt.clone()
                },
                Style::default().fg(if na.prompt.is_empty() { FG_DIM } else { FG }),
            ),
        ]),
        Line::from(vec![
            Span::styled(m4, Style::default().fg(c4)),
            Span::styled("Dir:     ", Style::default().fg(FG_DIM)),
            Span::styled(na.dir.as_str(), Style::default().fg(FG_SEC)),
        ]),
    ];

    let has_alert = na.error.is_some() || na.confirm_full_access;
    let strip_h = if has_alert {
        3.min(inner.height.saturating_sub(1)).max(1)
    } else {
        1
    };

    let split = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(1), Constraint::Length(strip_h)])
        .split(inner);

    f.render_widget(
        Paragraph::new(field_lines).wrap(Wrap { trim: false }),
        split[0],
    );

    let mut bottom_lines: Vec<Line> = Vec::new();
    if let Some(ref err) = na.error {
        bottom_lines.push(Line::from(Span::styled(
            err.as_str(),
            Style::default().fg(CORAL),
        )));
    } else if na.confirm_full_access {
        let provider = prof.map(|p| p.provider.as_str()).unwrap_or("agent");
        let flags = AccessMode::FullAccess.cli_flags(provider);
        let warn_msg = if flags.is_empty() {
            format!("Confirm Full Access (unrestricted {provider})? Press Enter again.")
        } else {
            format!(
                "Confirm Full Access ({})? Press Enter again.",
                flags.join(" ")
            )
        };
        bottom_lines.push(Line::from(Span::styled(
            warn_msg,
            Style::default().fg(CORAL).add_modifier(Modifier::BOLD),
        )));
    }
    if strip_h > bottom_lines.len() as u16 {
        bottom_lines.push(Line::from(Span::styled(
            "Tab/Up/Down:field  Left/Right:cycle  Enter:launch  Esc:cancel",
            Style::default().fg(FG_DIM),
        )));
    }
    f.render_widget(
        Paragraph::new(bottom_lines).wrap(Wrap { trim: false }),
        split[1],
    );
}

fn render_new_review_loop(f: &mut Frame, area: Rect, rl: &NewReviewLoopState) {
    let popup = centered_rect(
        area,
        area.width.saturating_sub(6).clamp(32, 78),
        area.height.saturating_sub(4).clamp(11, 15),
    );
    f.render_widget(Clear, popup);

    let task_count = 1 + (rl.rounds as usize) * 2;
    let fm = |idx: usize| {
        if rl.focused_field == idx {
            ("> ", MINT)
        } else {
            ("  ", FG_DIM)
        }
    };
    let (m0, c0) = fm(0);
    let (m1, c1) = fm(1);
    let (m2, c2) = fm(2);

    let mut lines = vec![
        Line::from(vec![
            Span::styled("Run:    ", Style::default().fg(FG_DIM)),
            Span::styled(rl.run_id.as_str(), Style::default().fg(MINT)),
        ]),
        Line::raw(""),
        Line::from(vec![
            Span::styled(m0, Style::default().fg(c0)),
            Span::styled("Name:   ", Style::default().fg(FG_DIM)),
            Span::styled(rl.name.as_str(), Style::default().fg(FG)),
            Span::styled(
                format!("  ({}/55)", rl.name.len()),
                Style::default().fg(if rl.name.len() > 55 { CORAL } else { FG_DIM }),
            ),
        ]),
        Line::from(vec![
            Span::styled(m1, Style::default().fg(c1)),
            Span::styled("Spec:   ", Style::default().fg(FG_DIM)),
            Span::styled(rl.spec.as_str(), Style::default().fg(FG)),
        ]),
        Line::from(vec![
            Span::styled(m2, Style::default().fg(c2)),
            Span::styled("Rounds: ", Style::default().fg(FG_DIM)),
            Span::styled(
                format!("< {} > ({task_count} tasks)", rl.rounds),
                Style::default().fg(MINT).add_modifier(Modifier::BOLD),
            ),
        ]),
    ];
    if let Some(ref err) = rl.error {
        lines.push(Line::raw(""));
        lines.push(Line::from(Span::styled(
            err.as_str(),
            Style::default().fg(CORAL),
        )));
    }
    lines.push(Line::raw(""));
    lines.push(Line::from(Span::styled(
        "Tab/Up/Down:field  Left/Right or 1-3:rounds  Enter:create  Esc:cancel",
        Style::default().fg(FG_DIM),
    )));

    let card = Paragraph::new(lines)
        .wrap(Wrap { trim: false })
        .block(modal_block(Span::styled(
            " New Review Loop (Enter / Esc) ",
            Style::default().fg(MINT).add_modifier(Modifier::BOLD),
        )));
    f.render_widget(card, popup);
}

fn render_qr_pairing(f: &mut Frame, area: Rect, qr: &str, addr: &str) {
    let qr_lines: Vec<&str> = qr.lines().collect();
    let max_qr_w = qr_lines
        .iter()
        .map(|l| l.chars().count())
        .max()
        .unwrap_or(24)
        .min(u16::MAX as usize) as u16;
    let max_popup_w = max_qr_w.saturating_add(4).max(46);
    let max_popup_h = (qr_lines.len().min(u16::MAX as usize) as u16)
        .saturating_add(6)
        .max(10);
    let popup_w = area.width.saturating_sub(4).clamp(28, max_popup_w);
    let popup_h = area.height.saturating_sub(2).clamp(10, max_popup_h);
    let popup = centered_rect(area, popup_w, popup_h);
    f.render_widget(Clear, popup);

    let outer = modal_block(Span::styled(
        " Mobile Pairing QR (Esc / q:close) ",
        Style::default().fg(MINT).add_modifier(Modifier::BOLD),
    ));
    let inner = outer.inner(popup);
    f.render_widget(outer, popup);
    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let need_h = (qr_lines.len().min(u16::MAX as usize) as u16).saturating_add(2);
    let lines: Vec<Line> = if qr_lines.is_empty() {
        vec![
            Line::from(Span::styled(
                "No QR payload available.",
                Style::default().fg(CORAL),
            )),
            Line::raw(""),
            Line::from(vec![
                Span::styled("URL: ", Style::default().fg(FG_DIM)),
                Span::styled(addr, Style::default().fg(MINT).add_modifier(Modifier::BOLD)),
            ]),
        ]
    } else if inner.width < max_qr_w || inner.height < need_h {
        vec![
            Line::from(Span::styled(
                "Resize terminal to view scannable QR",
                Style::default().fg(CORAL).add_modifier(Modifier::BOLD),
            )),
            Line::raw(""),
            Line::from(vec![
                Span::styled("URL: ", Style::default().fg(FG_DIM)),
                Span::styled(addr, Style::default().fg(MINT).add_modifier(Modifier::BOLD)),
            ]),
        ]
    } else {
        let mut out: Vec<Line> = qr_lines
            .into_iter()
            .map(|l| Line::from(Span::styled(l, Style::default().fg(FG))))
            .collect();
        out.push(Line::raw(""));
        out.push(Line::from(vec![
            Span::styled("URL: ", Style::default().fg(FG_DIM)),
            Span::styled(addr, Style::default().fg(MINT).add_modifier(Modifier::BOLD)),
            Span::styled("  (token embedded in QR)", Style::default().fg(FG_DIM)),
        ]));
        out
    };

    f.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
}

fn render_onboarding(f: &mut Frame, area: Rect, page: usize, z_owned: bool) {
    let popup = centered_rect(
        area,
        area.width.saturating_sub(2).clamp(20, 64),
        area.height.saturating_sub(4).clamp(11, 18),
    );
    f.render_widget(Clear, popup);

    let palette_line = if z_owned {
        "[^K] or [/] Fuzzy Palette  (Zoom via ^K)"
    } else {
        "[^K] or [/] Fuzzy Palette  [z] Zoom Center"
    };

    let (heading, body_lines): (&str, Vec<&str>) = match page {
        0 => (
            "What is t0",
            vec![
                "Terminal Zero. Harness Zero. Electron Zero.",
                "",
                "Full-screen Cockpit when wide (>=84x20) or",
                "compact Sidebar (--sidebar / narrow pane).",
                "SQLite WAL state, report-only hooks & MCP.",
            ],
        ),
        1 => (
            "Cockpit, Palette & Profiles",
            vec![
                palette_line,
                "[n] New Agent modal   [p] Switch Project",
                "[1-6,a] Launch agents  [7-9,g] Shells/git",
                "[s] Work/Split/Tab  [m] Access Mode",
                "[d/e/t] Split right / down / new tab",
            ],
        ),
        2 => (
            "Agents, Chat & Approvals",
            vec![
                "[P] Agents view: live Terminal + Chat lens",
                "[v] Toggle Terminal / Confined Chat preview",
                "[i] Send prompt to selected pane",
                "[y] Approve prompt   [N] Deny prompt",
                "[F] Filter current project  [x] Kill pane",
            ],
        ),
        3 => (
            "Orch, Review Loops & Bots",
            vec![
                "[O] Orch & A2A: runs, workers & messages",
                "[i] Reply & wake ask   [v] Diff + [r] Comment",
                "[W] New Review Loop (Build + Review + Fix)",
                "[G] Resolve gate   [F] Fan-out   [B] Bots",
            ],
        ),
        _ => (
            "Usage, CLI Palette & Mobile",
            vec![
                "[U] 14d Sparkline, Cache Hit & Budgets  [R] Refresh",
                "[:] Command palette (`t0 <args>`)  [!] Shell (`!<cmd>`)",
                "[Q] Show Mobile Pairing QR (Tailscale)",
                "`t0 daemon --qr` starts the 6-tab Mobile PWA.",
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
        .block(modal_block(Span::styled(
            format!(" t0 Guide ({}/5) ", page.min(4) + 1),
            Style::default().fg(MINT).add_modifier(Modifier::BOLD),
        )));
    f.render_widget(card, popup);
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
