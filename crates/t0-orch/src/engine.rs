use crate::validate::validate_safe_identifier;
use crate::worktree;
use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};
use t0_core::ProfileConfig;
use t0_store::{DecisionGateRecord, DispatchRecord, RunRecord, Store, TaskRecord};
use t0_terminal::{SplitDirection, TerminalBackend};

static DISPATCH_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone)]
pub struct SpawnWorkerRequest {
    pub task_id: String,
    pub profile: ProfileConfig,
    pub repo_root: PathBuf,
    pub use_worktree: bool,
    pub lease_secs: i64,
    pub split_dir: Option<SplitDirection>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpawnWorkerResult {
    pub dispatch_id: String,
    pub task_id: String,
    pub pane_id: Option<String>,
    pub worktree_path: Option<String>,
    pub branch: Option<String>,
}

/// Zero-harness multi-agent orchestration engine backed by `t0-store` and `t0-terminal`.
pub struct OrchEngine<'a> {
    store: &'a Store,
    terminal: &'a dyn TerminalBackend,
}

impl<'a> OrchEngine<'a> {
    pub fn new(store: &'a Store, terminal: &'a dyn TerminalBackend) -> Self {
        Self { store, terminal }
    }

    pub fn create_run(&self, id: &str, name: &str, objective: &str) -> Result<RunRecord> {
        validate_safe_identifier(id)?;
        self.store.create_run(id, name, objective)
    }

    pub fn add_task(
        &self,
        id: &str,
        run_id: &str,
        name: &str,
        spec: &str,
        deps: &[String],
    ) -> Result<TaskRecord> {
        validate_safe_identifier(id)?;
        validate_safe_identifier(run_id)?;
        for dep in deps {
            validate_safe_identifier(dep)?;
        }
        self.store.create_task(id, run_id, name, spec, deps)
    }

    /// Acquires the atomic SQLite single-owner lease, optionally prepares an isolated git worktree,
    /// spawns the unmodified agent CLI via `TerminalBackend`, records the dispatch, and sends a
    /// safe task preamble to the spawned pane.
    pub fn spawn_worker(&self, req: &SpawnWorkerRequest) -> Result<SpawnWorkerResult> {
        validate_safe_identifier(&req.task_id)?;

        let Some(task) = self.store.get_task(&req.task_id)? else {
            bail!("task '{}' not found", req.task_id);
        };

        let dispatch_id = generate_dispatch_id(&req.task_id);
        validate_safe_identifier(&dispatch_id)?;

        let lease_secs = req.lease_secs.max(1);
        let acquired = self
            .store
            .claim_task_lease(&req.task_id, &dispatch_id, lease_secs)?;
        if !acquired {
            bail!(
                "task '{}' could not be leased (status '{}', active owner {:?})",
                req.task_id,
                task.status,
                task.owner_dispatch_id
            );
        }

        // Prepare worktree if requested; expire lease cleanly on setup failure.
        let (work_dir, worktree_path, branch) = if req.use_worktree {
            match worktree::create_worktree(&req.repo_root, &dispatch_id) {
                Ok((wt, br)) => {
                    let wt_str = wt.to_string_lossy().to_string();
                    (wt, Some(wt_str), Some(br))
                }
                Err(err) => {
                    let _ = self.store.claim_task_lease(&req.task_id, &dispatch_id, -1);
                    return Err(err);
                }
            }
        } else {
            (req.repo_root.clone(), None, None)
        };

        // Spawn unmodified CLI via TerminalBackend (zero harness wrapper).
        let spawn_result = match req.split_dir {
            Some(dir) => {
                let own = self.terminal.self_pane_id();
                self.terminal.split_pane(
                    own.as_deref(),
                    dir,
                    50,
                    &work_dir,
                    &req.profile.spawn_args,
                )
            }
            None => self.terminal.spawn_tab(&work_dir, &req.profile.spawn_args),
        };

        let pane_id = match spawn_result {
            Ok(pid) => pid,
            Err(err) => {
                let _ = self.store.claim_task_lease(&req.task_id, &dispatch_id, -1);
                return Err(err);
            }
        };

        let now = now_secs();
        self.store.record_dispatch(&DispatchRecord {
            id: dispatch_id.clone(),
            task_id: req.task_id.clone(),
            pane_id: pane_id.clone(),
            profile: req.profile.name.clone(),
            worktree_path: worktree_path.clone(),
            branch: branch.clone(),
            status: "running".to_string(),
            started_at: now,
            finished_at: None,
        })?;

        if let Some(ref pid) = pane_id
            && self.terminal.capabilities().can_send
        {
            let preamble = format_task_preamble(&task, &dispatch_id);
            let _ = self.terminal.send_text(pid, &preamble);
        }

        Ok(SpawnWorkerResult {
            dispatch_id,
            task_id: req.task_id.clone(),
            pane_id,
            worktree_path,
            branch,
        })
    }

    pub fn ask(
        &self,
        run_id: &str,
        task_id: Option<&str>,
        question: &str,
        options: Option<&[String]>,
    ) -> Result<i64> {
        validate_safe_identifier(run_id)?;
        if let Some(tid) = task_id {
            validate_safe_identifier(tid)?;
        }
        self.store
            .post_message(run_id, task_id, "ask", question, options, None)
    }

    pub fn reply(
        &self,
        run_id: &str,
        task_id: Option<&str>,
        reply_to: i64,
        body: &str,
    ) -> Result<i64> {
        validate_safe_identifier(run_id)?;
        if let Some(tid) = task_id {
            validate_safe_identifier(tid)?;
        }
        let id = self
            .store
            .post_message(run_id, task_id, "reply", body, None, Some(reply_to))?;
        let _ = self.store.mark_message_consumed(reply_to)?;
        Ok(id)
    }

    pub fn done(
        &self,
        task_id: &str,
        dispatch_id: &str,
        outcome_ok: bool,
        summary: &str,
    ) -> Result<Vec<String>> {
        validate_safe_identifier(task_id)?;
        validate_safe_identifier(dispatch_id)?;
        self.store
            .settle_task_done(task_id, dispatch_id, outcome_ok, summary)
    }

    pub fn gate_create(
        &self,
        id: &str,
        run_id: &str,
        task_id: Option<&str>,
        question: &str,
        options: &[String],
    ) -> Result<DecisionGateRecord> {
        validate_safe_identifier(id)?;
        validate_safe_identifier(run_id)?;
        if let Some(tid) = task_id {
            validate_safe_identifier(tid)?;
        }
        self.store
            .create_gate(id, run_id, task_id, question, options)
    }

    pub fn gate_resolve(&self, id: &str, resolution: &str) -> Result<DecisionGateRecord> {
        validate_safe_identifier(id)?;
        self.store.resolve_gate(id, resolution)
    }
}

fn generate_dispatch_id(task_id: &str) -> String {
    let seq = DISPATCH_SEQ.fetch_add(1, Ordering::Relaxed);
    let ts = now_secs().max(0);
    // Keep total length <= 64 chars so it always satisfies validate_safe_identifier.
    let suffix = format!("-{ts:x}-{seq}");
    let max_prefix = 64usize.saturating_sub(suffix.len() + 2);
    let prefix: String = task_id.chars().take(max_prefix).collect();
    format!("d-{prefix}{suffix}")
}

fn sanitize_single_line(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn format_task_preamble(task: &TaskRecord, dispatch_id: &str) -> String {
    let spec = sanitize_single_line(&task.spec);
    let line = format!(
        "Task {} (run {}, dispatch {}): {}. Report questions via `t0 orch ask --run {} --task {} \"...\"` and settle when complete via `t0 orch done --task {} --dispatch {} --summary \"...\"`.",
        task.id, task.run_id, dispatch_id, spec, task.run_id, task.id, task.id, dispatch_id
    );
    #[cfg(windows)]
    {
        format!("{line}\r")
    }
    #[cfg(not(windows))]
    {
        format!("{line}\n")
    }
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}
