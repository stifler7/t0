use crate::ActiveTab;
use t0_core::T0Config;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaletteMode {
    Actions,
    T0,
    Shell,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaletteState {
    pub query: String,
    pub selected: usize,
    pub mode: PaletteMode,
}

impl PaletteState {
    pub fn new(mode: PaletteMode) -> Self {
        Self {
            query: String::new(),
            selected: 0,
            mode,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PaletteAction {
    // Navigate
    Launch,
    Agents,
    Orch,
    Bots,
    Usage,
    Cli,
    // Workspace
    SwitchProject,
    ChangeDir,
    AdoptPaneDir,
    ToggleProjectFilter,
    // Launch
    Profile(usize),
    Shell(usize),
    SplitRight,
    SplitDown,
    NewTab,
    CycleLayout,
    CycleAccess,
    NewAgent,
    // Agents
    FocusPane,
    SendMessage,
    TogglePreview,
    Approve,
    Deny,
    KillPane,
    // Orch
    ReplyAsk,
    OpenDiff,
    ResolveGate,
    Fanout,
    NewReviewLoop,
    // Bots
    RunBot,
    // Usage
    RefreshQuotas,
    // Interface
    ToggleZoom,
    ToggleMouse,
    MobileQr,
    Refresh,
    OpenGuide,
    Quit,
    // Commands
    OpenT0Editor,
    RunT0Query,
    RunShellCmd,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaletteItem {
    pub action: PaletteAction,
    pub label: String,
    pub category: &'static str,
    pub shortcut: String,
    pub score: i32,
}

fn is_word_boundary(orig: &[char], idx: usize) -> bool {
    if idx == 0 {
        return true;
    }
    let prev = orig[idx - 1];
    let cur = orig[idx];
    matches!(prev, ' ' | '_' | '-' | '/' | ':' | '.' | '(' | '[')
        || (prev.is_lowercase() && cur.is_uppercase())
}

/// Ordered subsequence fuzzy matcher.
/// Scoring: exact +100, prefix +40, word boundary +12, consecutive +8, char +4, skipped -1.
pub fn fuzzy_score(query: &str, candidate: &str) -> Option<i32> {
    let q_trimmed = query.trim();
    if q_trimmed.is_empty() {
        return Some(0);
    }

    let q_chars: Vec<char> = q_trimmed.chars().flat_map(|c| c.to_lowercase()).collect();
    let orig_chars: Vec<char> = candidate.chars().collect();
    let c_chars: Vec<char> = orig_chars.iter().flat_map(|c| c.to_lowercase()).collect();

    if q_chars.len() > c_chars.len() {
        return None;
    }

    // Fast subsequence verification & optimal score via bounded DP when small.
    let mut base_bonus = 0i32;
    if q_chars == c_chars {
        base_bonus += 100;
    }
    if c_chars.starts_with(&q_chars) {
        base_bonus += 40;
    }

    let q_len = q_chars.len();
    let c_len = c_chars.len();

    // Greedy check first to fail fast on non-matches.
    let mut qi = 0;
    for &ch in &c_chars {
        if qi < q_len && ch == q_chars[qi] {
            qi += 1;
        }
    }
    if qi < q_len {
        return None;
    }

    if q_len <= 32 && c_len <= 128 && orig_chars.len() == c_chars.len() {
        // Memoized DP: best score matching q[qi..] starting at ci, given prev_match_idx.
        const NEG_INF: i32 = i32::MIN / 4;
        // dp[ci] stores best score for current qi ending at candidate index ci.
        let mut prev_dp = vec![NEG_INF; c_len];
        for (ci, &cc) in c_chars.iter().enumerate() {
            if cc == q_chars[0] {
                let mut s = 4 - (ci as i32); // skipped chars before first match: -1 each
                if is_word_boundary(&orig_chars, ci) {
                    s += 12;
                }
                prev_dp[ci] = s;
            }
        }

        for &qc in &q_chars[1..] {
            let mut cur_dp = vec![NEG_INF; c_len];
            // Best prefix value accounting for skipped gap penalty (-1 per skipped char).
            // For j < ci: prev_dp[j] - (ci - j - 1) = (prev_dp[j] + j + 1) - ci.
            let mut best_prior_shifted = NEG_INF;
            for ci in 0..c_len {
                if ci > 0 && prev_dp[ci - 1] > NEG_INF / 2 {
                    let consec = prev_dp[ci - 1]
                        + 4
                        + 8
                        + if is_word_boundary(&orig_chars, ci) {
                            12
                        } else {
                            0
                        };
                    if c_chars[ci] == qc {
                        cur_dp[ci] = cur_dp[ci].max(consec);
                    }
                    // Also update best_prior_shifted with j = ci - 1 for non-consecutive skips.
                    best_prior_shifted = best_prior_shifted.max(prev_dp[ci - 1] + (ci as i32));
                }
                if c_chars[ci] == qc && best_prior_shifted > NEG_INF / 2 {
                    // Gap penalty for j < ci - 1: (prev_dp[j] + j + 1) - ci.
                    let non_consec = (best_prior_shifted - (ci as i32))
                        + 4
                        + if is_word_boundary(&orig_chars, ci) {
                            12
                        } else {
                            0
                        };
                    cur_dp[ci] = cur_dp[ci].max(non_consec);
                }
            }
            prev_dp = cur_dp;
        }

        let best_end = prev_dp.into_iter().max().unwrap_or(NEG_INF);
        if best_end <= NEG_INF / 2 {
            return None;
        }
        return Some(base_bonus + best_end);
    }

    // Linear fallback for very long strings.
    let mut score = base_bonus;
    let mut prev_idx: Option<usize> = None;
    let mut q_idx = 0;
    for (ci, &cc) in c_chars.iter().enumerate() {
        if q_idx < q_len && cc == q_chars[q_idx] {
            score += 4;
            if let Some(p) = prev_idx {
                if ci == p + 1 {
                    score += 8;
                } else {
                    score -= (ci - p - 1) as i32;
                }
            } else {
                score -= ci as i32;
            }
            if orig_chars.len() == c_chars.len() && is_word_boundary(&orig_chars, ci) {
                score += 12;
            }
            prev_idx = Some(ci);
            q_idx += 1;
        }
    }
    Some(score)
}

/// Builds ranked palette items for `PaletteMode::Actions`, applying `+15` active-view boost.
pub fn rank_palette_actions(
    query: &str,
    cfg: &T0Config,
    active_tab: ActiveTab,
    wide: bool,
    mouse_enabled: bool,
    zoom_center: bool,
) -> Vec<PaletteItem> {
    struct RawEntry {
        action: PaletteAction,
        label: String,
        category: &'static str,
        shortcut: String,
        active_tab: Option<ActiveTab>,
    }

    let z_owned = cfg.profiles.iter().any(|p| p.key.eq_ignore_ascii_case("z"))
        || cfg.shells.iter().any(|s| s.key.eq_ignore_ascii_case("z"));

    let mut entries: Vec<RawEntry> = vec![
        // Navigate
        RawEntry {
            action: PaletteAction::Agents,
            label: "Go to Agents View".into(),
            category: "Navigate",
            shortcut: "P".into(),
            active_tab: None,
        },
        RawEntry {
            action: PaletteAction::Orch,
            label: "Go to Orch & A2A View".into(),
            category: "Navigate",
            shortcut: "O".into(),
            active_tab: None,
        },
        RawEntry {
            action: PaletteAction::Bots,
            label: "Go to Bots View".into(),
            category: "Navigate",
            shortcut: "B".into(),
            active_tab: None,
        },
        RawEntry {
            action: PaletteAction::Usage,
            label: "Go to Usage & Quotas View".into(),
            category: "Navigate",
            shortcut: "U".into(),
            active_tab: None,
        },
        RawEntry {
            action: PaletteAction::Launch,
            label: "Go to Launch View".into(),
            category: "Navigate",
            shortcut: "L".into(),
            active_tab: None,
        },
        RawEntry {
            action: PaletteAction::Cli,
            label: "Go to CLI Output View".into(),
            category: "Navigate",
            shortcut: if wide { "C" } else { "-" }.into(),
            active_tab: None,
        },
        // Workspace
        RawEntry {
            action: PaletteAction::SwitchProject,
            label: "Switch Project".into(),
            category: "Workspace",
            shortcut: "p".into(),
            active_tab: None,
        },
        RawEntry {
            action: PaletteAction::ChangeDir,
            label: "Change Working Directory".into(),
            category: "Workspace",
            shortcut: "c".into(),
            active_tab: None,
        },
        RawEntry {
            action: PaletteAction::AdoptPaneDir,
            label: "Adopt Selected Pane Directory".into(),
            category: "Workspace",
            shortcut: "p".into(),
            active_tab: Some(ActiveTab::Panes),
        },
        RawEntry {
            action: PaletteAction::ToggleProjectFilter,
            label: "Toggle Current Project Pane Filter".into(),
            category: "Workspace",
            shortcut: "F".into(),
            active_tab: Some(ActiveTab::Panes),
        },
        // Launch
        RawEntry {
            action: PaletteAction::NewAgent,
            label: "New Agent Modal".into(),
            category: "Launch",
            shortcut: "n".into(),
            active_tab: Some(ActiveTab::Launch),
        },
        RawEntry {
            action: PaletteAction::SplitRight,
            label: "Split Shell Right".into(),
            category: "Launch",
            shortcut: "d".into(),
            active_tab: None,
        },
        RawEntry {
            action: PaletteAction::SplitDown,
            label: "Split Shell Down".into(),
            category: "Launch",
            shortcut: "e".into(),
            active_tab: None,
        },
        RawEntry {
            action: PaletteAction::NewTab,
            label: "New Shell Tab".into(),
            category: "Launch",
            shortcut: "t".into(),
            active_tab: None,
        },
        RawEntry {
            action: PaletteAction::CycleLayout,
            label: "Cycle Launch Mode (Work / Split / Tab)".into(),
            category: "Launch",
            shortcut: "s".into(),
            active_tab: None,
        },
        RawEntry {
            action: PaletteAction::CycleAccess,
            label: "Cycle Access Mode (Read-Only / Supervised / Full)".into(),
            category: "Launch",
            shortcut: "m".into(),
            active_tab: None,
        },
        // Agents
        RawEntry {
            action: PaletteAction::FocusPane,
            label: "Focus Selected Pane".into(),
            category: "Agents",
            shortcut: "Enter".into(),
            active_tab: Some(ActiveTab::Panes),
        },
        RawEntry {
            action: PaletteAction::SendMessage,
            label: "Send Prompt to Selected Pane".into(),
            category: "Agents",
            shortcut: "i".into(),
            active_tab: Some(ActiveTab::Panes),
        },
        RawEntry {
            action: PaletteAction::TogglePreview,
            label: "Toggle Terminal / Chat Preview".into(),
            category: "Agents",
            shortcut: "v".into(),
            active_tab: Some(ActiveTab::Panes),
        },
        RawEntry {
            action: PaletteAction::Approve,
            label: "Approve Pending Pane Prompt".into(),
            category: "Agents",
            shortcut: "y".into(),
            active_tab: Some(ActiveTab::Panes),
        },
        RawEntry {
            action: PaletteAction::Deny,
            label: "Deny Pending Pane Prompt".into(),
            category: "Agents",
            shortcut: "N".into(),
            active_tab: Some(ActiveTab::Panes),
        },
        RawEntry {
            action: PaletteAction::KillPane,
            label: "Kill Selected Pane".into(),
            category: "Agents",
            shortcut: "x".into(),
            active_tab: Some(ActiveTab::Panes),
        },
        // Orch
        RawEntry {
            action: PaletteAction::ReplyAsk,
            label: "Reply & Wake Open Ask".into(),
            category: "Orch",
            shortcut: "i".into(),
            active_tab: Some(ActiveTab::Orch),
        },
        RawEntry {
            action: PaletteAction::OpenDiff,
            label: "Open Dispatch Git Diff".into(),
            category: "Orch",
            shortcut: "v".into(),
            active_tab: Some(ActiveTab::Orch),
        },
        RawEntry {
            action: PaletteAction::ResolveGate,
            label: "Resolve Open Decision Gate".into(),
            category: "Orch",
            shortcut: "G".into(),
            active_tab: Some(ActiveTab::Orch),
        },
        RawEntry {
            action: PaletteAction::Fanout,
            label: "Fan-out Ready Tasks".into(),
            category: "Orch",
            shortcut: "F".into(),
            active_tab: Some(ActiveTab::Orch),
        },
        RawEntry {
            action: PaletteAction::NewReviewLoop,
            label: "New Review Loop (Build + Review + Fix)".into(),
            category: "Orch",
            shortcut: "W".into(),
            active_tab: Some(ActiveTab::Orch),
        },
        // Bots
        RawEntry {
            action: PaletteAction::RunBot,
            label: "Run Selected Bot".into(),
            category: "Bots",
            shortcut: "Enter".into(),
            active_tab: Some(ActiveTab::Bots),
        },
        // Usage
        RawEntry {
            action: PaletteAction::RefreshQuotas,
            label: "Refresh Usage & Quotas".into(),
            category: "Usage",
            shortcut: "R".into(),
            active_tab: Some(ActiveTab::Usage),
        },
        // Interface
        RawEntry {
            action: PaletteAction::ToggleZoom,
            label: if zoom_center {
                "Exit Zoom Center Mode".into()
            } else {
                "Zoom Center Stage (100% Width)".into()
            },
            category: "Interface",
            shortcut: if z_owned { "-" } else { "z" }.into(),
            active_tab: None,
        },
        RawEntry {
            action: PaletteAction::ToggleMouse,
            label: if mouse_enabled {
                "Disable Mouse Capture (Terminal Selection)".into()
            } else {
                "Enable Mouse Capture".into()
            },
            category: "Interface",
            shortcut: "-".into(),
            active_tab: None,
        },
        RawEntry {
            action: PaletteAction::MobileQr,
            label: "Mobile Pairing QR".into(),
            category: "Interface",
            shortcut: "Q".into(),
            active_tab: None,
        },
        RawEntry {
            action: PaletteAction::Refresh,
            label: "Refresh State".into(),
            category: "Interface",
            shortcut: "r".into(),
            active_tab: None,
        },
        RawEntry {
            action: PaletteAction::OpenGuide,
            label: "Open t0 Guide".into(),
            category: "Interface",
            shortcut: "?".into(),
            active_tab: None,
        },
        RawEntry {
            action: PaletteAction::Quit,
            label: "Quit t0".into(),
            category: "Interface",
            shortcut: "q".into(),
            active_tab: None,
        },
        // Commands
        RawEntry {
            action: PaletteAction::OpenT0Editor,
            label: "Run t0 Subcommand (:)".into(),
            category: "Commands",
            shortcut: ":".into(),
            active_tab: None,
        },
        RawEntry {
            action: PaletteAction::RunShellCmd,
            label: "Run Shell Command (!)".into(),
            category: "Commands",
            shortcut: "!".into(),
            active_tab: None,
        },
    ];

    for (idx, p) in cfg.profiles.iter().enumerate() {
        entries.push(RawEntry {
            action: PaletteAction::Profile(idx),
            label: format!("Launch Profile {} ({})", p.name, p.provider),
            category: "Launch",
            shortcut: p.key.clone(),
            active_tab: Some(ActiveTab::Launch),
        });
    }
    for (idx, s) in cfg.shells.iter().enumerate() {
        entries.push(RawEntry {
            action: PaletteAction::Shell(idx),
            label: format!("Launch Shell {}", s.name),
            category: "Launch",
            shortcut: s.key.clone(),
            active_tab: Some(ActiveTab::Launch),
        });
    }

    let q_trimmed = query.trim();
    let mut ranked: Vec<(usize, PaletteItem)> = Vec::new();
    for (order, entry) in entries.into_iter().enumerate() {
        let haystack = format!("{} {}", entry.category, entry.label);
        let base_score = if q_trimmed.is_empty() {
            Some(0)
        } else {
            fuzzy_score(q_trimmed, &entry.label)
                .into_iter()
                .chain(fuzzy_score(q_trimmed, &haystack).map(|s| s - 2))
                .max()
        };
        if let Some(mut score) = base_score {
            if entry.active_tab == Some(active_tab) {
                score += 15;
            }
            ranked.push((
                order,
                PaletteItem {
                    action: entry.action,
                    label: entry.label,
                    category: entry.category,
                    shortcut: entry.shortcut,
                    score,
                },
            ));
        }
    }

    ranked.sort_by(|(oa, a), (ob, b)| b.score.cmp(&a.score).then_with(|| oa.cmp(ob)));
    let mut items: Vec<PaletteItem> = ranked.into_iter().map(|(_, item)| item).collect();

    if items.is_empty() && !q_trimmed.is_empty() {
        items.push(PaletteItem {
            action: PaletteAction::RunT0Query,
            label: format!("Run t0 {q_trimmed}"),
            category: "CLI",
            shortcut: "Enter".into(),
            score: 0,
        });
    }
    items
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use t0_core::{AccessMode, GeneralConfig, HooksConfig, LaunchMode, ServerConfig};

    fn empty_cfg() -> T0Config {
        T0Config {
            general: GeneralConfig {
                terminal: "mock".into(),
                default_mode: LaunchMode::Work,
                default_access_mode: AccessMode::Supervised,
                db_path: ":memory:".into(),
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
    fn fuzzy_score_ranks_exact_prefix_boundary_and_rejects_non_matches() {
        let exact = fuzzy_score("Quit", "Quit").expect("exact matches");
        let prefix = fuzzy_score("Qui", "Quit").expect("prefix matches");
        let non_prefix = fuzzy_score("Qui", "Requite").expect("subsequence matches");
        assert!(exact > prefix, "exact={exact} <= prefix={prefix}");
        assert!(
            prefix > non_prefix,
            "prefix={prefix} <= non_prefix={non_prefix}"
        );

        // Word boundary "nd" in "New Dispatch" outranks mid-word "nd" in "Send".
        let boundary = fuzzy_score("nd", "New Dispatch").expect("boundary matches");
        let mid_word = fuzzy_score("nd", "Sending").expect("mid_word matches");
        assert!(
            boundary > mid_word,
            "boundary={boundary} <= mid_word={mid_word}"
        );

        // Non-matching subsequence is rejected.
        assert_eq!(fuzzy_score("xyz", "Open Diff"), None);
        assert_eq!(fuzzy_score("cba", "abc"), None);
    }

    #[test]
    fn empty_match_falls_back_to_explicit_t0_subcommand_never_shell() {
        let items = rank_palette_actions(
            "orch runs",
            &empty_cfg(),
            ActiveTab::Orch,
            true,
            true,
            false,
        );
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].action, PaletteAction::RunT0Query);
        assert_eq!(items[0].label, "Run t0 orch runs");

        // Matching "Subcommand" yields OpenT0Editor, distinct from RunT0Query.
        let sub_items = rank_palette_actions(
            "Subcommand",
            &empty_cfg(),
            ActiveTab::Orch,
            true,
            true,
            false,
        );
        assert_eq!(sub_items[0].action, PaletteAction::OpenT0Editor);

        // Launcher ownership of 'z' suppresses the 'z' shortcut on ToggleZoom.
        let mut cfg_z = empty_cfg();
        cfg_z.profiles.push(t0_core::ProfileConfig {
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
        let z_items = rank_palette_actions("Zoom", &cfg_z, ActiveTab::Orch, true, true, false);
        let zoom = z_items
            .iter()
            .find(|i| i.action == PaletteAction::ToggleZoom)
            .unwrap();
        assert_eq!(zoom.shortcut, "-");
    }
}
