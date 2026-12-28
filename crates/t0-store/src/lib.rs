use anyhow::{Context, Result, anyhow, bail};
use chrono::{Duration, Utc};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::Path;
use std::sync::{Mutex, MutexGuard};

const SCHEMA_SQL: &str = r#"
PRAGMA journal_mode=WAL;
PRAGMA foreign_keys=ON;
PRAGMA busy_timeout=5000;

CREATE TABLE IF NOT EXISTS pane_states (
    pane_id TEXT PRIMARY KEY,
    profile TEXT,
    provider TEXT,
    cwd TEXT,
    state TEXT NOT NULL,
    reason TEXT,
    session_file TEXT,
    updated_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS hook_events (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    pane_id TEXT,
    profile TEXT,
    provider TEXT,
    event_type TEXT,
    payload_json TEXT,
    created_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS usage_checkpoints (
    file_path TEXT PRIMARY KEY,
    profile TEXT NOT NULL,
    provider TEXT NOT NULL,
    byte_offset INTEGER NOT NULL,
    mtime_secs INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS usage_daily (
    day TEXT NOT NULL,
    profile TEXT NOT NULL,
    provider TEXT NOT NULL,
    input_tokens INTEGER NOT NULL DEFAULT 0,
    output_tokens INTEGER NOT NULL DEFAULT 0,
    cache_read_tokens INTEGER NOT NULL DEFAULT 0,
    cache_write_tokens INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY(day, profile, provider)
);

CREATE TABLE IF NOT EXISTS quota_readings (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    profile TEXT NOT NULL,
    provider TEXT NOT NULL,
    window_name TEXT NOT NULL,
    used_percent REAL NOT NULL,
    reset_at TEXT,
    source TEXT NOT NULL,
    recorded_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS runs (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    objective TEXT NOT NULL,
    status TEXT NOT NULL,
    created_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS tasks (
    id TEXT PRIMARY KEY,
    run_id TEXT NOT NULL REFERENCES runs(id),
    name TEXT NOT NULL,
    spec TEXT NOT NULL,
    deps_json TEXT NOT NULL,
    status TEXT NOT NULL,
    owner_dispatch_id TEXT,
    lease_expires_at INTEGER,
    summary TEXT,
    updated_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS dispatches (
    id TEXT PRIMARY KEY,
    task_id TEXT NOT NULL REFERENCES tasks(id),
    pane_id TEXT,
    profile TEXT NOT NULL,
    worktree_path TEXT,
    branch TEXT,
    status TEXT NOT NULL,
    started_at INTEGER NOT NULL,
    finished_at INTEGER
);

CREATE TABLE IF NOT EXISTS messages (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    run_id TEXT NOT NULL,
    task_id TEXT,
    kind TEXT NOT NULL,
    body TEXT NOT NULL,
    options_json TEXT,
    reply_to INTEGER,
    consumed INTEGER NOT NULL DEFAULT 0,
    created_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS decision_gates (
    id TEXT PRIMARY KEY,
    run_id TEXT NOT NULL,
    task_id TEXT,
    question TEXT NOT NULL,
    options_json TEXT NOT NULL,
    resolution TEXT,
    resolved_at INTEGER,
    created_at INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_hook_events_created ON hook_events(created_at);
CREATE INDEX IF NOT EXISTS idx_quota_lookup ON quota_readings(profile, provider, window_name, id);
CREATE INDEX IF NOT EXISTS idx_tasks_run_status ON tasks(run_id, status);
CREATE INDEX IF NOT EXISTS idx_dispatches_task ON dispatches(task_id);
CREATE INDEX IF NOT EXISTS idx_messages_run_consumed ON messages(run_id, consumed, id);
CREATE INDEX IF NOT EXISTS idx_gates_run ON decision_gates(run_id, created_at);
"#;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneStateRecord {
    pub pane_id: String,
    pub profile: Option<String>,
    pub provider: Option<String>,
    pub cwd: Option<String>,
    pub state: String,
    pub reason: Option<String>,
    pub session_file: Option<String>,
    pub updated_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HookEventRecord {
    pub id: i64,
    pub pane_id: Option<String>,
    pub profile: Option<String>,
    pub provider: Option<String>,
    pub event_type: Option<String>,
    pub payload_json: Option<String>,
    pub created_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageCheckpoint {
    pub file_path: String,
    pub profile: String,
    pub provider: String,
    pub byte_offset: i64,
    pub mtime_secs: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageDailyRecord {
    pub day: String,
    pub profile: String,
    pub provider: String,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_read_tokens: i64,
    pub cache_write_tokens: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QuotaReading {
    pub id: i64,
    pub profile: String,
    pub provider: String,
    pub window_name: String,
    pub used_percent: f64,
    pub reset_at: Option<String>,
    pub source: String,
    pub recorded_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunRecord {
    pub id: String,
    pub name: String,
    pub objective: String,
    pub status: String,
    pub created_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskRecord {
    pub id: String,
    pub run_id: String,
    pub name: String,
    pub spec: String,
    pub deps: Vec<String>,
    pub status: String,
    pub owner_dispatch_id: Option<String>,
    pub lease_expires_at: Option<i64>,
    pub summary: Option<String>,
    pub updated_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DispatchRecord {
    pub id: String,
    pub task_id: String,
    pub pane_id: Option<String>,
    pub profile: String,
    pub worktree_path: Option<String>,
    pub branch: Option<String>,
    pub status: String,
    pub started_at: i64,
    pub finished_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageRecord {
    pub id: i64,
    pub run_id: String,
    pub task_id: Option<String>,
    pub kind: String,
    pub body: String,
    pub options: Option<Vec<String>>,
    pub reply_to: Option<i64>,
    pub consumed: bool,
    pub created_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DecisionGateRecord {
    pub id: String,
    pub run_id: String,
    pub task_id: Option<String>,
    pub question: String,
    pub options: Vec<String>,
    pub resolution: Option<String>,
    pub resolved_at: Option<i64>,
    pub created_at: i64,
}

pub struct Store {
    conn: Mutex<Connection>,
}

impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating sqlite directory {}", parent.display()))?;
        }
        let conn = Connection::open(path)
            .with_context(|| format!("opening sqlite database {}", path.display()))?;
        Self::init(conn)
    }

    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory().context("opening in-memory sqlite database")?;
        Self::init(conn)
    }

    fn init(conn: Connection) -> Result<Self> {
        conn.execute_batch(SCHEMA_SQL)
            .context("initializing t0 sqlite schema and PRAGMAs")?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    fn lock(&self) -> Result<MutexGuard<'_, Connection>> {
        self.conn
            .lock()
            .map_err(|_| anyhow!("t0-store sqlite mutex poisoned"))
    }

    // ---------------------------------------------------------------------
    // Pane states & Hook events
    // ---------------------------------------------------------------------

    #[allow(clippy::too_many_arguments)]
    pub fn upsert_pane_state(
        &self,
        pane_id: &str,
        profile: Option<&str>,
        provider: Option<&str>,
        cwd: Option<&str>,
        state: &str,
        reason: Option<&str>,
        session_file: Option<&str>,
    ) -> Result<()> {
        let now = now_secs();
        let conn = self.lock()?;
        conn.execute(
            "INSERT INTO pane_states (pane_id, profile, provider, cwd, state, reason, session_file, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(pane_id) DO UPDATE SET
                profile = COALESCE(excluded.profile, pane_states.profile),
                provider = COALESCE(excluded.provider, pane_states.provider),
                cwd = COALESCE(excluded.cwd, pane_states.cwd),
                state = excluded.state,
                reason = excluded.reason,
                session_file = COALESCE(excluded.session_file, pane_states.session_file),
                updated_at = excluded.updated_at",
            params![pane_id, profile, provider, cwd, state, reason, session_file, now],
        )
        .context("upserting pane state")?;
        Ok(())
    }

    pub fn list_pane_states(&self) -> Result<Vec<PaneStateRecord>> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare(
            "SELECT pane_id, profile, provider, cwd, state, reason, session_file, updated_at
             FROM pane_states
             ORDER BY updated_at DESC, pane_id ASC",
        )?;
        let rows = stmt
            .query_map([], |row| {
                Ok(PaneStateRecord {
                    pane_id: row.get(0)?,
                    profile: row.get(1)?,
                    provider: row.get(2)?,
                    cwd: row.get(3)?,
                    state: row.get(4)?,
                    reason: row.get(5)?,
                    session_file: row.get(6)?,
                    updated_at: row.get(7)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn record_hook_event(
        &self,
        pane_id: Option<&str>,
        profile: Option<&str>,
        provider: Option<&str>,
        event_type: Option<&str>,
        payload_json: &str,
    ) -> Result<i64> {
        let now = now_secs();
        let conn = self.lock()?;
        conn.execute(
            "INSERT INTO hook_events (pane_id, profile, provider, event_type, payload_json, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![pane_id, profile, provider, event_type, payload_json, now],
        )
        .context("recording hook event")?;
        Ok(conn.last_insert_rowid())
    }

    pub fn list_recent_hook_events(&self, limit: i64) -> Result<Vec<HookEventRecord>> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare(
            "SELECT id, pane_id, profile, provider, event_type, payload_json, created_at
             FROM hook_events
             ORDER BY id DESC
             LIMIT ?1",
        )?;
        let rows = stmt
            .query_map(params![limit.max(1)], |row| {
                Ok(HookEventRecord {
                    id: row.get(0)?,
                    pane_id: row.get(1)?,
                    profile: row.get(2)?,
                    provider: row.get(3)?,
                    event_type: row.get(4)?,
                    payload_json: row.get(5)?,
                    created_at: row.get(6)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    // ---------------------------------------------------------------------
    // Usage checkpoints & daily token aggregates
    // ---------------------------------------------------------------------

    pub fn get_checkpoint(&self, file_path: &str) -> Result<Option<UsageCheckpoint>> {
        let conn = self.lock()?;
        conn.query_row(
            "SELECT file_path, profile, provider, byte_offset, mtime_secs
             FROM usage_checkpoints
             WHERE file_path = ?1",
            params![file_path],
            |row| {
                Ok(UsageCheckpoint {
                    file_path: row.get(0)?,
                    profile: row.get(1)?,
                    provider: row.get(2)?,
                    byte_offset: row.get(3)?,
                    mtime_secs: row.get(4)?,
                })
            },
        )
        .optional()
        .context("reading usage checkpoint")
    }

    pub fn upsert_checkpoint(&self, cp: &UsageCheckpoint) -> Result<()> {
        let conn = self.lock()?;
        conn.execute(
            "INSERT INTO usage_checkpoints (file_path, profile, provider, byte_offset, mtime_secs)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(file_path) DO UPDATE SET
                profile = excluded.profile,
                provider = excluded.provider,
                byte_offset = excluded.byte_offset,
                mtime_secs = excluded.mtime_secs",
            params![
                cp.file_path,
                cp.profile,
                cp.provider,
                cp.byte_offset,
                cp.mtime_secs
            ],
        )
        .context("upserting usage checkpoint")?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn add_usage_daily(
        &self,
        day: &str,
        profile: &str,
        provider: &str,
        input_tokens: i64,
        output_tokens: i64,
        cache_read_tokens: i64,
        cache_write_tokens: i64,
    ) -> Result<()> {
        let conn = self.lock()?;
        conn.execute(
            "INSERT INTO usage_daily (day, profile, provider, input_tokens, output_tokens, cache_read_tokens, cache_write_tokens)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(day, profile, provider) DO UPDATE SET
                input_tokens = usage_daily.input_tokens + excluded.input_tokens,
                output_tokens = usage_daily.output_tokens + excluded.output_tokens,
                cache_read_tokens = usage_daily.cache_read_tokens + excluded.cache_read_tokens,
                cache_write_tokens = usage_daily.cache_write_tokens + excluded.cache_write_tokens",
            params![
                day,
                profile,
                provider,
                input_tokens,
                output_tokens,
                cache_read_tokens,
                cache_write_tokens
            ],
        )
        .context("adding daily usage")?;
        Ok(())
    }

    pub fn list_usage_daily(&self, days: i64) -> Result<Vec<UsageDailyRecord>> {
        let clamped_days = days.max(1);
        let cutoff = (Utc::now().date_naive() - Duration::days(clamped_days - 1))
            .format("%Y-%m-%d")
            .to_string();
        let conn = self.lock()?;
        let mut stmt = conn.prepare(
            "SELECT day, profile, provider, input_tokens, output_tokens, cache_read_tokens, cache_write_tokens
             FROM usage_daily
             WHERE day >= ?1
             ORDER BY day DESC, profile ASC, provider ASC",
        )?;
        let rows = stmt
            .query_map(params![cutoff], |row| {
                Ok(UsageDailyRecord {
                    day: row.get(0)?,
                    profile: row.get(1)?,
                    provider: row.get(2)?,
                    input_tokens: row.get(3)?,
                    output_tokens: row.get(4)?,
                    cache_read_tokens: row.get(5)?,
                    cache_write_tokens: row.get(6)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    // ---------------------------------------------------------------------
    // Quota readings
    // ---------------------------------------------------------------------

    pub fn record_quota(
        &self,
        profile: &str,
        provider: &str,
        window_name: &str,
        used_percent: f64,
        reset_at: Option<&str>,
        source: &str,
    ) -> Result<i64> {
        let now = now_secs();
        let conn = self.lock()?;
        conn.execute(
            "INSERT INTO quota_readings (profile, provider, window_name, used_percent, reset_at, source, recorded_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![profile, provider, window_name, used_percent, reset_at, source, now],
        )
        .context("recording quota reading")?;
        Ok(conn.last_insert_rowid())
    }

    pub fn latest_quotas(&self) -> Result<Vec<QuotaReading>> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare(
            "SELECT id, profile, provider, window_name, used_percent, reset_at, source, recorded_at
             FROM quota_readings
             WHERE id IN (
                SELECT MAX(id)
                FROM quota_readings
                GROUP BY profile, provider, window_name
             )
             ORDER BY provider ASC, profile ASC, window_name ASC",
        )?;
        let rows = stmt
            .query_map([], |row| {
                Ok(QuotaReading {
                    id: row.get(0)?,
                    profile: row.get(1)?,
                    provider: row.get(2)?,
                    window_name: row.get(3)?,
                    used_percent: row.get(4)?,
                    reset_at: row.get(5)?,
                    source: row.get(6)?,
                    recorded_at: row.get(7)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    // ---------------------------------------------------------------------
    // Orchestration: runs, tasks, leases, dispatches, settlement, messages, gates
    // ---------------------------------------------------------------------

    pub fn create_run(&self, id: &str, name: &str, objective: &str) -> Result<RunRecord> {
        let now = now_secs();
        let status = "active";
        let conn = self.lock()?;
        conn.execute(
            "INSERT INTO runs (id, name, objective, status, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![id, name, objective, status, now],
        )
        .with_context(|| format!("creating run '{id}'"))?;
        Ok(RunRecord {
            id: id.to_string(),
            name: name.to_string(),
            objective: objective.to_string(),
            status: status.to_string(),
            created_at: now,
        })
    }

    pub fn get_run(&self, id: &str) -> Result<Option<RunRecord>> {
        let conn = self.lock()?;
        conn.query_row(
            "SELECT id, name, objective, status, created_at FROM runs WHERE id = ?1",
            params![id],
            |row| {
                Ok(RunRecord {
                    id: row.get(0)?,
                    name: row.get(1)?,
                    objective: row.get(2)?,
                    status: row.get(3)?,
                    created_at: row.get(4)?,
                })
            },
        )
        .optional()
        .context("fetching run")
    }

    pub fn list_runs(&self) -> Result<Vec<RunRecord>> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare(
            "SELECT id, name, objective, status, created_at
             FROM runs
             ORDER BY created_at DESC, id ASC",
        )?;
        let rows = stmt
            .query_map([], |row| {
                Ok(RunRecord {
                    id: row.get(0)?,
                    name: row.get(1)?,
                    objective: row.get(2)?,
                    status: row.get(3)?,
                    created_at: row.get(4)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn create_task(
        &self,
        id: &str,
        run_id: &str,
        name: &str,
        spec: &str,
        deps: &[String],
    ) -> Result<TaskRecord> {
        let now = now_secs();
        let status = if deps.is_empty() { "ready" } else { "pending" };
        let deps_json = serde_json::to_string(deps).context("serializing task deps")?;
        let conn = self.lock()?;
        conn.execute(
            "INSERT INTO tasks (id, run_id, name, spec, deps_json, status, owner_dispatch_id, lease_expires_at, summary, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, NULL, NULL, NULL, ?7)",
            params![id, run_id, name, spec, deps_json, status, now],
        )
        .with_context(|| format!("creating task '{id}' in run '{run_id}'"))?;
        Ok(TaskRecord {
            id: id.to_string(),
            run_id: run_id.to_string(),
            name: name.to_string(),
            spec: spec.to_string(),
            deps: deps.to_vec(),
            status: status.to_string(),
            owner_dispatch_id: None,
            lease_expires_at: None,
            summary: None,
            updated_at: now,
        })
    }

    pub fn get_task(&self, task_id: &str) -> Result<Option<TaskRecord>> {
        let conn = self.lock()?;
        conn.query_row(
            "SELECT id, run_id, name, spec, deps_json, status, owner_dispatch_id, lease_expires_at, summary, updated_at
             FROM tasks
             WHERE id = ?1",
            params![task_id],
            row_to_task,
        )
        .optional()
        .context("fetching task")
    }

    pub fn list_tasks(&self, run_id: &str) -> Result<Vec<TaskRecord>> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare(
            "SELECT id, run_id, name, spec, deps_json, status, owner_dispatch_id, lease_expires_at, summary, updated_at
             FROM tasks
             WHERE run_id = ?1
             ORDER BY updated_at ASC, id ASC",
        )?;
        let rows = stmt
            .query_map(params![run_id], row_to_task)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Atomic single-owner execution lease.
    /// Returns `Ok(true)` if `dispatch_id` acquired or renewed the lease,
    /// and `Ok(false)` if the task does not exist, is not ready/running, or is actively leased by another dispatch.
    pub fn claim_task_lease(
        &self,
        task_id: &str,
        dispatch_id: &str,
        lease_secs: i64,
    ) -> Result<bool> {
        let now = now_secs();
        let expires_at = now.saturating_add(lease_secs);
        let mut conn = self.lock()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .context("starting lease claim transaction")?;

        let updated = tx
            .execute(
                "UPDATE tasks
                 SET status = 'running',
                     owner_dispatch_id = ?1,
                     lease_expires_at = ?2,
                     updated_at = ?3
                 WHERE id = ?4
                   AND (
                        (status = 'ready' AND (owner_dispatch_id IS NULL OR lease_expires_at IS NULL OR lease_expires_at <= ?3))
                     OR (status = 'running' AND (owner_dispatch_id = ?1 OR lease_expires_at IS NULL OR lease_expires_at <= ?3))
                   )",
                params![dispatch_id, expires_at, now, task_id],
            )
            .context("executing atomic lease claim")?;

        tx.commit().context("committing lease claim")?;
        Ok(updated == 1)
    }

    pub fn record_dispatch(&self, dispatch: &DispatchRecord) -> Result<()> {
        let conn = self.lock()?;
        conn.execute(
            "INSERT INTO dispatches (id, task_id, pane_id, profile, worktree_path, branch, status, started_at, finished_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
             ON CONFLICT(id) DO UPDATE SET
                pane_id = COALESCE(excluded.pane_id, dispatches.pane_id),
                worktree_path = COALESCE(excluded.worktree_path, dispatches.worktree_path),
                branch = COALESCE(excluded.branch, dispatches.branch),
                status = excluded.status,
                finished_at = COALESCE(excluded.finished_at, dispatches.finished_at)",
            params![
                dispatch.id,
                dispatch.task_id,
                dispatch.pane_id,
                dispatch.profile,
                dispatch.worktree_path,
                dispatch.branch,
                dispatch.status,
                dispatch.started_at,
                dispatch.finished_at
            ],
        )
        .with_context(|| format!("recording dispatch '{}'", dispatch.id))?;
        Ok(())
    }

    pub fn list_dispatches(&self, run_id: &str) -> Result<Vec<DispatchRecord>> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare(
            "SELECT d.id, d.task_id, d.pane_id, d.profile, d.worktree_path, d.branch, d.status, d.started_at, d.finished_at
             FROM dispatches d
             INNER JOIN tasks t ON d.task_id = t.id
             WHERE t.run_id = ?1
             ORDER BY d.started_at ASC, d.id ASC",
        )?;
        let rows = stmt
            .query_map(params![run_id], |row| {
                Ok(DispatchRecord {
                    id: row.get(0)?,
                    task_id: row.get(1)?,
                    pane_id: row.get(2)?,
                    profile: row.get(3)?,
                    worktree_path: row.get(4)?,
                    branch: row.get(5)?,
                    status: row.get(6)?,
                    started_at: row.get(7)?,
                    finished_at: row.get(8)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Atomic settlement transaction:
    /// 1. Validates task exists and is owned by `dispatch_id`.
    /// 2. Marks task `completed` or `failed` and clears lease.
    /// 3. Marks matching dispatch row `completed` or `failed` with `finished_at`.
    /// 4. If `outcome_ok`, promotes every `pending` task in the run whose deps are all `completed` to `ready`.
    /// 5. Writes a completion message into `messages`.
    ///
    /// Returns the list of newly promoted task IDs.
    pub fn settle_task_done(
        &self,
        task_id: &str,
        dispatch_id: &str,
        outcome_ok: bool,
        summary: &str,
    ) -> Result<Vec<String>> {
        let now = now_secs();
        let new_status = if outcome_ok { "completed" } else { "failed" };
        let msg_kind = if outcome_ok { "done" } else { "failed" };

        let mut conn = self.lock()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .context("starting task settlement transaction")?;

        let row: Option<(String, String, Option<String>)> = tx
            .query_row(
                "SELECT run_id, status, owner_dispatch_id FROM tasks WHERE id = ?1",
                params![task_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()
            .context("loading task for settlement")?;

        let Some((run_id, current_status, owner_dispatch_id)) = row else {
            bail!("task '{task_id}' not found");
        };

        if current_status != "running" {
            bail!("task '{task_id}' cannot be settled from status '{current_status}'");
        }
        if owner_dispatch_id.as_deref() != Some(dispatch_id) {
            bail!(
                "dispatch '{dispatch_id}' does not hold lease for task '{task_id}' (owner: {:?})",
                owner_dispatch_id
            );
        }

        tx.execute(
            "UPDATE tasks
             SET status = ?1,
                 lease_expires_at = NULL,
                 summary = ?2,
                 updated_at = ?3
             WHERE id = ?4",
            params![new_status, summary, now, task_id],
        )
        .context("updating settled task status")?;

        tx.execute(
            "UPDATE dispatches
             SET status = ?1,
                 finished_at = ?2
             WHERE id = ?3 AND task_id = ?4",
            params![new_status, now, dispatch_id, task_id],
        )
        .context("updating settled dispatch status")?;

        let mut promoted = Vec::new();
        if outcome_ok {
            let mut completed_ids = HashSet::new();
            let mut pending_candidates: Vec<(String, Vec<String>)> = Vec::new();
            {
                let mut stmt = tx.prepare(
                    "SELECT id, status, deps_json FROM tasks WHERE run_id = ?1 ORDER BY id ASC",
                )?;
                let mut rows = stmt.query(params![&run_id])?;
                while let Some(r) = rows.next()? {
                    let tid: String = r.get(0)?;
                    let st: String = r.get(1)?;
                    let deps_raw: String = r.get(2)?;
                    if st == "completed" {
                        completed_ids.insert(tid);
                    } else if st == "pending" {
                        let deps: Vec<String> = serde_json::from_str(&deps_raw).unwrap_or_default();
                        pending_candidates.push((tid, deps));
                    }
                }
            }

            for (candidate_id, deps) in pending_candidates {
                if deps.iter().all(|d| completed_ids.contains(d)) {
                    tx.execute(
                        "UPDATE tasks
                         SET status = 'ready',
                             updated_at = ?1
                         WHERE id = ?2 AND status = 'pending'",
                        params![now, &candidate_id],
                    )
                    .with_context(|| format!("promoting dependent task '{candidate_id}'"))?;
                    promoted.push(candidate_id);
                }
            }
        }

        tx.execute(
            "INSERT INTO messages (run_id, task_id, kind, body, options_json, reply_to, consumed, created_at)
             VALUES (?1, ?2, ?3, ?4, NULL, NULL, 0, ?5)",
            params![&run_id, task_id, msg_kind, summary, now],
        )
        .context("writing task completion message")?;

        tx.commit().context("committing task settlement")?;
        Ok(promoted)
    }

    pub fn post_message(
        &self,
        run_id: &str,
        task_id: Option<&str>,
        kind: &str,
        body: &str,
        options: Option<&[String]>,
        reply_to: Option<i64>,
    ) -> Result<i64> {
        let now = now_secs();
        let options_json = options
            .map(serde_json::to_string)
            .transpose()
            .context("serializing message options")?;
        let conn = self.lock()?;
        conn.execute(
            "INSERT INTO messages (run_id, task_id, kind, body, options_json, reply_to, consumed, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0, ?7)",
            params![run_id, task_id, kind, body, options_json, reply_to, now],
        )
        .context("posting orchestration message")?;
        Ok(conn.last_insert_rowid())
    }

    pub fn list_messages(&self, run_id: &str, unconsumed_only: bool) -> Result<Vec<MessageRecord>> {
        let conn = self.lock()?;
        let sql = if unconsumed_only {
            "SELECT id, run_id, task_id, kind, body, options_json, reply_to, consumed, created_at
             FROM messages
             WHERE run_id = ?1 AND consumed = 0
             ORDER BY id ASC"
        } else {
            "SELECT id, run_id, task_id, kind, body, options_json, reply_to, consumed, created_at
             FROM messages
             WHERE run_id = ?1
             ORDER BY id ASC"
        };
        let mut stmt = conn.prepare(sql)?;
        let rows = stmt
            .query_map(params![run_id], |row| {
                let opts_raw: Option<String> = row.get(5)?;
                let options = opts_raw.and_then(|s| serde_json::from_str(&s).ok());
                let consumed_int: i64 = row.get(7)?;
                Ok(MessageRecord {
                    id: row.get(0)?,
                    run_id: row.get(1)?,
                    task_id: row.get(2)?,
                    kind: row.get(3)?,
                    body: row.get(4)?,
                    options,
                    reply_to: row.get(6)?,
                    consumed: consumed_int != 0,
                    created_at: row.get(8)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn mark_message_consumed(&self, message_id: i64) -> Result<bool> {
        let conn = self.lock()?;
        let changed = conn
            .execute(
                "UPDATE messages SET consumed = 1 WHERE id = ?1",
                params![message_id],
            )
            .context("marking message consumed")?;
        Ok(changed == 1)
    }

    pub fn create_gate(
        &self,
        id: &str,
        run_id: &str,
        task_id: Option<&str>,
        question: &str,
        options: &[String],
    ) -> Result<DecisionGateRecord> {
        let now = now_secs();
        let options_json = serde_json::to_string(options).context("serializing gate options")?;
        let conn = self.lock()?;
        conn.execute(
            "INSERT INTO decision_gates (id, run_id, task_id, question, options_json, resolution, resolved_at, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, NULL, NULL, ?6)",
            params![id, run_id, task_id, question, options_json, now],
        )
        .with_context(|| format!("creating decision gate '{id}'"))?;
        Ok(DecisionGateRecord {
            id: id.to_string(),
            run_id: run_id.to_string(),
            task_id: task_id.map(str::to_string),
            question: question.to_string(),
            options: options.to_vec(),
            resolution: None,
            resolved_at: None,
            created_at: now,
        })
    }

    /// Resolves a decision gate using first-resolution-wins semantics.
    /// Idempotent if already resolved with the identical `resolution`; returns an error if resolved with a conflicting value.
    pub fn resolve_gate(&self, id: &str, resolution: &str) -> Result<DecisionGateRecord> {
        if resolution.trim().is_empty() {
            bail!("decision gate resolution must not be empty");
        }
        let now = now_secs();
        let mut conn = self.lock()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .context("starting decision gate resolution transaction")?;

        let existing: Option<DecisionGateRecord> = tx
            .query_row(
                "SELECT id, run_id, task_id, question, options_json, resolution, resolved_at, created_at
                 FROM decision_gates
                 WHERE id = ?1",
                params![id],
                row_to_gate,
            )
            .optional()
            .context("loading decision gate")?;

        let Some(mut gate) = existing else {
            bail!("decision gate '{id}' not found");
        };

        if let Some(ref prev) = gate.resolution {
            if prev == resolution {
                tx.commit().context("committing idempotent gate read")?;
                return Ok(gate);
            }
            bail!(
                "decision gate '{id}' already resolved with '{prev}', conflicting resolution '{resolution}' rejected"
            );
        }

        let updated = tx
            .execute(
                "UPDATE decision_gates
                 SET resolution = ?1, resolved_at = ?2
                 WHERE id = ?3 AND resolution IS NULL",
                params![resolution, now, id],
            )
            .context("resolving decision gate")?;
        if updated != 1 {
            bail!("decision gate '{id}' was resolved concurrently");
        }

        tx.commit().context("committing decision gate resolution")?;
        gate.resolution = Some(resolution.to_string());
        gate.resolved_at = Some(now);
        Ok(gate)
    }

    pub fn list_gates(&self, run_id: &str) -> Result<Vec<DecisionGateRecord>> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare(
            "SELECT id, run_id, task_id, question, options_json, resolution, resolved_at, created_at
             FROM decision_gates
             WHERE run_id = ?1
             ORDER BY created_at ASC, id ASC",
        )?;
        let rows = stmt
            .query_map(params![run_id], row_to_gate)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }
}

fn row_to_task(row: &rusqlite::Row<'_>) -> rusqlite::Result<TaskRecord> {
    let deps_raw: String = row.get(4)?;
    let deps = serde_json::from_str(&deps_raw).unwrap_or_default();
    Ok(TaskRecord {
        id: row.get(0)?,
        run_id: row.get(1)?,
        name: row.get(2)?,
        spec: row.get(3)?,
        deps,
        status: row.get(5)?,
        owner_dispatch_id: row.get(6)?,
        lease_expires_at: row.get(7)?,
        summary: row.get(8)?,
        updated_at: row.get(9)?,
    })
}

fn row_to_gate(row: &rusqlite::Row<'_>) -> rusqlite::Result<DecisionGateRecord> {
    let opts_raw: String = row.get(4)?;
    let options = serde_json::from_str(&opts_raw).unwrap_or_default();
    Ok(DecisionGateRecord {
        id: row.get(0)?,
        run_id: row.get(1)?,
        task_id: row.get(2)?,
        question: row.get(3)?,
        options,
        resolution: row.get(5)?,
        resolved_at: row.get(6)?,
        created_at: row.get(7)?,
    })
}

fn now_secs() -> i64 {
    Utc::now().timestamp()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_single_owner_lease_prevents_double_claim() {
        let store = Store::open_in_memory().expect("open in-memory store");
        store
            .create_run("run-1", "Alpha", "Verify single-owner leases")
            .expect("create run");
        store
            .create_task("task-ready", "run-1", "Ready task", "Do work", &[])
            .expect("create ready task");
        store
            .create_task(
                "task-pending",
                "run-1",
                "Pending task",
                "Wait on dep",
                &["task-ready".to_string()],
            )
            .expect("create pending task");

        // Pending tasks cannot be leased before dependencies complete.
        assert!(
            !store
                .claim_task_lease("task-pending", "disp-0", 60)
                .expect("claim pending")
        );

        // First claim acquires the exclusive lease.
        assert!(
            store
                .claim_task_lease("task-ready", "disp-1", 60)
                .expect("first claim")
        );

        // Competing worker MUST be rejected cleanly while lease is active.
        assert!(
            !store
                .claim_task_lease("task-ready", "disp-2", 60)
                .expect("competing claim")
        );

        // Current lease owner may renew its lease.
        assert!(
            store
                .claim_task_lease("task-ready", "disp-1", 120)
                .expect("owner renewal")
        );

        // Once expired, another dispatch can take over cleanly.
        assert!(
            store
                .claim_task_lease("task-ready", "disp-1", -5)
                .expect("expire lease")
        );
        assert!(
            store
                .claim_task_lease("task-ready", "disp-2", 60)
                .expect("takeover after expiry")
        );
        let task = store
            .get_task("task-ready")
            .expect("get task")
            .expect("task exists");
        assert_eq!(task.owner_dispatch_id.as_deref(), Some("disp-2"));
        assert_eq!(task.status, "running");
    }

    #[test]
    fn test_atomic_settlement_promotes_dependent_tasks_only_when_all_deps_complete() {
        let store = Store::open_in_memory().expect("open in-memory store");
        store
            .create_run("run-dag", "DAG", "Verify atomic promotion")
            .expect("create run");
        store
            .create_task("task-a", "run-dag", "A", "Spec A", &[])
            .expect("create a");
        store
            .create_task("task-b", "run-dag", "B", "Spec B", &[])
            .expect("create b");
        store
            .create_task(
                "task-c",
                "run-dag",
                "C",
                "Depends on A and B",
                &["task-a".to_string(), "task-b".to_string()],
            )
            .expect("create c");
        store
            .create_task(
                "task-d",
                "run-dag",
                "D",
                "Depends on A only",
                &["task-a".to_string()],
            )
            .expect("create d");

        assert!(store.claim_task_lease("task-a", "disp-a", 60).unwrap());
        assert!(store.claim_task_lease("task-b", "disp-b", 60).unwrap());
        let now = now_secs();
        store
            .record_dispatch(&DispatchRecord {
                id: "disp-a".into(),
                task_id: "task-a".into(),
                pane_id: Some("pane-1".into()),
                profile: "codex".into(),
                worktree_path: None,
                branch: None,
                status: "running".into(),
                started_at: now,
                finished_at: None,
            })
            .unwrap();
        store
            .record_dispatch(&DispatchRecord {
                id: "disp-b".into(),
                task_id: "task-b".into(),
                pane_id: Some("pane-2".into()),
                profile: "claude".into(),
                worktree_path: None,
                branch: None,
                status: "running".into(),
                started_at: now,
                finished_at: None,
            })
            .unwrap();

        // Wrong dispatch MUST fail without mutating state.
        assert!(
            store
                .settle_task_done("task-a", "disp-impostor", true, "spoof")
                .is_err()
        );
        assert_eq!(store.get_task("task-a").unwrap().unwrap().status, "running");

        // Completing task-a promotes task-d, while task-c stays pending because task-b is still running.
        let promoted_after_a = store
            .settle_task_done("task-a", "disp-a", true, "A finished")
            .expect("settle a");
        assert_eq!(promoted_after_a, vec!["task-d".to_string()]);
        assert_eq!(store.get_task("task-c").unwrap().unwrap().status, "pending");
        assert_eq!(store.get_task("task-d").unwrap().unwrap().status, "ready");

        // Completing task-b now satisfies all dependencies of task-c.
        let promoted_after_b = store
            .settle_task_done("task-b", "disp-b", true, "B finished")
            .expect("settle b");
        assert_eq!(promoted_after_b, vec!["task-c".to_string()]);
        assert_eq!(store.get_task("task-c").unwrap().unwrap().status, "ready");

        // Dispatch rows and completion messages were updated atomically.
        let dispatches = store.list_dispatches("run-dag").unwrap();
        assert_eq!(dispatches.len(), 2);
        assert!(
            dispatches
                .iter()
                .all(|d| d.status == "completed" && d.finished_at.is_some())
        );
        let msgs = store.list_messages("run-dag", true).unwrap();
        assert_eq!(msgs.len(), 2);
        assert!(msgs.iter().all(|m| m.kind == "done"));
    }

    #[test]
    fn test_decision_gate_first_resolution_wins_and_conflicts_error() {
        let store = Store::open_in_memory().expect("open in-memory store");
        store
            .create_run("run-gate", "GateRun", "Verify decision gates")
            .expect("create run");
        store
            .create_gate(
                "gate-1",
                "run-gate",
                None,
                "Which DB engine?",
                &["sqlite".to_string(), "postgres".to_string()],
            )
            .expect("create gate");

        let first = store
            .resolve_gate("gate-1", "sqlite")
            .expect("first resolution wins");
        assert_eq!(first.resolution.as_deref(), Some("sqlite"));
        assert!(first.resolved_at.is_some());

        // Same resolution is idempotent.
        let repeated = store
            .resolve_gate("gate-1", "sqlite")
            .expect("idempotent re-resolution");
        assert_eq!(repeated.resolution.as_deref(), Some("sqlite"));
        assert_eq!(repeated.resolved_at, first.resolved_at);

        // Conflicting resolution MUST error and preserve the first resolution.
        assert!(store.resolve_gate("gate-1", "postgres").is_err());
        let gates = store.list_gates("run-gate").expect("list gates");
        assert_eq!(gates.len(), 1);
        assert_eq!(gates[0].resolution.as_deref(), Some("sqlite"));
    }
}
