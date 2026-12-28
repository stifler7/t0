use crate::validate::validate_safe_identifier;
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

const WORKTREES_DIR: &str = ".t0-worktrees";

fn is_symlink_or_reparse_point(path: &Path) -> Result<bool> {
    let meta = fs::symlink_metadata(path)
        .with_context(|| format!("reading symlink metadata for {}", path.display()))?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        Ok(meta.file_type().is_symlink()
            || (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0)
    }
    #[cfg(not(windows))]
    {
        Ok(meta.file_type().is_symlink())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeInfo {
    pub name: String,
    pub path: String,
    pub branch: Option<String>,
    pub dirty: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeDiff {
    pub status_short: String,
    pub diff: String,
    pub truncated: bool,
}

/// Creates an isolated git worktree under `<repo_root>/.t0-worktrees/<name>` on branch `t0/<name>`.
/// Strictly validates `name` and invokes `git` directly via argv (never via a shell).
pub fn create_worktree(repo_root: &Path, name: &str) -> Result<(PathBuf, String)> {
    validate_safe_identifier(name)?;
    if !repo_root.exists() {
        bail!("repository root does not exist: {}", repo_root.display());
    }
    let repo_root = std::path::absolute(repo_root)
        .with_context(|| format!("resolving absolute repo root {}", repo_root.display()))?;

    let base_dir = repo_root.join(WORKTREES_DIR);
    fs::create_dir_all(&base_dir)
        .with_context(|| format!("creating worktrees dir {}", base_dir.display()))?;

    let wt_path = base_dir.join(name);
    if wt_path.exists() {
        bail!("worktree path already exists: {}", wt_path.display());
    }

    let branch = format!("t0/{name}");
    let out = Command::new("git")
        .arg("-C")
        .arg(&repo_root)
        .arg("worktree")
        .arg("add")
        .arg("-b")
        .arg(&branch)
        .arg(&wt_path)
        .output()
        .context("running git worktree add")?;

    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        bail!("git worktree add failed: {stderr}");
    }

    Ok((wt_path, branch))
}

/// Checks whether a git worktree has any uncommitted or untracked changes via `git status --porcelain`.
pub fn is_worktree_dirty(wt_path: &Path) -> Result<bool> {
    if !wt_path.exists() {
        bail!("worktree path does not exist: {}", wt_path.display());
    }
    let out = Command::new("git")
        .arg("-C")
        .arg(wt_path)
        .arg("status")
        .arg("--porcelain")
        .output()
        .with_context(|| format!("checking git status in {}", wt_path.display()))?;

    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        bail!("git status failed in {}: {stderr}", wt_path.display());
    }

    Ok(!String::from_utf8_lossy(&out.stdout).trim().is_empty())
}

/// Removes a git worktree.
/// Refuses deletion if `git status --porcelain` reports uncommitted changes unless `force == true`.
pub fn remove_worktree(repo_root: &Path, wt_path: &Path, force: bool) -> Result<()> {
    if fs::symlink_metadata(wt_path).is_err() {
        bail!("worktree path does not exist: {}", wt_path.display());
    }
    if is_symlink_or_reparse_point(wt_path)? {
        bail!(
            "refusing to remove symlinked worktree path: {}",
            wt_path.display()
        );
    }

    let wt_root = repo_root.join(".t0-worktrees");
    if wt_root.exists() {
        if is_symlink_or_reparse_point(&wt_root)? {
            bail!(
                "refusing symlinked worktrees directory: {}",
                wt_root.display()
            );
        }
        let canon_root = wt_root
            .canonicalize()
            .with_context(|| format!("canonicalizing {}", wt_root.display()))?;
        let canon_wt = wt_path
            .canonicalize()
            .with_context(|| format!("canonicalizing {}", wt_path.display()))?;
        if !canon_wt.starts_with(&canon_root) || canon_wt == canon_root {
            bail!(
                "refusing to remove path outside .t0-worktrees: {}",
                wt_path.display()
            );
        }
    }

    if !force && is_worktree_dirty(wt_path)? {
        bail!(
            "refusing to remove dirty worktree {} (uncommitted changes present; pass force=true to override)",
            wt_path.display()
        );
    }

    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(repo_root).arg("worktree").arg("remove");
    if force {
        cmd.arg("--force");
    }
    cmd.arg(wt_path);

    let out = cmd.output().context("running git worktree remove")?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        bail!("git worktree remove failed: {stderr}");
    }

    Ok(())
}

/// Lists worktrees under `<repo_root>/.t0-worktrees/*` with branch and dirty status.
/// Skips symlinks/reparse points and treats unreadable worktrees fail-safely as dirty.
pub fn list_worktrees(repo_root: &Path) -> Result<Vec<WorktreeInfo>> {
    let base_dir = repo_root.join(WORKTREES_DIR);
    if fs::symlink_metadata(&base_dir).is_err() {
        return Ok(Vec::new());
    }
    if is_symlink_or_reparse_point(&base_dir)? {
        bail!(
            "refusing symlinked worktrees directory: {}",
            base_dir.display()
        );
    }
    if !base_dir.is_dir() {
        return Ok(Vec::new());
    }

    let mut out = Vec::new();
    for entry in fs::read_dir(&base_dir)
        .with_context(|| format!("reading worktrees dir {}", base_dir.display()))?
    {
        let entry = entry?;
        let path = entry.path();
        if is_symlink_or_reparse_point(&path).unwrap_or(true) || !path.is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        let branch = Command::new("git")
            .arg("-C")
            .arg(&path)
            .arg("branch")
            .arg("--show-current")
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .filter(|s| !s.is_empty());
        let dirty = is_worktree_dirty(&path).unwrap_or(true);
        out.push(WorktreeInfo {
            name,
            path: path.to_string_lossy().to_string(),
            branch,
            dirty,
        });
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(out)
}

/// Removes clean worktrees inside `<repo_root>/.t0-worktrees` whose directory name
/// appears in `eligible_names`, safely skipping any dirty or unreadable worktree.
pub fn sweep_clean_worktrees(repo_root: &Path, eligible_names: &[String]) -> Result<Vec<String>> {
    let mut eligible = std::collections::HashSet::with_capacity(eligible_names.len());
    for name in eligible_names {
        validate_safe_identifier(name)?;
        eligible.insert(name.as_str());
    }
    if eligible.is_empty() {
        return Ok(Vec::new());
    }

    let base_dir = repo_root.join(WORKTREES_DIR);
    if fs::symlink_metadata(&base_dir).is_err() {
        return Ok(Vec::new());
    }
    if is_symlink_or_reparse_point(&base_dir)? {
        bail!(
            "refusing symlinked worktrees directory: {}",
            base_dir.display()
        );
    }
    if !base_dir.is_dir() {
        return Ok(Vec::new());
    }

    let mut removed = Vec::new();
    for entry in fs::read_dir(&base_dir)
        .with_context(|| format!("reading worktrees dir {}", base_dir.display()))?
    {
        let entry = entry?;
        let path = entry.path();
        if is_symlink_or_reparse_point(&path).unwrap_or(true) || !path.is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        if !eligible.contains(name.as_str()) {
            continue;
        }
        if matches!(is_worktree_dirty(&path), Ok(false)) {
            remove_worktree(repo_root, &path, false)?;
            removed.push(name);
        }
    }
    removed.sort();
    Ok(removed)
}

/// Collects `git status --short` and `git diff HEAD` (falling back to `git diff` on unborn HEAD),
/// safely truncating `diff` on a UTF-8 char boundary at `max_bytes`.
pub fn diff_worktree(wt_path: &Path, max_bytes: usize) -> Result<WorktreeDiff> {
    if !wt_path.exists() {
        bail!("worktree path does not exist: {}", wt_path.display());
    }

    let status_out = Command::new("git")
        .arg("-C")
        .arg(wt_path)
        .arg("status")
        .arg("--short")
        .output()
        .with_context(|| format!("running git status --short in {}", wt_path.display()))?;
    if !status_out.status.success() {
        let stderr = String::from_utf8_lossy(&status_out.stderr)
            .trim()
            .to_string();
        bail!(
            "git status --short failed in {}: {stderr}",
            wt_path.display()
        );
    }
    let raw_status = String::from_utf8_lossy(&status_out.stdout);
    let (status_short, status_truncated) = truncate_utf8(raw_status.trim_end(), max_bytes);

    let head_diff = Command::new("git")
        .arg("-C")
        .arg(wt_path)
        .arg("diff")
        .arg("--no-ext-diff")
        .arg("--no-textconv")
        .arg("HEAD")
        .output()
        .with_context(|| format!("running git diff HEAD in {}", wt_path.display()))?;

    let diff_out = if head_diff.status.success() {
        head_diff
    } else {
        let plain_diff = Command::new("git")
            .arg("-C")
            .arg(wt_path)
            .arg("diff")
            .arg("--no-ext-diff")
            .arg("--no-textconv")
            .output()
            .with_context(|| format!("running git diff in {}", wt_path.display()))?;
        if !plain_diff.status.success() {
            let stderr = String::from_utf8_lossy(&plain_diff.stderr)
                .trim()
                .to_string();
            bail!("git diff failed in {}: {stderr}", wt_path.display());
        }
        plain_diff
    };

    let raw_diff = String::from_utf8_lossy(&diff_out.stdout);
    let (diff, diff_truncated) = truncate_utf8(&raw_diff, max_bytes);

    Ok(WorktreeDiff {
        status_short,
        diff,
        truncated: diff_truncated || status_truncated,
    })
}

fn truncate_utf8(s: &str, max_bytes: usize) -> (String, bool) {
    if s.len() <= max_bytes {
        return (s.to_string(), false);
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    (s[..end].to_string(), true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn run_git(dir: &Path, args: &[&str]) {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .expect("spawn git");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[test]
    fn test_dirty_worktree_refuses_removal_without_force() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let repo_root =
            std::env::temp_dir().join(format!("t0-orch-wt-{}-{unique}", std::process::id()));
        fs::create_dir_all(&repo_root).expect("create repo dir");

        run_git(&repo_root, &["init"]);
        run_git(&repo_root, &["config", "user.name", "t0-test"]);
        run_git(&repo_root, &["config", "user.email", "t0-test@local"]);
        fs::write(repo_root.join("README.md"), "init\n").expect("write readme");
        run_git(&repo_root, &["add", "README.md"]);
        run_git(&repo_root, &["commit", "-m", "initial commit"]);

        let (wt_path, branch) =
            create_worktree(&repo_root, "worker-alpha").expect("create worktree");
        assert_eq!(branch, "t0/worker-alpha");
        assert!(wt_path.exists());
        assert!(!is_worktree_dirty(&wt_path).expect("clean check"));

        // Introduce an uncommitted file inside the worktree.
        fs::write(wt_path.join("uncommitted.txt"), "wip\n").expect("write dirty file");
        assert!(is_worktree_dirty(&wt_path).expect("dirty check"));

        // Removal without force MUST fail and leave the worktree intact.
        assert!(remove_worktree(&repo_root, &wt_path, false).is_err());
        assert!(wt_path.exists());

        // Removal with force MUST succeed.
        remove_worktree(&repo_root, &wt_path, true).expect("forced remove");
        assert!(!wt_path.exists());

        let _ = fs::remove_dir_all(&repo_root);
    }

    #[test]
    fn test_list_diff_and_sweep_clean_preserves_dirty() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let repo_root =
            std::env::temp_dir().join(format!("t0-orch-wt-sweep-{}-{unique}", std::process::id()));
        fs::create_dir_all(&repo_root).expect("create repo dir");

        run_git(&repo_root, &["init"]);
        run_git(&repo_root, &["config", "user.name", "t0-test"]);
        run_git(&repo_root, &["config", "user.email", "t0-test@local"]);
        fs::write(repo_root.join("README.md"), "init\n").expect("write readme");
        run_git(&repo_root, &["add", "README.md"]);
        run_git(&repo_root, &["commit", "-m", "initial commit"]);

        // Empty when .t0-worktrees doesn't exist yet.
        assert!(list_worktrees(&repo_root).unwrap().is_empty());

        let (wt_clean, _) = create_worktree(&repo_root, "wt-clean").expect("create clean");
        let (wt_dirty, _) = create_worktree(&repo_root, "wt-dirty").expect("create dirty");
        let (wt_unlisted, _) = create_worktree(&repo_root, "wt-keep").expect("create keep");

        // Modify tracked file with multi-byte UTF-8 content to test diff + UTF-8 truncation.
        fs::write(wt_dirty.join("README.md"), "init\n🦀🦀🦀🦀\n").expect("modify tracked file");

        let listed = list_worktrees(&repo_root).expect("list worktrees");
        assert_eq!(listed.len(), 3);
        let clean_info = listed.iter().find(|w| w.name == "wt-clean").unwrap();
        assert_eq!(clean_info.branch.as_deref(), Some("t0/wt-clean"));
        assert!(!clean_info.dirty);
        let dirty_info = listed.iter().find(|w| w.name == "wt-dirty").unwrap();
        assert_eq!(dirty_info.branch.as_deref(), Some("t0/wt-dirty"));
        assert!(dirty_info.dirty);

        // diff_worktree full and UTF-8 safe truncated.
        let full_diff = diff_worktree(&wt_dirty, 64 * 1024).expect("full diff");
        assert!(full_diff.status_short.contains("README.md"));
        assert!(full_diff.diff.contains("🦀🦀🦀🦀"));
        assert!(!full_diff.truncated);

        // Pick a small max_bytes likely inside a multi-byte char sequence.
        let tiny_limit = full_diff.diff.find('🦀').unwrap() + 2;
        let trunc_diff = diff_worktree(&wt_dirty, tiny_limit).expect("truncated diff");
        assert!(trunc_diff.truncated);
        assert!(trunc_diff.diff.len() <= tiny_limit);
        assert!(std::str::from_utf8(trunc_diff.diff.as_bytes()).is_ok());

        // Reject invalid identifiers in sweep_clean_worktrees.
        assert!(sweep_clean_worktrees(&repo_root, &["../evil".to_string()]).is_err());

        // Sweep eligible = [wt-clean, wt-dirty]; wt-clean removed, wt-dirty and wt-keep preserved.
        let removed = sweep_clean_worktrees(
            &repo_root,
            &["wt-clean".to_string(), "wt-dirty".to_string()],
        )
        .expect("sweep clean");
        assert_eq!(removed, vec!["wt-clean".to_string()]);
        assert!(!wt_clean.exists());
        assert!(wt_dirty.exists());
        assert!(wt_unlisted.exists());

        let _ = remove_worktree(&repo_root, &wt_dirty, true);
        let _ = remove_worktree(&repo_root, &wt_unlisted, false);
        let _ = fs::remove_dir_all(&repo_root);
    }

    #[test]
    fn test_symlinks_are_skipped_and_rejected_in_worktrees() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root =
            std::env::temp_dir().join(format!("t0-orch-wt-sym-{}-{unique}", std::process::id()));
        let repo_root = root.join("repo");
        let outside_dir = root.join("outside");
        fs::create_dir_all(&repo_root).unwrap();
        fs::create_dir_all(&outside_dir).unwrap();
        fs::write(outside_dir.join("keep.txt"), "important\n").unwrap();

        run_git(&repo_root, &["init"]);
        run_git(&repo_root, &["config", "user.name", "t0-test"]);
        run_git(&repo_root, &["config", "user.email", "t0-test@local"]);
        fs::write(repo_root.join("README.md"), "init\n").unwrap();
        run_git(&repo_root, &["add", "README.md"]);
        run_git(&repo_root, &["commit", "-m", "initial commit"]);

        let wt_base = repo_root.join(WORKTREES_DIR);
        fs::create_dir_all(&wt_base).unwrap();
        let link_path = wt_base.join("sym-escape");

        #[cfg(windows)]
        let linked = Command::new("cmd")
            .args([
                "/C",
                "mklink",
                "/J",
                &link_path.to_string_lossy(),
                &outside_dir.to_string_lossy(),
            ])
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        #[cfg(not(windows))]
        let linked = std::os::unix::fs::symlink(&outside_dir, &link_path).is_ok();

        if linked {
            assert!(list_worktrees(&repo_root).unwrap().is_empty());
            let swept = sweep_clean_worktrees(&repo_root, &["sym-escape".to_string()]).unwrap();
            assert!(swept.is_empty());
            assert!(remove_worktree(&repo_root, &link_path, true).is_err());
            assert!(outside_dir.join("keep.txt").exists());
        }

        let _ = fs::remove_dir_all(&root);
    }
}
