use crate::{PaneInfo, PaneKind, SplitDirection, TerminalBackend};
use anyhow::Result;
use std::path::Path;
use t0_core::LaunchMode;

#[derive(Debug, Clone, Copy)]
pub enum ForceLayout {
    UseMode(LaunchMode),
    SplitRight,
    SplitDown,
    Tab,
}

pub fn work_panes_in_current_tab(backend: &dyn TerminalBackend, all: &[PaneInfo]) -> Vec<PaneInfo> {
    let Some(my_id) = backend.self_pane_id() else {
        return all.to_vec();
    };
    let my_tab = all
        .iter()
        .find(|p| p.pane_id == my_id)
        .map(|p| p.tab_id.as_str());
    all.iter()
        .filter(|p| p.pane_id != my_id && my_tab.map(|t| p.tab_id.as_str() == t).unwrap_or(true))
        .cloned()
        .collect()
}

pub fn launch_in_work_area(
    backend: &dyn TerminalBackend,
    work_dir: &Path,
    workdir_changed: &mut bool,
    label: &str,
    shell_command: &str,
    spawn_args: &[String],
    layout: ForceLayout,
) -> Result<String> {
    let caps = backend.capabilities();
    let all_panes = if caps.can_list {
        backend.list_panes().unwrap_or_default()
    } else {
        Vec::new()
    };
    let work_panes = work_panes_in_current_tab(backend, &all_panes);

    if matches!(
        layout,
        ForceLayout::Tab | ForceLayout::UseMode(LaunchMode::Tab)
    ) {
        backend.spawn_tab(work_dir, spawn_args)?;
        return Ok(format!("Tab: {label}"));
    }

    // In Work mode, reuse the largest idle shell pane so we don't multiply panes unnecessarily.
    if matches!(layout, ForceLayout::UseMode(LaunchMode::Work))
        && caps.can_send
        && !shell_command.is_empty()
    {
        let mut idle: Vec<&PaneInfo> = work_panes
            .iter()
            .filter(|p| p.kind == PaneKind::IdleShell)
            .collect();
        idle.sort_by_key(|p| std::cmp::Reverse(p.cols * p.rows));
        if let Some(target) = idle.first() {
            let line = format_shell_command(label, shell_command, work_dir, *workdir_changed);
            *workdir_changed = false;
            backend.send_text(&target.pane_id, &line)?;
            let _ = backend.focus_pane(&target.pane_id);
            return Ok(format!("Opened in pane #{}: {label}", target.pane_id));
        }
    }

    // Otherwise split cleanly inside the work area (never shrinking the left t0 sidebar).
    let (target_id, dir, percent) =
        if let Some(largest) = work_panes.iter().max_by_key(|p| p.cols * p.rows) {
            let dir = match layout {
                ForceLayout::SplitRight => SplitDirection::Right,
                ForceLayout::SplitDown => SplitDirection::Bottom,
                _ if largest.cols >= 130 => SplitDirection::Right,
                _ => SplitDirection::Bottom,
            };
            (Some(largest.pane_id.as_str()), dir, 50u8)
        } else {
            let dir = match layout {
                ForceLayout::SplitDown => SplitDirection::Bottom,
                _ => SplitDirection::Right,
            };
            (backend.self_pane_id().as_deref().map(|_| ""), dir, 82u8)
        };

    let own = backend.self_pane_id();
    let resolved_target = match target_id {
        Some("") => own.as_deref(),
        other => other,
    };

    let new_id = backend.split_pane(resolved_target, dir, percent, work_dir, spawn_args)?;
    if let Some(ref pid) = new_id {
        let _ = backend.focus_pane(pid);
        Ok(format!("Split pane #{pid}: {label}"))
    } else {
        Ok(format!("Split: {label}"))
    }
}

#[cfg(any(windows, test))]
fn escape_ps_single_quoted(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        if ch.is_control() {
            continue;
        }
        // PowerShell accepts ASCII ' plus Unicode curly single quotes as string delimiters.
        if matches!(ch, '\'' | '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}') {
            out.push(ch);
            out.push(ch);
        } else {
            out.push(ch);
        }
    }
    out
}

fn format_shell_command(
    label: &str,
    shell_command: &str,
    work_dir: &Path,
    cd_first: bool,
) -> String {
    #[cfg(windows)]
    {
        let safe_label = escape_ps_single_quoted(label);
        let prefix = if cd_first {
            let safe_dir = escape_ps_single_quoted(&work_dir.to_string_lossy());
            format!("Set-Location -LiteralPath '{safe_dir}'; ")
        } else {
            String::new()
        };
        format!("{prefix}$Host.UI.RawUI.WindowTitle = '{safe_label}'; {shell_command}\r")
    }
    #[cfg(not(windows))]
    {
        let _ = label;
        let prefix = if cd_first {
            let clean: String = work_dir
                .to_string_lossy()
                .chars()
                .filter(|c| !c.is_control())
                .collect();
            let safe_dir = clean.replace('\'', "'\\''");
            format!("cd '{safe_dir}' && ")
        } else {
            String::new()
        };
        format!("{prefix}{shell_command}\n")
    }
}

#[cfg(test)]
mod tests {
    use super::escape_ps_single_quoted;

    #[test]
    fn test_escape_ps_single_quoted_neutralizes_quotes_and_control_chars() {
        assert_eq!(escape_ps_single_quoted("it's"), "it''s");
        assert_eq!(
            escape_ps_single_quoted("a\u{2018}b\u{2019}c\u{201A}d\u{201B}e"),
            "a\u{2018}\u{2018}b\u{2019}\u{2019}c\u{201A}\u{201A}d\u{201B}\u{201B}e"
        );
        assert_eq!(escape_ps_single_quoted("hi\r\n\0there"), "hithere");
    }
}
