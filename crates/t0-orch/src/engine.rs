use crate::validate::validate_safe_identifier;
use crate::worktree;
use anyhow::{Result, bail};
use rand::RngCore;
use rand::rngs::OsRng;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};
use t0_core::{AccessMode, ProfileConfig};
use t0_store::{
    DecisionGateRecord, DispatchRecord, NewTaskInput, ReviewCommentRecord, RunRecord, Store,
    TaskRecord,
};
use t0_terminal::launch::{LaunchOptions, build_profile_spawn_args_with_options};
use t0_terminal::{PaneKind, SplitDirection, TerminalBackend};

#[derive(Debug, Clone)]
pub struct SpawnWorkerRequest {
    pub task_id: String,
    pub profile: ProfileConfig,
    pub repo_root: PathBuf,
    pub use_worktree: bool,
    pub lease_secs: i64,
    pub split_dir: Option<SplitDirection>,
    pub access_mode: Option<AccessMode>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub parent_dispatch_id: Option<String>,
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
        self.add_task_extended(id, run_id, name, spec, deps, None, None, None, None)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn add_task_extended(
        &self,
        id: &str,
        run_id: &str,
        name: &str,
        spec: &str,
        deps: &[String],
        parent_task_id: Option<&str>,
        role: Option<&str>,
        verify_cmd: Option<&str>,
        spec_file: Option<&str>,
    ) -> Result<TaskRecord> {
        validate_safe_identifier(id)?;
        validate_safe_identifier(run_id)?;
        for dep in deps {
            validate_safe_identifier(dep)?;
        }
        if let Some(parent_id) = parent_task_id {
            validate_safe_identifier(parent_id)?;
        }
        self.store.create_task_extended(
            id,
            run_id,
            name,
            spec,
            deps,
            parent_task_id,
            role,
            verify_cmd,
            spec_file,
        )
    }

    /// Acquires the atomic SQLite single-owner lease, optionally prepares an isolated git worktree,
    /// spawns the unmodified agent CLI via `TerminalBackend`, records the dispatch, and sends a
    /// safe task preamble to the spawned pane.
    pub fn spawn_worker(&self, req: &SpawnWorkerRequest) -> Result<SpawnWorkerResult> {
        validate_safe_identifier(&req.task_id)?;
        if let Some(ref parent_dispatch_id) = req.parent_dispatch_id {
            validate_safe_identifier(parent_dispatch_id)?;
        }

        let caps = self.terminal.capabilities();
        if !caps.can_spawn || !caps.can_send {
            bail!(
                "terminal adapter '{}' does not support spawning and dispatching orchestration tasks",
                self.terminal.name()
            );
        }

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
                "task '{}' could not be leased (status '{}', active owner {:?}, or blocked by an open decision gate)",
                req.task_id,
                task.status,
                task.owner_dispatch_id
            );
        }

        // Prepare worktree if requested; release lease cleanly on setup failure.
        let (work_dir, worktree_path, branch) = if req.use_worktree {
            match worktree::create_worktree(&req.repo_root, &dispatch_id) {
                Ok((wt, br)) => {
                    let wt_str = wt.to_string_lossy().to_string();
                    (wt, Some(wt_str), Some(br))
                }
                Err(err) => {
                    let _ = self
                        .store
                        .release_task_lease_if_owner(&req.task_id, &dispatch_id);
                    return Err(err);
                }
            }
        } else {
            (req.repo_root.clone(), None, None)
        };

        let rollback_wt = |wt_opt: &Option<String>| {
            if let Some(wt_str) = wt_opt {
                let _ =
                    worktree::remove_worktree(&req.repo_root, std::path::Path::new(wt_str), false);
            }
        };

        // Spawn unmodified CLI via TerminalBackend (zero harness wrapper).
        let access_mode = req.access_mode.unwrap_or(req.profile.access_mode);
        let launch_opts = LaunchOptions {
            access_mode: Some(access_mode),
            model: req.model.clone(),
            effort: req.effort.clone(),
            ..Default::default()
        };
        let spawn_args = build_profile_spawn_args_with_options(&req.profile, &launch_opts);
        let spawn_result = match req.split_dir {
            Some(dir) => {
                let own = self.terminal.self_pane_id();
                self.terminal
                    .split_pane(own.as_deref(), dir, 50, &work_dir, &spawn_args)
            }
            None => self.terminal.spawn_tab(&work_dir, &spawn_args),
        };

        let pane_id = match spawn_result {
            Ok(Some(pid)) => pid,
            Ok(None) => {
                rollback_wt(&worktree_path);
                let _ = self
                    .store
                    .release_task_lease_if_owner(&req.task_id, &dispatch_id);
                bail!(
                    "terminal adapter '{}' did not return a pane ID for spawned worker",
                    self.terminal.name()
                );
            }
            Err(err) => {
                rollback_wt(&worktree_path);
                let _ = self
                    .store
                    .release_task_lease_if_owner(&req.task_id, &dispatch_id);
                return Err(err);
            }
        };

        let now = now_secs();
        let access_mode_str = Some(access_mode.as_str().to_string());
        if let Err(err) = self.store.record_dispatch(&DispatchRecord {
            id: dispatch_id.clone(),
            task_id: req.task_id.clone(),
            pane_id: Some(pane_id.clone()),
            profile: req.profile.name.clone(),
            worktree_path: worktree_path.clone(),
            branch: branch.clone(),
            status: "running".to_string(),
            started_at: now,
            finished_at: None,
            parent_dispatch_id: req.parent_dispatch_id.clone(),
            access_mode: access_mode_str.clone(),
        }) {
            rollback_wt(&worktree_path);
            let _ = self
                .store
                .release_task_lease_if_owner(&req.task_id, &dispatch_id);
            return Err(err);
        }

        let preamble = format_task_preamble(&task, &dispatch_id);
        if let Err(err) = self.terminal.send_text(&pane_id, &preamble) {
            let _ = self.store.record_dispatch(&DispatchRecord {
                id: dispatch_id.clone(),
                task_id: req.task_id.clone(),
                pane_id: Some(pane_id.clone()),
                profile: req.profile.name.clone(),
                worktree_path: worktree_path.clone(),
                branch: branch.clone(),
                status: "failed".to_string(),
                started_at: now,
                finished_at: Some(now_secs()),
                parent_dispatch_id: req.parent_dispatch_id.clone(),
                access_mode: access_mode_str,
            });
            rollback_wt(&worktree_path);
            let _ = self
                .store
                .release_task_lease_if_owner(&req.task_id, &dispatch_id);
            return Err(err);
        }

        Ok(SpawnWorkerResult {
            dispatch_id,
            task_id: req.task_id.clone(),
            pane_id: Some(pane_id),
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
        self.store
            .reply_to_ask_atomic(run_id, task_id, reply_to, body)
    }

    pub fn reply_and_wake(
        &self,
        run_id: &str,
        task_id: Option<&str>,
        reply_to: i64,
        body: &str,
        wake: bool,
    ) -> Result<(i64, bool)> {
        validate_safe_identifier(run_id)?;
        if let Some(tid) = task_id {
            validate_safe_identifier(tid)?;
        }
        let msg_id = self
            .store
            .reply_to_ask_atomic(run_id, task_id, reply_to, body)?;
        let mut woke = false;
        if wake && self.terminal.capabilities().can_send {
            let resolved_task_id = self
                .store
                .list_messages(run_id, false)?
                .into_iter()
                .find(|m| m.id == msg_id)
                .and_then(|m| m.task_id)
                .or_else(|| task_id.map(str::to_string));
            if let Some(tid) = resolved_task_id
                && let Some(pane_id) = self
                    .store
                    .list_dispatches(run_id)?
                    .into_iter()
                    .rev()
                    .find(|d| d.task_id == tid && d.status == "running" && d.pane_id.is_some())
                    .and_then(|d| d.pane_id)
            {
                let msg = format!(
                    "[t0 reply #{msg_id}] {}{}",
                    sanitize_single_line(body),
                    line_ending()
                );
                if self.terminal.send_text(&pane_id, &msg).is_ok() {
                    woke = true;
                }
            }
        }
        Ok((msg_id, woke))
    }

    pub fn deny_pane(&self, pane_id: &str, reason: Option<&str>) -> Result<()> {
        if !self.terminal.capabilities().can_send {
            bail!(
                "terminal adapter '{}' does not support sending input",
                self.terminal.name()
            );
        }
        let deny_line = format!("n{}", line_ending());
        self.terminal.send_text(pane_id, &deny_line)?;
        if let Some(r) = reason {
            let trimmed = r.trim();
            if !trimmed.is_empty() {
                let clean = sanitize_single_line(trimmed);
                if !clean.is_empty() {
                    let line = format!("Reason: {clean}{}", line_ending());
                    self.terminal.send_text(pane_id, &line)?;
                }
            }
        }
        Ok(())
    }

    pub fn worker_read(&self, dispatch_id: &str, lines: Option<i32>) -> Result<String> {
        validate_safe_identifier(dispatch_id)?;
        let Some(dispatch) = self.store.get_dispatch(dispatch_id)? else {
            bail!("dispatch '{dispatch_id}' not found");
        };
        let Some(pane_id) = dispatch.pane_id else {
            bail!("dispatch '{dispatch_id}' has no associated pane_id");
        };
        if !self.terminal.capabilities().can_read {
            bail!(
                "terminal adapter '{}' does not support reading pane output",
                self.terminal.name()
            );
        }
        self.terminal
            .get_text(&pane_id, lines.map(|n| -n.clamp(1, 5000)), false)
    }

    pub fn worker_stop(&self, dispatch_id: &str) -> Result<()> {
        validate_safe_identifier(dispatch_id)?;
        let Some(dispatch) = self.store.get_dispatch(dispatch_id)? else {
            bail!("dispatch '{dispatch_id}' not found");
        };
        if dispatch.status != "running" {
            bail!(
                "cannot stop dispatch '{dispatch_id}' with status '{}' (must be 'running')",
                dispatch.status
            );
        }
        if !self.terminal.capabilities().can_kill {
            bail!(
                "terminal adapter '{}' does not support killing worker panes",
                self.terminal.name()
            );
        }
        let Some(ref pane_id) = dispatch.pane_id else {
            bail!("dispatch '{dispatch_id}' has no associated pane_id to kill");
        };
        self.terminal.kill_pane(pane_id)?;
        self.store.update_dispatch_status(dispatch_id, "stopped")?;
        self.store
            .release_task_lease_if_owner(&dispatch.task_id, dispatch_id)?;
        Ok(())
    }

    pub fn worker_release(&self, dispatch_id: &str, repo_root: &Path, force: bool) -> Result<()> {
        validate_safe_identifier(dispatch_id)?;
        let Some(dispatch) = self.store.get_dispatch(dispatch_id)? else {
            bail!("dispatch '{dispatch_id}' not found");
        };
        if dispatch.status == "running" && !force {
            bail!("cannot release running worker; stop it first or pass force=true");
        }
        if let Some(ref wt_str) = dispatch.worktree_path {
            let wt_path = Path::new(wt_str);
            if wt_path.exists() {
                worktree::remove_worktree(repo_root, wt_path, force)?;
            }
        }
        self.store.update_dispatch_status(dispatch_id, "released")?;
        self.store
            .release_task_lease_if_owner(&dispatch.task_id, dispatch_id)?;
        Ok(())
    }

    pub fn lease_renew(&self, task_id: &str, dispatch_id: &str, lease_secs: i64) -> Result<bool> {
        validate_safe_identifier(task_id)?;
        validate_safe_identifier(dispatch_id)?;
        self.store
            .renew_task_lease(task_id, dispatch_id, lease_secs.max(1))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn fanout_ready(
        &self,
        run_id: &str,
        profile: &ProfileConfig,
        repo_root: &Path,
        use_worktree: bool,
        max_workers: usize,
        access_mode: Option<AccessMode>,
        model: Option<&str>,
        effort: Option<&str>,
        lease_secs: i64,
    ) -> Result<Vec<SpawnWorkerResult>> {
        validate_safe_identifier(run_id)?;
        let cap = max_workers.clamp(1, 8);
        let ready_tasks: Vec<TaskRecord> = self
            .store
            .list_tasks(run_id)?
            .into_iter()
            .filter(|t| t.status == "ready")
            .take(cap)
            .collect();

        let mut results = Vec::with_capacity(ready_tasks.len());
        for task in ready_tasks {
            let res = self.spawn_worker(&SpawnWorkerRequest {
                task_id: task.id,
                profile: profile.clone(),
                repo_root: repo_root.to_path_buf(),
                use_worktree,
                lease_secs,
                split_dir: None,
                access_mode,
                model: model.map(str::to_string),
                effort: effort.map(str::to_string),
                parent_dispatch_id: None,
            })?;
            results.push(res);
        }
        Ok(results)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn create_review_loop(
        &self,
        run_id: &str,
        base_name: &str,
        spec: &str,
        spec_file: Option<&str>,
        verify_cmd: Option<&str>,
        rounds: u32,
    ) -> Result<Vec<TaskRecord>> {
        validate_safe_identifier(run_id)?;
        validate_safe_identifier(base_name)?;
        if base_name.len() > 55 {
            bail!(
                "invalid review loop base_name '{base_name}': length {} exceeds maximum 55 characters",
                base_name.len()
            );
        }
        let Some(run) = self.store.get_run(run_id)? else {
            bail!("run '{run_id}' not found");
        };
        if run.status != "active" {
            bail!(
                "conflicting run state: run '{run_id}' is not active (status '{}')",
                run.status
            );
        }
        let rounds = rounds.clamp(1, 3);

        let mut inputs = Vec::with_capacity(1 + (rounds as usize) * 2);
        let build_id = format!("{base_name}-build");
        validate_safe_identifier(&build_id)?;
        inputs.push(NewTaskInput {
            id: build_id.clone(),
            run_id: run_id.to_string(),
            name: format!("{base_name} build"),
            spec: spec.to_string(),
            deps: Vec::new(),
            parent_task_id: None,
            role: Some("builder".to_string()),
            verify_cmd: verify_cmd.map(str::to_string),
            spec_file: spec_file.map(str::to_string),
        });

        let mut prev_id = build_id;
        for r in 1..=rounds {
            let review_id = format!("{base_name}-review-{r}");
            validate_safe_identifier(&review_id)?;
            inputs.push(NewTaskInput {
                id: review_id.clone(),
                run_id: run_id.to_string(),
                name: format!("{base_name} review {r}"),
                spec: format!("Review round {r} for {base_name}: {spec}"),
                deps: vec![prev_id.clone()],
                parent_task_id: Some(prev_id),
                role: Some("reviewer".to_string()),
                verify_cmd: None,
                spec_file: spec_file.map(str::to_string),
            });

            let fix_id = format!("{base_name}-fix-{r}");
            validate_safe_identifier(&fix_id)?;
            inputs.push(NewTaskInput {
                id: fix_id.clone(),
                run_id: run_id.to_string(),
                name: format!("{base_name} fix {r}"),
                spec: format!("Fix round {r} findings for {base_name}: {spec}"),
                deps: vec![review_id.clone()],
                parent_task_id: Some(review_id),
                role: Some("builder".to_string()),
                verify_cmd: verify_cmd.map(str::to_string),
                spec_file: spec_file.map(str::to_string),
            });

            prev_id = fix_id;
        }

        self.store.create_tasks_batch_atomic_checked(&inputs, true)
    }

    pub fn verify_task(&self, task_id: &str, work_dir: &Path) -> Result<(bool, String)> {
        validate_safe_identifier(task_id)?;
        let Some(task) = self.store.get_task(task_id)? else {
            bail!("task '{task_id}' not found");
        };
        let Some(cmd) = task
            .verify_cmd
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return Ok((true, "no verify_cmd configured".to_string()));
        };
        if cmd.contains('\0') {
            bail!("verify_cmd must not contain NUL bytes");
        }
        if !work_dir.exists() {
            bail!("work directory does not exist: {}", work_dir.display());
        }

        #[cfg(windows)]
        let out = match Command::new("pwsh")
            .args(["-NoProfile", "-Command", cmd])
            .current_dir(work_dir)
            .output()
        {
            Ok(output) => output,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Command::new("powershell")
                .args(["-NoProfile", "-Command", cmd])
                .current_dir(work_dir)
                .output()
                .map_err(|e| {
                    anyhow::anyhow!("running verify_cmd in {}: {e}", work_dir.display())
                })?,
            Err(err) => {
                bail!("running verify_cmd in {}: {err}", work_dir.display());
            }
        };

        #[cfg(not(windows))]
        let out = Command::new("sh")
            .args(["-lc", cmd])
            .current_dir(work_dir)
            .output()
            .map_err(|e| anyhow::anyhow!("running verify_cmd in {}: {e}", work_dir.display()))?;

        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        let combined = match (stdout.trim_end().is_empty(), stderr.trim_end().is_empty()) {
            (true, true) => String::new(),
            (false, true) => stdout.into_owned(),
            (true, false) => stderr.into_owned(),
            (false, false) => format!("{stdout}\n{stderr}"),
        };
        let output = truncate_utf8_owned(&combined, 64 * 1024);
        Ok((out.status.success(), output))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn comment_dispatch(
        &self,
        dispatch_id: &str,
        file_path: &str,
        line_num: Option<i64>,
        severity: &str,
        body: &str,
        send_to_pane: bool,
    ) -> Result<ReviewCommentRecord> {
        let (record, _) = self.comment_dispatch_with_delivery(
            dispatch_id,
            file_path,
            line_num,
            severity,
            body,
            send_to_pane,
        )?;
        Ok(record)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn comment_dispatch_with_delivery(
        &self,
        dispatch_id: &str,
        file_path: &str,
        line_num: Option<i64>,
        severity: &str,
        body: &str,
        send_to_pane: bool,
    ) -> Result<(ReviewCommentRecord, bool)> {
        validate_safe_identifier(dispatch_id)?;
        let file_trimmed = file_path.trim();
        if file_trimmed.is_empty() || file_trimmed.contains('\0') {
            bail!("file_path must be non-empty and valid");
        }
        let body_trimmed = body.trim();
        if body_trimmed.is_empty() {
            bail!("review comment body must not be empty");
        }
        let norm_sev = match severity.trim().to_ascii_lowercase().as_str() {
            "critical" => "critical",
            "major" => "major",
            "minor" => "minor",
            "note" => "note",
            _ => "note",
        };
        let Some(dispatch) = self.store.get_dispatch(dispatch_id)? else {
            bail!("dispatch '{dispatch_id}' not found");
        };
        let record = self.store.add_review_comment(
            dispatch_id,
            file_trimmed,
            line_num,
            norm_sev,
            body_trimmed,
        )?;
        let mut delivered = false;
        if send_to_pane
            && dispatch.status == "running"
            && self.terminal.capabilities().can_send
            && let Some(ref pane_id) = dispatch.pane_id
        {
            let target_is_agent = if self.terminal.capabilities().can_list {
                match self.terminal.list_panes() {
                    Ok(panes) => panes
                        .iter()
                        .any(|p| p.pane_id == *pane_id && matches!(p.kind, PaneKind::Agent(_))),
                    Err(_) => false,
                }
            } else {
                // Fail closed when the terminal backend cannot verify pane identity.
                false
            };
            if target_is_agent {
                let clean_file = sanitize_single_line(file_trimmed);
                let loc = match line_num {
                    Some(line) => format!("{clean_file}:{line}"),
                    None => clean_file,
                };
                let msg = format!(
                    "[t0 review {norm_sev} {loc}] {}{}",
                    sanitize_single_line(body_trimmed),
                    line_ending()
                );
                if self.terminal.send_text(pane_id, &msg).is_ok() {
                    delivered = true;
                }
            }
        }
        Ok((record, delivered))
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
    let mut bytes = [0u8; 8];
    OsRng.fill_bytes(&mut bytes);
    let mut rand_hex = String::with_capacity(16);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut rand_hex, "{b:02x}");
    }
    // Keep total length <= 64 chars so it always satisfies validate_safe_identifier.
    let suffix = format!("-{rand_hex}");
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

fn line_ending() -> &'static str {
    #[cfg(windows)]
    {
        "\r"
    }
    #[cfg(not(windows))]
    {
        "\n"
    }
}

fn truncate_utf8_owned(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_string()
}

fn format_task_preamble(task: &TaskRecord, dispatch_id: &str) -> String {
    let spec = sanitize_single_line(&task.spec);
    let line = format!(
        "Task {} (run {}, dispatch {}): {}. Report questions via `t0 orch ask --run {} --task {} --question \"...\"` and settle when complete via `t0 orch done --task {} --dispatch {} --summary \"...\"`.",
        task.id, task.run_id, dispatch_id, spec, task.run_id, task.id, task.id, dispatch_id
    );
    format!("{line}{}", line_ending())
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::path::Path;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use t0_terminal::{Capabilities, PaneInfo};

    struct MockTerminal {
        fail_spawn: bool,
        fail_kill: bool,
        can_kill: bool,
        next_pane: AtomicUsize,
        spawn_calls: Mutex<Vec<Vec<String>>>,
        sent_texts: Mutex<Vec<(String, String)>>,
        killed_panes: Mutex<Vec<String>>,
        panes: Mutex<Vec<PaneInfo>>,
    }

    impl MockTerminal {
        fn new(fail_spawn: bool) -> Self {
            Self {
                fail_spawn,
                fail_kill: false,
                can_kill: true,
                next_pane: AtomicUsize::new(77),
                spawn_calls: Mutex::new(Vec::new()),
                sent_texts: Mutex::new(Vec::new()),
                killed_panes: Mutex::new(Vec::new()),
                panes: Mutex::new(Vec::new()),
            }
        }

        fn register_pane(&self, pane_id: &str, kind: PaneKind) {
            self.panes.lock().unwrap().push(PaneInfo {
                pane_id: pane_id.to_string(),
                tab_id: "1".to_string(),
                window_id: "1".to_string(),
                title: "mock".to_string(),
                cwd: None,
                cols: 80,
                rows: 24,
                is_active: true,
                kind,
            });
        }
    }

    impl TerminalBackend for MockTerminal {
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
                can_kill: self.can_kill,
            }
        }

        fn self_pane_id(&self) -> Option<String> {
            Some("1".to_string())
        }

        fn list_panes(&self) -> Result<Vec<PaneInfo>> {
            Ok(self.panes.lock().unwrap().clone())
        }

        fn get_text(
            &self,
            pane_id: &str,
            start_line: Option<i32>,
            _escapes: bool,
        ) -> Result<String> {
            Ok(format!("pane={pane_id} start={start_line:?}"))
        }

        fn send_text(&self, pane_id: &str, text: &str) -> Result<()> {
            self.sent_texts
                .lock()
                .unwrap()
                .push((pane_id.to_string(), text.to_string()));
            Ok(())
        }

        fn spawn_tab(&self, _cwd: &Path, args: &[String]) -> Result<Option<String>> {
            self.spawn_calls.lock().unwrap().push(args.to_vec());
            if self.fail_spawn {
                bail!("spawn failed");
            }
            let pid = self.next_pane.fetch_add(1, Ordering::Relaxed).to_string();
            self.register_pane(&pid, PaneKind::Agent("codex".into()));
            Ok(Some(pid))
        }

        fn split_pane(
            &self,
            _target_pane: Option<&str>,
            _dir: SplitDirection,
            _percent: u8,
            _cwd: &Path,
            args: &[String],
        ) -> Result<Option<String>> {
            self.spawn_calls.lock().unwrap().push(args.to_vec());
            if self.fail_spawn {
                bail!("spawn failed");
            }
            self.register_pane("88", PaneKind::Agent("codex".into()));
            Ok(Some("88".to_string()))
        }

        fn focus_pane(&self, _pane_id: &str) -> Result<()> {
            Ok(())
        }

        fn kill_pane(&self, pane_id: &str) -> Result<()> {
            if self.fail_kill {
                bail!("kill_pane failed");
            }
            self.killed_panes.lock().unwrap().push(pane_id.to_string());
            Ok(())
        }
    }

    fn codex_profile() -> ProfileConfig {
        let mut env = BTreeMap::new();
        env.insert("CODEX_HOME".into(), "/tmp/codex-plus".into());
        ProfileConfig {
            key: "1".into(),
            group: "CODEX".into(),
            name: "codex-plus".into(),
            provider: "codex".into(),
            shell_command: "codex".into(),
            spawn_args: vec!["codex".into()],
            home: Some("/tmp/codex-plus".into()),
            env,
            access_mode: AccessMode::Supervised,
            billing_mode: t0_core::BillingMode::Auto,
            daily_token_budget: None,
        }
    }

    #[test]
    fn spawn_worker_injects_profile_env_and_releases_lease_on_failure() {
        let store = Store::open_in_memory().unwrap();
        let term = MockTerminal::new(false);
        let engine = OrchEngine::new(&store, &term);
        engine.create_run("run1", "Run 1", "Test").unwrap();
        engine
            .add_task("task1", "run1", "Task 1", "Do work", &[])
            .unwrap();

        let res = engine
            .spawn_worker(&SpawnWorkerRequest {
                task_id: "task1".into(),
                profile: codex_profile(),
                repo_root: PathBuf::from("."),
                use_worktree: false,
                lease_secs: 60,
                split_dir: Some(SplitDirection::Right),
                access_mode: Some(AccessMode::ReadOnly),
                model: Some("gpt-5".into()),
                effort: Some("high".into()),
                parent_dispatch_id: None,
            })
            .unwrap();
        assert_eq!(res.pane_id.as_deref(), Some("88"));

        let dispatch = store.get_dispatch(&res.dispatch_id).unwrap().unwrap();
        assert_eq!(dispatch.access_mode.as_deref(), Some("read_only"));
        assert_eq!(dispatch.parent_dispatch_id, None);

        let calls = term.spawn_calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        #[cfg(windows)]
        let joined = {
            assert_eq!(calls[0][3], "-EncodedCommand");
            assert!(calls[0].iter().all(|a| !a.contains(';')));
            let val = |b: u8| -> u8 {
                match b {
                    b'A'..=b'Z' => b - b'A',
                    b'a'..=b'z' => b - b'a' + 26,
                    b'0'..=b'9' => b - b'0' + 52,
                    b'+' => 62,
                    b'/' => 63,
                    _ => panic!("invalid base64 byte"),
                }
            };
            let mut bytes = Vec::new();
            for chunk in calls[0][4].as_bytes().chunks(4) {
                let a = val(chunk[0]);
                let b = val(chunk[1]);
                bytes.push((a << 2) | (b >> 4));
                if chunk[2] != b'=' {
                    let c = val(chunk[2]);
                    bytes.push((b << 4) | (c >> 2));
                    if chunk[3] != b'=' {
                        let d = val(chunk[3]);
                        bytes.push((c << 6) | d);
                    }
                }
            }
            let units: Vec<u16> = bytes
                .as_chunks::<2>()
                .0
                .iter()
                .map(|c| u16::from_le_bytes([c[0], c[1]]))
                .collect();
            String::from_utf16(&units).unwrap()
        };
        #[cfg(not(windows))]
        let joined = calls[0].join(" ");
        assert!(
            joined.contains("T0_PROFILE="),
            "missing T0_PROFILE in {joined}"
        );
        assert!(
            joined.contains("T0_ACCESS_MODE='read_only'"),
            "missing T0_ACCESS_MODE in {joined}"
        );
        assert!(
            joined.contains("CODEX_HOME="),
            "missing CODEX_HOME in {joined}"
        );
        assert!(
            joined.contains("--model") && joined.contains("gpt-5"),
            "missing model in {joined}"
        );

        // Failure path: lease must be released if spawn fails.
        engine
            .add_task("task2", "run1", "Task 2", "Do work", &[])
            .unwrap();
        let failing_term = MockTerminal::new(true);
        let failing_engine = OrchEngine::new(&store, &failing_term);
        let err = failing_engine
            .spawn_worker(&SpawnWorkerRequest {
                task_id: "task2".into(),
                profile: codex_profile(),
                repo_root: PathBuf::from("."),
                use_worktree: false,
                lease_secs: 60,
                split_dir: None,
                access_mode: None,
                model: None,
                effort: None,
                parent_dispatch_id: None,
            })
            .unwrap_err();
        assert!(err.to_string().contains("spawn failed"));

        let task2 = store.get_task("task2").unwrap().unwrap();
        assert_eq!(task2.status, "ready");
        assert_eq!(task2.owner_dispatch_id, None);
    }

    #[test]
    fn reply_and_wake_forwards_to_running_dispatch_pane() {
        let store = Store::open_in_memory().unwrap();
        let term = MockTerminal::new(false);
        let engine = OrchEngine::new(&store, &term);
        engine.create_run("run1", "Run 1", "Test").unwrap();
        engine
            .add_task("t1", "run1", "Task 1", "Do work", &[])
            .unwrap();
        let spawned = engine
            .spawn_worker(&SpawnWorkerRequest {
                task_id: "t1".into(),
                profile: codex_profile(),
                repo_root: PathBuf::from("."),
                use_worktree: false,
                lease_secs: 60,
                split_dir: None,
                access_mode: None,
                model: None,
                effort: None,
                parent_dispatch_id: None,
            })
            .unwrap();
        let ask_id = engine.ask("run1", Some("t1"), "Proceed?", None).unwrap();

        let (reply_id, woke) = engine
            .reply_and_wake("run1", None, ask_id, "yes\nplease\tdo", true)
            .unwrap();
        assert!(woke);

        let sent = term.sent_texts.lock().unwrap();
        let (pane, body) = sent.last().unwrap();
        assert_eq!(pane, spawned.pane_id.as_deref().unwrap());
        assert_eq!(
            body,
            &format!("[t0 reply #{reply_id}] yes please do{}", line_ending())
        );
    }

    #[test]
    fn worker_stop_kills_pane_marks_stopped_and_releases_lease() {
        let store = Store::open_in_memory().unwrap();
        let term = MockTerminal::new(false);
        let engine = OrchEngine::new(&store, &term);
        engine.create_run("run1", "Run 1", "Test").unwrap();
        engine
            .add_task("t1", "run1", "Task 1", "Do work", &[])
            .unwrap();
        let spawned = engine
            .spawn_worker(&SpawnWorkerRequest {
                task_id: "t1".into(),
                profile: codex_profile(),
                repo_root: PathBuf::from("."),
                use_worktree: false,
                lease_secs: 60,
                split_dir: None,
                access_mode: None,
                model: None,
                effort: None,
                parent_dispatch_id: None,
            })
            .unwrap();

        assert!(engine.lease_renew("t1", &spawned.dispatch_id, 120).unwrap());
        let read_out = engine.worker_read(&spawned.dispatch_id, Some(50)).unwrap();
        assert!(read_out.contains("start=Some(-50)"));

        // Running worker cannot be released without force=true.
        assert!(
            engine
                .worker_release(&spawned.dispatch_id, Path::new("."), false)
                .is_err()
        );

        // If kill_pane fails, worker_stop must fail closed without releasing the lease.
        let mut failing_kill_term = MockTerminal::new(false);
        failing_kill_term.fail_kill = true;
        let failing_kill_engine = OrchEngine::new(&store, &failing_kill_term);
        assert!(
            failing_kill_engine
                .worker_stop(&spawned.dispatch_id)
                .is_err()
        );
        assert_eq!(
            store
                .get_dispatch(&spawned.dispatch_id)
                .unwrap()
                .unwrap()
                .status,
            "running"
        );
        assert_eq!(
            store
                .get_task("t1")
                .unwrap()
                .unwrap()
                .owner_dispatch_id
                .as_deref(),
            Some(spawned.dispatch_id.as_str())
        );

        // If backend cannot kill, worker_stop must fail closed.
        let mut no_kill_term = MockTerminal::new(false);
        no_kill_term.can_kill = false;
        let no_kill_engine = OrchEngine::new(&store, &no_kill_term);
        assert!(no_kill_engine.worker_stop(&spawned.dispatch_id).is_err());

        engine.worker_stop(&spawned.dispatch_id).unwrap();

        let killed = term.killed_panes.lock().unwrap();
        assert_eq!(killed.as_slice(), &[spawned.pane_id.unwrap()]);
        let dispatch = store.get_dispatch(&spawned.dispatch_id).unwrap().unwrap();
        assert_eq!(dispatch.status, "stopped");
        assert!(dispatch.finished_at.is_some());
        let task = store.get_task("t1").unwrap().unwrap();
        assert_eq!(task.status, "ready");
        assert_eq!(task.owner_dispatch_id, None);

        // Stopping an already stopped dispatch must fail.
        assert!(engine.worker_stop(&spawned.dispatch_id).is_err());

        // Releasing a stopped dispatch succeeds without force.
        engine
            .worker_release(&spawned.dispatch_id, Path::new("."), false)
            .unwrap();
        assert_eq!(
            store
                .get_dispatch(&spawned.dispatch_id)
                .unwrap()
                .unwrap()
                .status,
            "released"
        );
    }

    #[test]
    fn fanout_ready_respects_max_workers_cap() {
        let store = Store::open_in_memory().unwrap();
        let term = MockTerminal::new(false);
        let engine = OrchEngine::new(&store, &term);
        engine.create_run("run1", "Run 1", "Test").unwrap();
        for i in 1..=5 {
            engine
                .add_task(&format!("t{i}"), "run1", &format!("Task {i}"), "Work", &[])
                .unwrap();
        }
        // Dependent task must remain pending and not be fanned out.
        engine
            .add_task("t6", "run1", "Task 6", "Blocked", &[String::from("t1")])
            .unwrap();

        let spawned = engine
            .fanout_ready(
                "run1",
                &codex_profile(),
                Path::new("."),
                false,
                2,
                Some(AccessMode::FullAccess),
                None,
                None,
                60,
            )
            .unwrap();
        assert_eq!(spawned.len(), 2);

        let dispatches = store.list_dispatches("run1").unwrap();
        assert_eq!(dispatches.len(), 2);
        assert!(
            dispatches
                .iter()
                .all(|d| d.access_mode.as_deref() == Some("full_access"))
        );
        assert_eq!(store.get_task("t6").unwrap().unwrap().status, "pending");
    }

    #[test]
    fn create_review_loop_builds_dag_deps_and_parent_lineage_across_two_rounds() {
        let store = Store::open_in_memory().unwrap();
        let term = MockTerminal::new(false);
        let engine = OrchEngine::new(&store, &term);
        engine.create_run("run1", "Run 1", "Test").unwrap();

        let tasks = engine
            .create_review_loop(
                "run1",
                "auth",
                "Implement auth",
                Some("SPEC.md"),
                Some("cargo test"),
                2,
            )
            .unwrap();

        assert_eq!(tasks.len(), 5);
        assert_eq!(tasks[0].id, "auth-build");
        assert_eq!(tasks[0].role.as_deref(), Some("builder"));
        assert!(tasks[0].deps.is_empty());
        assert_eq!(tasks[0].parent_task_id, None);
        assert_eq!(tasks[0].status, "ready");
        assert_eq!(tasks[0].verify_cmd.as_deref(), Some("cargo test"));
        assert_eq!(tasks[0].spec_file.as_deref(), Some("SPEC.md"));

        assert_eq!(tasks[1].id, "auth-review-1");
        assert_eq!(tasks[1].role.as_deref(), Some("reviewer"));
        assert_eq!(tasks[1].deps, vec!["auth-build"]);
        assert_eq!(tasks[1].parent_task_id.as_deref(), Some("auth-build"));
        assert_eq!(tasks[1].status, "pending");

        assert_eq!(tasks[2].id, "auth-fix-1");
        assert_eq!(tasks[2].role.as_deref(), Some("builder"));
        assert_eq!(tasks[2].deps, vec!["auth-review-1"]);
        assert_eq!(tasks[2].parent_task_id.as_deref(), Some("auth-review-1"));
        assert_eq!(tasks[2].verify_cmd.as_deref(), Some("cargo test"));

        assert_eq!(tasks[3].id, "auth-review-2");
        assert_eq!(tasks[3].role.as_deref(), Some("reviewer"));
        assert_eq!(tasks[3].deps, vec!["auth-fix-1"]);
        assert_eq!(tasks[3].parent_task_id.as_deref(), Some("auth-fix-1"));

        assert_eq!(tasks[4].id, "auth-fix-2");
        assert_eq!(tasks[4].role.as_deref(), Some("builder"));
        assert_eq!(tasks[4].deps, vec!["auth-review-2"]);
        assert_eq!(tasks[4].parent_task_id.as_deref(), Some("auth-review-2"));
        assert_eq!(tasks[4].verify_cmd.as_deref(), Some("cargo test"));
    }

    #[test]
    fn comment_dispatch_stores_normalized_comment_and_forwards_to_pane() {
        let store = Store::open_in_memory().unwrap();
        let term = MockTerminal::new(false);
        let engine = OrchEngine::new(&store, &term);
        engine.create_run("run1", "Run 1", "Test").unwrap();
        engine
            .add_task("t1", "run1", "Task 1", "Do work", &[])
            .unwrap();
        let spawned = engine
            .spawn_worker(&SpawnWorkerRequest {
                task_id: "t1".into(),
                profile: codex_profile(),
                repo_root: PathBuf::from("."),
                use_worktree: false,
                lease_secs: 60,
                split_dir: None,
                access_mode: None,
                model: None,
                effort: None,
                parent_dispatch_id: None,
            })
            .unwrap();

        let (rec, delivered) = engine
            .comment_dispatch_with_delivery(
                &spawned.dispatch_id,
                "src/lib.rs",
                Some(42),
                "MAJOR",
                "check\nerror handling",
                true,
            )
            .unwrap();
        assert!(delivered);
        assert_eq!(rec.severity, "major");
        assert_eq!(rec.line_num, Some(42));
        assert_eq!(rec.file_path, "src/lib.rs");

        let stored = store.list_review_comments(&spawned.dispatch_id).unwrap();
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].id, rec.id);

        let sent_count_before = term.sent_texts.lock().unwrap().len();
        {
            let sent = term.sent_texts.lock().unwrap();
            let (pane, body) = sent.last().unwrap();
            assert_eq!(pane, spawned.pane_id.as_deref().unwrap());
            assert_eq!(
                body,
                &format!(
                    "[t0 review major src/lib.rs:42] check error handling{}",
                    line_ending()
                )
            );
        }

        // Stopped dispatch must record comment in DB without sending to pane.
        engine.worker_stop(&spawned.dispatch_id).unwrap();
        let (_rec2, delivered2) = engine
            .comment_dispatch_with_delivery(
                &spawned.dispatch_id,
                "src/lib.rs",
                None,
                "minor",
                "echo pwned",
                true,
            )
            .unwrap();
        assert!(!delivered2);
        assert_eq!(term.sent_texts.lock().unwrap().len(), sent_count_before);
    }

    #[test]
    fn create_review_loop_rejects_overlong_base_name_and_is_atomic() {
        let store = Store::open_in_memory().unwrap();
        let term = MockTerminal::new(false);
        let engine = OrchEngine::new(&store, &term);
        engine.create_run("run1", "Run 1", "Test").unwrap();

        // 56 chars > 55 char max (since "-review-1" is 9 chars and max ID is 64).
        let overlong = "a".repeat(56);
        let err = engine
            .create_review_loop("run1", &overlong, "Spec", None, None, 1)
            .unwrap_err();
        assert!(err.to_string().contains("55"));
        assert!(store.list_tasks("run1").unwrap().is_empty());

        // Missing run must fail cleanly.
        let missing_err = engine
            .create_review_loop("missing-run", "auth", "Spec", None, None, 1)
            .unwrap_err();
        assert!(missing_err.to_string().contains("not found"));

        // Pre-existing conflicting task ID ("dup-review-1") must roll back the entire DAG,
        // including "dup-build".
        engine
            .add_task("dup-review-1", "run1", "Existing", "Pre-existing", &[])
            .unwrap();
        let conflict_err = engine
            .create_review_loop("run1", "dup", "Spec", None, None, 1)
            .unwrap_err();
        assert!(
            conflict_err
                .to_string()
                .to_ascii_lowercase()
                .contains("unique constraint")
                || conflict_err.to_string().contains("creating task"),
            "unexpected conflict error: {conflict_err}"
        );
        let tasks_after = store.list_tasks("run1").unwrap();
        assert_eq!(tasks_after.len(), 1);
        assert_eq!(tasks_after[0].id, "dup-review-1");
        assert!(store.get_task("dup-build").unwrap().is_none());
    }

    #[test]
    fn comment_dispatch_refuses_delivery_to_idle_shell_but_saves_comment() {
        let store = Store::open_in_memory().unwrap();
        let term = MockTerminal::new(false);
        let engine = OrchEngine::new(&store, &term);
        engine.create_run("run1", "Run 1", "Test").unwrap();
        engine
            .add_task("t1", "run1", "Task 1", "Do work", &[])
            .unwrap();
        let spawned = engine
            .spawn_worker(&SpawnWorkerRequest {
                task_id: "t1".into(),
                profile: codex_profile(),
                repo_root: PathBuf::from("."),
                use_worktree: false,
                lease_secs: 60,
                split_dir: None,
                access_mode: None,
                model: None,
                effort: None,
                parent_dispatch_id: None,
            })
            .unwrap();
        let pane_id = spawned.pane_id.clone().unwrap();
        let sent_before = term.sent_texts.lock().unwrap().len();

        for bad_kind in [PaneKind::IdleShell, PaneKind::BusyShell, PaneKind::Sidebar] {
            {
                let mut panes = term.panes.lock().unwrap();
                panes.clear();
                panes.push(PaneInfo {
                    pane_id: pane_id.clone(),
                    tab_id: "1".into(),
                    window_id: "1".into(),
                    title: "shell".into(),
                    cwd: None,
                    cols: 80,
                    rows: 24,
                    is_active: true,
                    kind: bad_kind.clone(),
                });
            }
            let (rec, delivered) = engine
                .comment_dispatch_with_delivery(
                    &spawned.dispatch_id,
                    "src/main.rs",
                    Some(10),
                    "minor",
                    &format!("do not inject into {bad_kind:?}"),
                    true,
                )
                .unwrap();
            assert!(!delivered, "must refuse delivery for {bad_kind:?}");
            assert_eq!(rec.file_path, "src/main.rs");
            assert_eq!(term.sent_texts.lock().unwrap().len(), sent_before);
        }

        // Missing pane must also refuse delivery while saving the comment.
        term.panes.lock().unwrap().clear();
        let (_rec_missing, delivered_missing) = engine
            .comment_dispatch_with_delivery(
                &spawned.dispatch_id,
                "src/main.rs",
                None,
                "note",
                "pane disappeared",
                true,
            )
            .unwrap();
        assert!(!delivered_missing);
        assert_eq!(term.sent_texts.lock().unwrap().len(), sent_before);

        let saved = store.list_review_comments(&spawned.dispatch_id).unwrap();
        assert_eq!(saved.len(), 4);
    }

    #[test]
    fn comment_dispatch_fails_closed_when_backend_cannot_list_panes() {
        struct UnlistableTerminal {
            sent: Mutex<Vec<(String, String)>>,
        }
        impl TerminalBackend for UnlistableTerminal {
            fn name(&self) -> &'static str {
                "unlistable"
            }
            fn capabilities(&self) -> Capabilities {
                Capabilities {
                    can_list: false,
                    can_spawn: true,
                    can_read: false,
                    can_send: true,
                    can_focus: false,
                    can_kill: false,
                }
            }
            fn self_pane_id(&self) -> Option<String> {
                None
            }
            fn list_panes(&self) -> Result<Vec<PaneInfo>> {
                bail!("list not supported")
            }
            fn get_text(&self, _: &str, _: Option<i32>, _: bool) -> Result<String> {
                bail!("read not supported")
            }
            fn send_text(&self, pane_id: &str, text: &str) -> Result<()> {
                self.sent
                    .lock()
                    .unwrap()
                    .push((pane_id.to_string(), text.to_string()));
                Ok(())
            }
            fn spawn_tab(&self, _: &Path, _: &[String]) -> Result<Option<String>> {
                Ok(Some("77".to_string()))
            }
            fn split_pane(
                &self,
                _: Option<&str>,
                _: SplitDirection,
                _: u8,
                _: &Path,
                _: &[String],
            ) -> Result<Option<String>> {
                Ok(Some("77".to_string()))
            }
            fn focus_pane(&self, _: &str) -> Result<()> {
                Ok(())
            }
            fn kill_pane(&self, _: &str) -> Result<()> {
                Ok(())
            }
        }

        let store = Store::open_in_memory().unwrap();
        let term = UnlistableTerminal {
            sent: Mutex::new(Vec::new()),
        };
        let engine = OrchEngine::new(&store, &term);
        engine.create_run("run1", "Run 1", "Test").unwrap();
        engine
            .add_task("t1", "run1", "Task 1", "Do work", &[])
            .unwrap();
        let spawned = engine
            .spawn_worker(&SpawnWorkerRequest {
                task_id: "t1".into(),
                profile: codex_profile(),
                repo_root: PathBuf::from("."),
                use_worktree: false,
                lease_secs: 60,
                split_dir: None,
                access_mode: None,
                model: None,
                effort: None,
                parent_dispatch_id: None,
            })
            .unwrap();

        let sent_before = term.sent.lock().unwrap().len();

        let (rec, delivered) = engine
            .comment_dispatch_with_delivery(
                &spawned.dispatch_id,
                "src/lib.rs",
                Some(12),
                "critical",
                "do not inject blind",
                true,
            )
            .unwrap();
        assert!(!delivered, "must fail closed when !caps.can_list");
        assert_eq!(term.sent.lock().unwrap().len(), sent_before);
        let comments = store.list_review_comments(&spawned.dispatch_id).unwrap();
        assert_eq!(comments.len(), 1);
        assert_eq!(comments[0].id, rec.id);
    }

    #[test]
    fn create_review_loop_rejects_inactive_run_atomically() {
        let store = Store::open_in_memory().unwrap();
        let term = MockTerminal::new(false);
        let engine = OrchEngine::new(&store, &term);
        engine.create_run("run1", "Run 1", "Test").unwrap();
        assert!(store.update_run_status("run1", "completed").unwrap());

        let err = engine
            .create_review_loop("run1", "auth", "Spec", None, None, 1)
            .unwrap_err();
        assert!(err.to_string().contains("conflicting run state"));
        assert!(store.list_tasks("run1").unwrap().is_empty());
    }
}
