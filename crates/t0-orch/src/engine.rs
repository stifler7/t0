use crate::validate::validate_safe_identifier;
use crate::worktree;
use anyhow::{Result, bail};
use rand::RngCore;
use rand::rngs::OsRng;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};
use t0_core::ProfileConfig;
use t0_store::{DecisionGateRecord, DispatchRecord, RunRecord, Store, TaskRecord};
use t0_terminal::{SplitDirection, TerminalBackend};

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
        let spawn_args = t0_terminal::launch::build_profile_spawn_args(&req.profile);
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

fn format_task_preamble(task: &TaskRecord, dispatch_id: &str) -> String {
    let spec = sanitize_single_line(&task.spec);
    let line = format!(
        "Task {} (run {}, dispatch {}): {}. Report questions via `t0 orch ask --run {} --task {} --question \"...\"` and settle when complete via `t0 orch done --task {} --dispatch {} --summary \"...\"`.",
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::path::Path;
    use std::sync::Mutex;
    use t0_terminal::{Capabilities, PaneInfo};

    struct MockTerminal {
        fail_spawn: bool,
        spawn_calls: Mutex<Vec<Vec<String>>>,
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
                can_kill: true,
            }
        }

        fn self_pane_id(&self) -> Option<String> {
            Some("1".to_string())
        }

        fn list_panes(&self) -> Result<Vec<PaneInfo>> {
            Ok(Vec::new())
        }

        fn get_text(
            &self,
            _pane_id: &str,
            _start_line: Option<i32>,
            _escapes: bool,
        ) -> Result<String> {
            Ok(String::new())
        }

        fn send_text(&self, _pane_id: &str, _text: &str) -> Result<()> {
            Ok(())
        }

        fn spawn_tab(&self, _cwd: &Path, args: &[String]) -> Result<Option<String>> {
            self.spawn_calls.lock().unwrap().push(args.to_vec());
            if self.fail_spawn {
                bail!("spawn failed");
            }
            Ok(Some("77".to_string()))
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
            Ok(Some("88".to_string()))
        }

        fn focus_pane(&self, _pane_id: &str) -> Result<()> {
            Ok(())
        }

        fn kill_pane(&self, _pane_id: &str) -> Result<()> {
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
        }
    }

    #[test]
    fn spawn_worker_injects_profile_env_and_releases_lease_on_failure() {
        let store = Store::open_in_memory().unwrap();
        let term = MockTerminal {
            fail_spawn: false,
            spawn_calls: Mutex::new(Vec::new()),
        };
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
            })
            .unwrap();
        assert_eq!(res.pane_id.as_deref(), Some("88"));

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
            joined.contains("CODEX_HOME="),
            "missing CODEX_HOME in {joined}"
        );

        // Failure path: lease must be released if spawn fails.
        engine
            .add_task("task2", "run1", "Task 2", "Do work", &[])
            .unwrap();
        let failing_term = MockTerminal {
            fail_spawn: true,
            spawn_calls: Mutex::new(Vec::new()),
        };
        let failing_engine = OrchEngine::new(&store, &failing_term);
        let err = failing_engine
            .spawn_worker(&SpawnWorkerRequest {
                task_id: "task2".into(),
                profile: codex_profile(),
                repo_root: PathBuf::from("."),
                use_worktree: false,
                lease_secs: 60,
                split_dir: None,
            })
            .unwrap_err();
        assert!(err.to_string().contains("spawn failed"));

        let task2 = store.get_task("task2").unwrap().unwrap();
        assert_eq!(task2.status, "ready");
        assert_eq!(task2.owner_dispatch_id, None);
    }
}
