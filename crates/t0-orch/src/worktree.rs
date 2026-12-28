use crate::validate::validate_safe_identifier;
use anyhow::{Context, Result, bail};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

const WORKTREES_DIR: &str = ".t0-worktrees";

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
    if !wt_path.exists() {
        bail!("worktree path does not exist: {}", wt_path.display());
    }

    let wt_root = repo_root.join(".t0-worktrees");
    if wt_root.exists() {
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
}
