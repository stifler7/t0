use anyhow::{Result, bail};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use t0_core::{T0Config, expand_tilde, git_branch};
use t0_terminal::{PaneInfo, PaneKind};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectEntry {
    pub name: String,
    pub path: PathBuf,
    pub branch: Option<String>,
    pub pane_count: usize,
    pub agent_count: usize,
    pub saved: bool,
}

fn strip_verbatim_prefix(p: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        let s = p.to_string_lossy();
        if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
            return PathBuf::from(format!(r"\\{rest}"));
        }
        if let Some(rest) = s.strip_prefix(r"\\?\") {
            return PathBuf::from(rest);
        }
    }
    p
}

fn normalize_existing_dir(dir: &Path) -> Option<PathBuf> {
    if dir.as_os_str().is_empty() || !dir.is_dir() {
        return None;
    }
    std::fs::canonicalize(dir).ok().map(strip_verbatim_prefix)
}

fn dedup_key(path: &Path) -> String {
    #[cfg(windows)]
    {
        path.to_string_lossy().to_ascii_lowercase()
    }
    #[cfg(not(windows))]
    {
        path.to_string_lossy().to_string()
    }
}

fn dir_display_name(path: &Path) -> String {
    path.file_name()
        .map(|s| s.to_string_lossy().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| path.to_string_lossy().to_string())
}

/// Merges saved `cfg.projects`, `current_dir`, and distinct valid `cwd` directories from `panes`,
/// deduplicating by normalized canonical path (case-insensitive on Windows).
pub fn build_project_list(
    cfg: &T0Config,
    current_dir: &Path,
    panes: &[PaneInfo],
) -> Vec<ProjectEntry> {
    let current_norm = normalize_existing_dir(current_dir).unwrap_or_else(|| {
        std::path::absolute(current_dir)
            .map(strip_verbatim_prefix)
            .unwrap_or_else(|_| current_dir.to_path_buf())
    });
    let current_key = dedup_key(&current_norm);

    let mut saved_keys: HashSet<String> = HashSet::new();
    let mut ordered_paths: Vec<(String, PathBuf)> = Vec::new();
    let mut seen_keys: HashSet<String> = HashSet::new();

    let mut push_candidate = |path: PathBuf, is_saved: bool| {
        let key = dedup_key(&path);
        if is_saved {
            saved_keys.insert(key.clone());
        }
        if seen_keys.insert(key.clone()) {
            ordered_paths.push((key, path));
        }
    };

    push_candidate(current_norm.clone(), false);

    for raw in &cfg.projects {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let expanded = expand_tilde(trimmed);
        if let Some(norm) = normalize_existing_dir(&expanded) {
            push_candidate(norm, true);
        }
    }

    let mut pane_counts: std::collections::HashMap<String, (usize, usize)> =
        std::collections::HashMap::new();

    for pane in panes {
        if pane.kind == PaneKind::Sidebar {
            continue;
        }
        let Some(raw_cwd) = pane.cwd.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
            continue;
        };
        let expanded = expand_tilde(raw_cwd);
        let Some(norm) = normalize_existing_dir(&expanded) else {
            continue;
        };
        let key = dedup_key(&norm);
        push_candidate(norm, false);

        let entry = pane_counts.entry(key).or_insert((0, 0));
        entry.0 += 1;
        if matches!(pane.kind, PaneKind::Agent(_)) {
            entry.1 += 1;
        }
    }

    let mut entries: Vec<ProjectEntry> = ordered_paths
        .into_iter()
        .map(|(key, path)| {
            let (pane_count, agent_count) = pane_counts.get(&key).copied().unwrap_or((0, 0));
            let saved = saved_keys.contains(&key);
            let branch = git_branch(&path);
            ProjectEntry {
                name: dir_display_name(&path),
                path,
                branch,
                pane_count,
                agent_count,
                saved,
            }
        })
        .collect();

    entries.sort_by(|a, b| {
        let a_cur = dedup_key(&a.path) == current_key;
        let b_cur = dedup_key(&b.path) == current_key;
        b_cur
            .cmp(&a_cur)
            .then_with(|| b.pane_count.cmp(&a.pane_count))
            .then_with(|| b.agent_count.cmp(&a.agent_count))
            .then_with(|| {
                a.name
                    .to_ascii_lowercase()
                    .cmp(&b.name.to_ascii_lowercase())
            })
            .then_with(|| a.path.cmp(&b.path))
    });

    entries
}

/// Validates and persists a project directory into `cfg.projects` without duplicates.
pub fn save_project_to_config(cfg: &mut T0Config, config_path: &Path, dir: &Path) -> Result<()> {
    if !dir.is_dir() {
        bail!("project path is not a directory: {}", dir.display());
    }
    let canon = std::fs::canonicalize(dir).map(strip_verbatim_prefix)?;
    let target_key = dedup_key(&canon);

    let already_saved = cfg.projects.iter().any(|existing| {
        let expanded = expand_tilde(existing.trim());
        normalize_existing_dir(&expanded)
            .map(|p| dedup_key(&p) == target_key)
            .unwrap_or(false)
    });

    if !already_saved {
        cfg.projects.push(canon.to_string_lossy().to_string());
        if let Err(err) = cfg.save(config_path) {
            cfg.projects.pop();
            return Err(err);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use t0_core::{AccessMode, GeneralConfig, HooksConfig, LaunchMode, ServerConfig};

    fn base_cfg() -> T0Config {
        T0Config {
            general: GeneralConfig {
                terminal: "mock".into(),
                default_mode: LaunchMode::Work,
                default_access_mode: AccessMode::Supervised,
                db_path: "/nonexistent/t0-projects-test.db".into(),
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

    fn make_pane(id: &str, cwd: Option<&str>, kind: PaneKind) -> PaneInfo {
        PaneInfo {
            pane_id: id.into(),
            tab_id: "0".into(),
            window_id: "0".into(),
            title: "pane".into(),
            cwd: cwd.map(str::to_string),
            cols: 80,
            rows: 24,
            is_active: false,
            kind,
        }
    }

    #[test]
    fn build_project_list_deduplicates_counts_panes_and_orders_current_first() {
        let base = std::env::temp_dir().join(format!("t0-proj-list-{}", std::process::id()));
        let cur = base.join("current-repo");
        let other = base.join("other-repo");
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&cur).unwrap();
        std::fs::create_dir_all(&other).unwrap();

        let mut cfg = base_cfg();
        cfg.projects = vec![
            other.to_string_lossy().to_string(),
            cur.to_string_lossy().to_string(),
            base.join("missing-dir").to_string_lossy().to_string(),
        ];

        // On Windows, verify case-insensitive deduplication against saved cfg.projects.
        #[cfg(windows)]
        let other_variant = other.to_string_lossy().to_ascii_uppercase();
        #[cfg(not(windows))]
        let other_variant = format!("{}/.", other.to_string_lossy());

        let panes = vec![
            make_pane(
                "0",
                Some(&cur.to_string_lossy()),
                PaneKind::Sidebar, // Sidebar must not inflate project pane count.
            ),
            make_pane(
                "1",
                Some(&other.to_string_lossy()),
                PaneKind::Agent("codex".into()),
            ),
            make_pane("2", Some(&other_variant), PaneKind::IdleShell),
            make_pane(
                "3",
                Some(&cur.to_string_lossy()),
                PaneKind::Agent("claude".into()),
            ),
        ];

        let list = build_project_list(&cfg, &cur, &panes);
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].name, "current-repo");
        assert_eq!(list[0].pane_count, 1);
        assert_eq!(list[0].agent_count, 1);
        assert!(list[0].saved);

        assert_eq!(list[1].name, "other-repo");
        assert_eq!(list[1].pane_count, 2);
        assert_eq!(list[1].agent_count, 1);
        assert!(list[1].saved);

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn save_project_to_config_persists_idempotently_and_rejects_missing_dir() {
        let base = std::env::temp_dir().join(format!("t0-proj-save-{}", std::process::id()));
        let proj = base.join("alpha");
        let missing = base.join("does-not-exist");
        let cfg_path = base.join("config.toml");
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&proj).unwrap();

        let mut cfg = base_cfg();
        assert!(save_project_to_config(&mut cfg, &cfg_path, &missing).is_err());

        save_project_to_config(&mut cfg, &cfg_path, &proj).unwrap();
        assert_eq!(cfg.projects.len(), 1);
        assert!(cfg_path.is_file());

        // Second save of same path (even via non-canonical `.` segment) is a no-op.
        save_project_to_config(&mut cfg, &cfg_path, &proj.join(".")).unwrap();
        assert_eq!(cfg.projects.len(), 1);

        let (loaded, _) = T0Config::load_or_discover(Some(&cfg_path)).expect("saved config parses");
        assert_eq!(loaded.projects, cfg.projects);

        let _ = std::fs::remove_dir_all(&base);
    }
}
