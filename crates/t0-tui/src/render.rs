use crate::{
    ActiveTab, App, BG, BORDER, CORAL, FG, FG_DIM, FG_SEC, InputOverlay, MINT, SEL_BG, SURFACE,
    cwd_project_leaf, quota_bar,
};
use ratatui::{
    Frame,
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Clear, List, ListItem, ListState, Paragraph, Wrap},
};
use t0_core::{AccessMode, LaunchMode};
use t0_store::MessageRecord;
use t0_terminal::PaneKind;

pub(crate) fn render_app(app: &mut App, f: &mut Frame) {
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

fn render_cockpit(app: &mut App, f: &mut Frame, area: Rect) {
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3), // Top bar
            Constraint::Min(10),   // 3-column body
            Constraint::Length(3), // Bottom keybar
        ])
        .split(area);

    render_cockpit_topbar(app, f, rows[0]);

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
    render_cockpit_keybar(app, f, rows[2]);
}

fn render_cockpit_topbar(app: &App, f: &mut Frame, area: Rect) {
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
            " t0 v0.3.0 ",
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
    spans.push(Span::styled(" │ ", Style::default().fg(BORDER)));
    let ts_label = match &app.ts_ip {
        Some(ip) => format!("{ip}:{} ({})", app.cfg.server.port, app.backend.name()),
        None => format!("local ({})", app.backend.name()),
    };
    spans.push(Span::styled(ts_label, Style::default().fg(FG_SEC)));

    let bar = Paragraph::new(Line::from(spans)).block(
        Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(BORDER))
            .style(Style::default().bg(SURFACE)),
    );
    f.render_widget(bar, area);
}

fn render_cockpit_left_rail(app: &App, f: &mut Frame, area: Rect) {
    let split = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Percentage(45), Constraint::Percentage(55)])
        .split(area);

    // Top: PROJECTS
    let cur_norm = std::fs::canonicalize(&app.work_dir).unwrap_or_else(|_| app.work_dir.clone());
    let proj_items: Vec<ListItem> = if app.projects.is_empty() {
        vec![ListItem::new(Line::from(Span::styled(
            " (no projects)",
            Style::default().fg(FG_DIM),
        )))]
    } else {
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

    let proj_list = List::new(proj_items).block(
        Block::default()
            .title(Span::styled(
                " PROJECTS [p] ",
                Style::default().fg(FG_SEC).add_modifier(Modifier::BOLD),
            ))
            .borders(Borders::ALL)
            .border_style(Style::default().fg(BORDER))
            .style(Style::default().bg(SURFACE)),
    );
    f.render_widget(proj_list, split[0]);

    // Bottom: PANES
    let panes = app.sorted_work_panes();
    let pane_items: Vec<ListItem> = if panes.is_empty() {
        vec![ListItem::new(Line::from(Span::styled(
            " (no work panes)",
            Style::default().fg(FG_DIM),
        )))]
    } else {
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

    let pane_list = List::new(pane_items).block(
        Block::default()
            .title(Span::styled(
                " PANES ",
                Style::default().fg(FG_SEC).add_modifier(Modifier::BOLD),
            ))
            .borders(Borders::ALL)
            .border_style(Style::default().fg(BORDER))
            .style(Style::default().bg(SURFACE)),
    );
    f.render_widget(pane_list, split[1]);
}

fn render_cockpit_center(app: &mut App, f: &mut Frame, area: Rect) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(2), Constraint::Min(6)])
        .split(area);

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

    let mut tab_spans = Vec::new();
    if app.tab == ActiveTab::Launch {
        tab_spans.push(Span::styled(" [L] Launch ", tab_style(ActiveTab::Launch)));
        tab_spans.push(Span::styled("│", Style::default().fg(BORDER)));
    }
    tab_spans.extend([
        Span::styled(" [P] Agents ", tab_style(ActiveTab::Panes)),
        Span::styled("│", Style::default().fg(BORDER)),
        Span::styled(" [O] Orch & A2A ", tab_style(ActiveTab::Orch)),
        Span::styled("│", Style::default().fg(BORDER)),
        Span::styled(" [B] Bots ", tab_style(ActiveTab::Bots)),
        Span::styled("│", Style::default().fg(BORDER)),
        Span::styled(" [U] Usage ", tab_style(ActiveTab::Usage)),
        Span::styled("│", Style::default().fg(BORDER)),
        Span::styled(" [C] CLI ", tab_style(ActiveTab::Cli)),
    ]);

    let tab_bar = Paragraph::new(Line::from(tab_spans)).block(
        Block::default()
            .borders(Borders::BOTTOM)
            .border_style(Style::default().fg(BORDER)),
    );
    f.render_widget(tab_bar, chunks[0]);

    match app.tab {
        ActiveTab::Panes => render_cockpit_agents(app, f, chunks[1]),
        ActiveTab::Orch => render_orch_content(app, f, chunks[1], true),
        ActiveTab::Bots => render_bots_content(app, f, chunks[1], true),
        ActiveTab::Usage => render_usage_content(app, f, chunks[1], true),
        ActiveTab::Cli => render_cli_content(app, f, chunks[1]),
        ActiveTab::Launch => render_launch_content(app, f, chunks[1]),
    }
}

fn render_cockpit_agents(app: &mut App, f: &mut Frame, area: Rect) {
    let split = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Percentage(42), Constraint::Percentage(58)])
        .split(area);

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
                "No work panes in this tab. Press 1-9 or d/e/t in Quick Launch."
            }
        } else {
            "Host terminal has no pane list IPC. Use Quick Launch (1-9, d/e/t)."
        };
        let empty = Paragraph::new(msg)
            .style(Style::default().fg(FG_DIM))
            .block(
                Block::default()
                    .title(Span::styled(list_title, Style::default().fg(FG_SEC)))
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(BORDER))
                    .style(Style::default().bg(SURFACE)),
            );
        f.render_widget(empty, split[0]);
    } else {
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
            .block(
                Block::default()
                    .title(Span::styled(list_title, Style::default().fg(FG_SEC)))
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(BORDER))
                    .style(Style::default().bg(SURFACE)),
            );
        f.render_stateful_widget(list, split[0], &mut app.pane_state);
    }

    // Bottom preview: live terminal output or confined chat transcript
    let inner_h = split[1].height.saturating_sub(2) as usize;
    if app.preview_chat {
        let title = " Chat Transcript [v:terminal] ";
        let lines: Vec<Line> = if app.preview_chat_lines.is_empty() {
            vec![Line::from(Span::styled(
                "No confined chat transcript for selected pane.",
                Style::default().fg(FG_DIM),
            ))]
        } else {
            let start = app.preview_chat_lines.len().saturating_sub(inner_h.max(1));
            app.preview_chat_lines[start..]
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
        let card = Paragraph::new(lines).wrap(Wrap { trim: false }).block(
            Block::default()
                .title(Span::styled(title, Style::default().fg(MINT)))
                .borders(Borders::ALL)
                .border_style(Style::default().fg(BORDER))
                .style(Style::default().bg(SURFACE)),
        );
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
            let start = raw_lines.len().saturating_sub(inner_h.max(1));
            raw_lines[start..]
                .iter()
                .map(|l| Line::from(Span::styled(*l, Style::default().fg(FG))))
                .collect()
        };
        let card = Paragraph::new(lines).wrap(Wrap { trim: false }).block(
            Block::default()
                .title(Span::styled(title, Style::default().fg(FG_SEC)))
                .borders(Borders::ALL)
                .border_style(Style::default().fg(BORDER))
                .style(Style::default().bg(SURFACE)),
        );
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
        "Press [:] to run `t0 <args>` or `!<shell>`".to_string()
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
            "Examples: `:usage --quotas`, `:panes`, `:orch runs`, `:!git status`",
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
        .block(
            Block::default()
                .title(Span::styled(
                    " CLI Output (::palette j/k:scroll) ",
                    Style::default().fg(FG_SEC),
                ))
                .borders(Borders::ALL)
                .border_style(Style::default().fg(BORDER))
                .style(Style::default().bg(SURFACE)),
        );
    f.render_widget(card, area);
}

fn render_cockpit_right_rail(app: &App, f: &mut Frame, area: Rect) {
    let split = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Percentage(58), Constraint::Percentage(42)])
        .split(area);

    // Top: QUICK LAUNCH
    let mut launch_lines: Vec<Line> = Vec::new();
    let mut last_group = String::new();
    for p in &app.cfg.profiles {
        if p.group != last_group {
            launch_lines.push(Line::from(Span::styled(
                p.group.clone(),
                Style::default().fg(FG_DIM).add_modifier(Modifier::BOLD),
            )));
            last_group = p.group.clone();
        }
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
        for s in &app.cfg.shells {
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

    let quick = Paragraph::new(launch_lines).block(
        Block::default()
            .title(Span::styled(
                " QUICK LAUNCH ",
                Style::default().fg(FG_SEC).add_modifier(Modifier::BOLD),
            ))
            .borders(Borders::ALL)
            .border_style(Style::default().fg(BORDER))
            .style(Style::default().bg(SURFACE)),
    );
    f.render_widget(quick, split[0]);

    // Bottom: QUOTAS (top 5 compact 10-cell bars)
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

    let quotas_card = Paragraph::new(q_lines).block(
        Block::default()
            .title(Span::styled(
                " QUOTAS ",
                Style::default().fg(FG_SEC).add_modifier(Modifier::BOLD),
            ))
            .borders(Borders::ALL)
            .border_style(Style::default().fg(BORDER))
            .style(Style::default().bg(SURFACE)),
    );
    f.render_widget(quotas_card, split[1]);
}

fn render_cockpit_keybar(app: &App, f: &mut Frame, area: Rect) {
    let hints = Line::from(vec![
        Span::styled(" [:]", Style::default().fg(MINT)),
        Span::styled("cmd ", Style::default().fg(FG_DIM)),
        Span::styled("[p]", Style::default().fg(MINT)),
        Span::styled("proj ", Style::default().fg(FG_DIM)),
        Span::styled("[c]", Style::default().fg(MINT)),
        Span::styled("cd ", Style::default().fg(FG_DIM)),
        Span::styled("[i]", Style::default().fg(MINT)),
        Span::styled("send ", Style::default().fg(FG_DIM)),
        Span::styled("[v]", Style::default().fg(MINT)),
        Span::styled("chat/diff ", Style::default().fg(FG_DIM)),
        Span::styled("[y/N]", Style::default().fg(MINT)),
        Span::styled("appr/deny ", Style::default().fg(FG_DIM)),
        Span::styled("[s]", Style::default().fg(MINT)),
        Span::styled("mode ", Style::default().fg(FG_DIM)),
        Span::styled("[m]", Style::default().fg(MINT)),
        Span::styled("access ", Style::default().fg(FG_DIM)),
        Span::styled("[?]", Style::default().fg(MINT)),
        Span::styled("guide ", Style::default().fg(FG_DIM)),
        Span::styled("[q]", Style::default().fg(MINT)),
        Span::styled("quit", Style::default().fg(FG_DIM)),
    ]);

    let status_color = if app.status_msg.starts_with("Err") || app.cli_ok == Some(false) {
        CORAL
    } else {
        MINT
    };
    let status = Line::from(Span::styled(
        format!(" {}", app.status_msg),
        Style::default().fg(status_color),
    ));

    let bar = Paragraph::new(vec![hints, status]).block(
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
        ActiveTab::Launch => render_launch_content(app, f, chunks[2]),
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

fn render_sidebar_tabs(app: &App, f: &mut Frame, area: Rect) {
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

fn render_launch_content(app: &App, f: &mut Frame, area: Rect) {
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

    f.render_widget(Paragraph::new(lines), area);
}

fn render_sidebar_panes(app: &mut App, f: &mut Frame, area: Rect) {
    let work = app.sorted_work_panes();
    if work.is_empty() {
        let msg = if app.backend.capabilities().can_list {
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
        for q in app.quotas.iter().take(10) {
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
    if app.usage_daily.is_empty() {
        lines.push(Line::from(Span::styled(
            " Run `t0 usage` to scan",
            Style::default().fg(FG_DIM),
        )));
    } else {
        for row in app.usage_daily.iter().take(8) {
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

    let title = if cockpit {
        " Usage & Quotas (R:refresh quotas) "
    } else {
        " Usage "
    };
    let mut block = Block::default()
        .title(Span::styled(title, Style::default().fg(FG_DIM)))
        .border_style(Style::default().fg(BORDER));
    block = if cockpit {
        block
            .borders(Borders::ALL)
            .style(Style::default().bg(SURFACE))
    } else {
        block.borders(Borders::TOP)
    };
    f.render_widget(Paragraph::new(lines).block(block), area);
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
        " Orch & A2A (i:reply G:gate F:fanout v:diff) "
    } else {
        " Orch & A2A "
    };
    let mut block = Block::default()
        .title(Span::styled(title, Style::default().fg(FG_DIM)))
        .border_style(Style::default().fg(BORDER));
    block = if cockpit {
        block
            .borders(Borders::ALL)
            .style(Style::default().bg(SURFACE))
    } else {
        block.borders(Borders::TOP)
    };
    f.render_widget(Paragraph::new(lines).block(block), area);
}

fn render_bots_content(app: &App, f: &mut Frame, area: Rect, cockpit: bool) {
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

    let title = if cockpit {
        " Bots (j/k:select Enter:run) "
    } else {
        " Bots "
    };
    let mut block = Block::default()
        .title(Span::styled(title, Style::default().fg(FG_DIM)))
        .border_style(Style::default().fg(BORDER));
    block = if cockpit {
        block
            .borders(Borders::ALL)
            .style(Style::default().bg(SURFACE))
    } else {
        block.borders(Borders::TOP)
    };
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
    if !app.status_msg.is_empty() {
        lines.push(Line::from(Span::styled(
            app.status_msg.clone(),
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

fn render_overlay(app: &App, f: &mut Frame, area: Rect) {
    match app.overlay {
        InputOverlay::None => {}
        InputOverlay::ChangeDir { ref buf } => {
            let popup = centered_rect(area, area.width.saturating_sub(2).clamp(16, 76), 3);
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
            render_onboarding(f, area, page);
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
                .block(
                    Block::default()
                        .title(Span::styled(
                            " Switch Project (j/k Enter Esc) ",
                            Style::default().fg(MINT).add_modifier(Modifier::BOLD),
                        ))
                        .borders(Borders::ALL)
                        .border_style(Style::default().fg(MINT))
                        .style(Style::default().bg(SURFACE)),
                );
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
                .block(
                    Block::default()
                        .title(Span::styled(title, Style::default().fg(MINT)))
                        .borders(Borders::ALL)
                        .border_style(Style::default().fg(MINT))
                        .style(Style::default().bg(SURFACE)),
                );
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
            let outer = Block::default()
                .title(Span::styled(
                    format!(" Resolve Gate {gate_id} (j/k Enter Esc) "),
                    Style::default().fg(MINT).add_modifier(Modifier::BOLD),
                ))
                .borders(Borders::ALL)
                .border_style(Style::default().fg(MINT))
                .style(Style::default().bg(SURFACE));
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
            let card = Paragraph::new(lines).wrap(Wrap { trim: false }).block(
                Block::default()
                    .title(Span::styled(
                        " Confirm Fanout (Enter / Esc) ",
                        Style::default().fg(MINT).add_modifier(Modifier::BOLD),
                    ))
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(MINT))
                    .style(Style::default().bg(SURFACE)),
            );
            f.render_widget(card, popup);
        }
        InputOverlay::CommandPalette { ref buf } => {
            let popup = centered_rect(area, area.width.saturating_sub(6).clamp(24, 76), 3);
            f.render_widget(Clear, popup);
            let prompt = format!(":{buf}");
            let input = Paragraph::new(prompt)
                .style(Style::default().fg(FG).bg(SURFACE))
                .block(
                    Block::default()
                        .title(Span::styled(
                            " Command Palette (`t0 <args>` or `!<shell>`) ",
                            Style::default().fg(MINT).add_modifier(Modifier::BOLD),
                        ))
                        .borders(Borders::ALL)
                        .border_style(Style::default().fg(MINT))
                        .style(Style::default().bg(SURFACE)),
                );
            f.render_widget(input, popup);
        }
        InputOverlay::DiffViewer {
            ref title,
            ref content,
            scroll,
        } => {
            let popup = centered_rect(
                area,
                area.width.saturating_sub(4).clamp(24, 110),
                area.height.saturating_sub(4).clamp(10, 34),
            );
            f.render_widget(Clear, popup);
            let lines: Vec<Line> = content
                .lines()
                .map(|l| {
                    let color = if l.starts_with('+') && !l.starts_with("+++") {
                        MINT
                    } else if l.starts_with('-') && !l.starts_with("---") {
                        CORAL
                    } else if l.starts_with("@@") || l.starts_with("diff ") {
                        FG_SEC
                    } else {
                        FG
                    };
                    Line::from(Span::styled(l, Style::default().fg(color)))
                })
                .collect();
            let card = Paragraph::new(lines)
                .wrap(Wrap { trim: false })
                .scroll((scroll, 0))
                .block(
                    Block::default()
                        .title(Span::styled(
                            format!(" {title} (j/k:scroll Esc/v/q:close) "),
                            Style::default().fg(MINT).add_modifier(Modifier::BOLD),
                        ))
                        .borders(Borders::ALL)
                        .border_style(Style::default().fg(MINT))
                        .style(Style::default().bg(SURFACE)),
                );
            f.render_widget(card, popup);
        }
    }
}

fn render_onboarding(f: &mut Frame, area: Rect, page: usize) {
    let popup = centered_rect(
        area,
        area.width.saturating_sub(2).clamp(20, 62),
        area.height.saturating_sub(4).clamp(11, 18),
    );
    f.render_widget(Clear, popup);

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
            "Cockpit, Projects & Profiles",
            vec![
                "[p] Switch Project  [c] Add/Change dir",
                "[1-6,a] Launch agents  [7-9,g] Shells/git",
                "[s] Work/Split/Tab  [m] Access Mode:",
                "    Read-Only / Supervised / Full Access",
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
            "Orch, Diff & Bots",
            vec![
                "[O] Orch & A2A: runs, workers & messages",
                "[i] Reply & wake latest ask   [v] Git diff",
                "[G] Resolve open gate   [F] Fan-out tasks",
                "[B] Bots (~/.t0/bots): j/k select, Enter run",
            ],
        ),
        _ => (
            "Usage, CLI Palette & Mobile",
            vec![
                "[U] 14-day tokens & quotas  [R] Refresh",
                "[:] Command palette (`t0 <args>` / `!<cmd>`)",
                "[C] CLI Output view with scrollback",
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
