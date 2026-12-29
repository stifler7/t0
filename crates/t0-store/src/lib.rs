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
    updated_at INTEGER NOT NULL,
    parent_task_id TEXT,
    role TEXT,
    verify_cmd TEXT,
    spec_file TEXT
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
    finished_at INTEGER,
    parent_dispatch_id TEXT,
    access_mode TEXT
);

CREATE TABLE IF NOT EXISTS bot_runs (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    bot_name TEXT NOT NULL,
    trigger TEXT NOT NULL,
    slot_key TEXT,
    status TEXT NOT NULL,
    pane_id TEXT,
    summary TEXT,
    started_at INTEGER NOT NULL,
    finished_at INTEGER
);

CREATE TABLE IF NOT EXISTS review_comments (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    dispatch_id TEXT NOT NULL,
    file_path TEXT NOT NULL,
    line_num INTEGER,
    severity TEXT NOT NULL,
    body TEXT NOT NULL,
    created_at INTEGER NOT NULL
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

CREATE TABLE IF NOT EXISTS meta (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_hook_events_created ON hook_events(created_at);
CREATE INDEX IF NOT EXISTS idx_quota_lookup ON quota_readings(profile, provider, window_name, id);
CREATE INDEX IF NOT EXISTS idx_tasks_run_status ON tasks(run_id, status);
CREATE INDEX IF NOT EXISTS idx_dispatches_task ON dispatches(task_id);
CREATE INDEX IF NOT EXISTS idx_messages_run_consumed ON messages(run_id, consumed, id);
CREATE INDEX IF NOT EXISTS idx_gates_run ON decision_gates(run_id, created_at);
CREATE UNIQUE INDEX IF NOT EXISTS idx_bot_runs_slot ON bot_runs(bot_name, slot_key) WHERE slot_key IS NOT NULL;
CREATE INDEX IF NOT EXISTS idx_review_comments_dispatch ON review_comments(dispatch_id, id);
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
    #[serde(default)]
    pub parent_task_id: Option<String>,
    #[serde(default)]
    pub role: Option<String>,
    #[serde(default)]
    pub verify_cmd: Option<String>,
    #[serde(default)]
    pub spec_file: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewTaskInput {
    pub id: String,
    pub run_id: String,
    pub name: String,
    pub spec: String,
    pub deps: Vec<String>,
    pub parent_task_id: Option<String>,
    pub role: Option<String>,
    pub verify_cmd: Option<String>,
    pub spec_file: Option<String>,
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
    #[serde(default)]
    pub parent_dispatch_id: Option<String>,
    #[serde(default)]
    pub access_mode: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BotRunRecord {
    pub id: i64,
    pub bot_name: String,
    pub trigger: String,
    pub slot_key: Option<String>,
    pub status: String,
    pub pane_id: Option<String>,
    pub summary: Option<String>,
    pub started_at: i64,
    pub finished_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewCommentRecord {
    pub id: i64,
    pub dispatch_id: String,
    pub file_path: String,
    pub line_num: Option<i64>,
    pub severity: String,
    pub body: String,
    pub created_at: i64,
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

    fn init(mut conn: Connection) -> Result<Self> {
        conn.execute_batch(SCHEMA_SQL)
            .context("initializing t0 sqlite schema and PRAGMAs")?;
        Self::migrate_schema(&mut conn)?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    fn migrate_schema(conn: &mut Connection) -> Result<()> {
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .context("starting migrate_schema transaction")?;
        Self::ensure_table_columns(
            &tx,
            "tasks",
            &[
                ("parent_task_id", "TEXT"),
                ("role", "TEXT"),
                ("verify_cmd", "TEXT"),
                ("spec_file", "TEXT"),
            ],
        )?;
        Self::ensure_table_columns(
            &tx,
            "dispatches",
            &[("parent_dispatch_id", "TEXT"), ("access_mode", "TEXT")],
        )?;
        tx.commit()
            .context("committing migrate_schema transaction")?;
        Ok(())
    }

    fn ensure_table_columns(
        conn: &Connection,
        table: &str,
        columns: &[(&str, &str)],
    ) -> Result<()> {
        if !matches!(table, "tasks" | "dispatches") {
            bail!("unsupported migration table '{table}'");
        }
        let pragma = format!("PRAGMA table_info({table})");
        let existing: HashSet<String> = {
            let mut stmt = conn.prepare(&pragma)?;
            stmt.query_map([], |row| row.get::<_, String>(1))?
                .collect::<rusqlite::Result<HashSet<String>>>()
                .with_context(|| format!("inspecting PRAGMA table_info({table})"))?
        };

        for (col_name, col_type) in columns {
            if !existing.contains(*col_name) {
                let alter = format!("ALTER TABLE {table} ADD COLUMN {col_name} {col_type}");
                conn.execute(&alter, [])
                    .with_context(|| format!("adding column {table}.{col_name}"))?;
            }
        }
        Ok(())
    }

    fn lock(&self) -> Result<MutexGuard<'_, Connection>> {
        self.conn
            .lock()
            .map_err(|_| anyhow!("t0-store sqlite mutex poisoned"))
    }

    // ---------------------------------------------------------------------
    // Metadata key-value store
    // ---------------------------------------------------------------------

    pub fn get_meta(&self, key: &str) -> Result<Option<String>> {
        let conn = self.lock()?;
        conn.query_row(
            "SELECT value FROM meta WHERE key = ?1",
            params![key],
            |row| row.get(0),
        )
        .optional()
        .with_context(|| format!("reading meta key '{key}'"))
    }

    pub fn set_meta(&self, key: &str, value: &str) -> Result<()> {
        let conn = self.lock()?;
        conn.execute(
            "INSERT INTO meta (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )
        .with_context(|| format!("setting meta key '{key}'"))?;
        Ok(())
    }

    // ---------------------------------------------------------------------
    // Pane states & Hook events
    // ---------------------------------------------------------------------

    #[allow(clippy::too_many_arguments)]
    fn upsert_pane_state_with_conn(
        conn: &Connection,
        pane_id: &str,
        profile: Option<&str>,
        provider: Option<&str>,
        cwd: Option<&str>,
        state: &str,
        reason: Option<&str>,
        session_file: Option<&str>,
        now: i64,
    ) -> Result<()> {
        conn.execute(
            "INSERT INTO pane_states (pane_id, profile, provider, cwd, state, reason, session_file, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(pane_id) DO UPDATE SET
                session_file = CASE
                    WHEN (excluded.profile IS NOT NULL AND (pane_states.profile IS NULL OR pane_states.profile != excluded.profile))
                      OR (excluded.provider IS NOT NULL AND (pane_states.provider IS NULL OR pane_states.provider != excluded.provider))
                    THEN excluded.session_file
                    ELSE COALESCE(excluded.session_file, pane_states.session_file)
                END,
                profile = COALESCE(excluded.profile, pane_states.profile),
                provider = COALESCE(excluded.provider, pane_states.provider),
                cwd = COALESCE(excluded.cwd, pane_states.cwd),
                state = excluded.state,
                reason = excluded.reason,
                updated_at = excluded.updated_at",
            params![pane_id, profile, provider, cwd, state, reason, session_file, now],
        )
        .context("upserting pane state")?;
        Ok(())
    }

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
        Self::upsert_pane_state_with_conn(
            &conn,
            pane_id,
            profile,
            provider,
            cwd,
            state,
            reason,
            session_file,
            now,
        )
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

    /// Atomically updates `pane_states` and appends to `hook_events` in one transaction.
    #[allow(clippy::too_many_arguments)]
    pub fn ingest_hook_atomic(
        &self,
        pane_id: Option<&str>,
        profile: Option<&str>,
        provider: Option<&str>,
        cwd: Option<&str>,
        state: Option<&str>,
        reason: Option<&str>,
        session_file: Option<&str>,
        event_type: Option<&str>,
        payload_json: &str,
    ) -> Result<i64> {
        let now = now_secs();
        let mut conn = self.lock()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .context("starting hook ingest transaction")?;

        if let (Some(pid), Some(st)) = (pane_id, state) {
            Self::upsert_pane_state_with_conn(
                &tx,
                pid,
                profile,
                provider,
                cwd,
                st,
                reason,
                session_file,
                now,
            )
            .context("upserting pane state in hook ingest")?;
        }

        tx.execute(
            "INSERT INTO hook_events (pane_id, profile, provider, event_type, payload_json, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![pane_id, profile, provider, event_type, payload_json, now],
        )
        .context("recording hook event in hook ingest")?;
        let id = tx.last_insert_rowid();
        tx.commit().context("committing hook ingest")?;
        Ok(id)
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

    /// Atomically verifies the expected checkpoint offset, applies all daily usage deltas,
    /// and advances the checkpoint in one `IMMEDIATE` transaction.
    /// Returns `Ok(false)` if another scanner already moved the checkpoint (caller discards stale scan).
    #[allow(clippy::too_many_arguments)]
    pub fn commit_usage_scan_atomic(
        &self,
        file_path: &str,
        expected_offset: i64,
        new_offset: i64,
        new_mtime_secs: i64,
        profile: &str,
        provider: &str,
        daily_deltas: &[(String, i64, i64, i64, i64)],
    ) -> Result<bool> {
        let mut conn = self.lock()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .context("starting atomic usage commit")?;

        let existing_offset: Option<i64> = tx
            .query_row(
                "SELECT byte_offset FROM usage_checkpoints WHERE file_path = ?1",
                params![file_path],
                |row| row.get(0),
            )
            .optional()
            .context("checking existing usage checkpoint")?;

        let current_offset = existing_offset.unwrap_or(0);
        if current_offset != expected_offset {
            tx.rollback().ok();
            return Ok(false);
        }

        for (day, input, output, cache_read, cache_write) in daily_deltas {
            if *input == 0 && *output == 0 && *cache_read == 0 && *cache_write == 0 {
                continue;
            }
            tx.execute(
                "INSERT INTO usage_daily (day, profile, provider, input_tokens, output_tokens, cache_read_tokens, cache_write_tokens)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                 ON CONFLICT(day, profile, provider) DO UPDATE SET
                    input_tokens = usage_daily.input_tokens + excluded.input_tokens,
                    output_tokens = usage_daily.output_tokens + excluded.output_tokens,
                    cache_read_tokens = usage_daily.cache_read_tokens + excluded.cache_read_tokens,
                    cache_write_tokens = usage_daily.cache_write_tokens + excluded.cache_write_tokens",
                params![day, profile, provider, input, output, cache_read, cache_write],
            )
            .context("adding daily usage atomically")?;
        }

        tx.execute(
            "INSERT INTO usage_checkpoints (file_path, profile, provider, byte_offset, mtime_secs)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(file_path) DO UPDATE SET
                profile = excluded.profile,
                provider = excluded.provider,
                byte_offset = excluded.byte_offset,
                mtime_secs = excluded.mtime_secs",
            params![file_path, profile, provider, new_offset, new_mtime_secs],
        )
        .context("advancing usage checkpoint atomically")?;

        tx.commit().context("committing atomic usage scan")?;
        Ok(true)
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

    /// Atomically clears `usage_checkpoints` and `usage_daily` so a subsequent scan starts from byte 0.
    pub fn reset_usage(&self) -> Result<()> {
        let mut conn = self.lock()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .context("starting reset_usage transaction")?;
        tx.execute("DELETE FROM usage_checkpoints", [])
            .context("clearing usage_checkpoints")?;
        tx.execute("DELETE FROM usage_daily", [])
            .context("clearing usage_daily")?;
        tx.commit().context("committing reset_usage")?;
        Ok(())
    }

    /// Atomically inspects `meta.usage_accounting_version` inside a `BEGIN IMMEDIATE` transaction
    /// and migrates to `target_version` when missing or older:
    /// - Missing / empty / `< target_version`: clears `usage_checkpoints` and `usage_daily`,
    ///   records `usage_accounting_version = target_version` and `usage_rebuild_complete = "0"`,
    ///   commits, and returns `Ok(true)`.
    /// - `== target_version`: returns `Ok(false)`.
    /// - `> target_version` or non-empty unparseable string: returns `Err(...)` to refuse downgrade.
    pub fn migrate_usage_accounting_version(&self, target_version: u32) -> Result<bool> {
        let mut conn = self.lock()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .context("starting usage_accounting_version migration transaction")?;

        let existing_raw: Option<String> = tx
            .query_row(
                "SELECT value FROM meta WHERE key = 'usage_accounting_version'",
                [],
                |row| row.get(0),
            )
            .optional()
            .context("reading usage_accounting_version")?;

        let needs_migration = match existing_raw.as_deref().map(str::trim) {
            None | Some("") => true,
            Some(raw) => {
                let parsed: u32 = raw.parse().map_err(|_| {
                    anyhow!(
                        "refusing usage accounting migration: unparseable usage_accounting_version '{raw}'"
                    )
                })?;
                if parsed > target_version {
                    bail!(
                        "refusing destructive usage accounting downgrade: existing version {parsed} > target version {target_version}"
                    );
                }
                parsed < target_version
            }
        };

        if !needs_migration {
            return Ok(false);
        }

        tx.execute("DELETE FROM usage_checkpoints", [])
            .context("clearing usage_checkpoints during migration")?;
        tx.execute("DELETE FROM usage_daily", [])
            .context("clearing usage_daily during migration")?;
        let target_str = target_version.to_string();
        tx.execute(
            "INSERT INTO meta (key, value) VALUES ('usage_accounting_version', ?1)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![target_str],
        )
        .context("recording usage_accounting_version")?;
        tx.execute(
            "INSERT INTO meta (key, value) VALUES ('usage_rebuild_complete', '0')
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            [],
        )
        .context("recording usage_rebuild_complete")?;
        tx.commit()
            .context("committing usage_accounting_version migration")?;
        Ok(true)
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
        self.record_quota_at(
            profile,
            provider,
            window_name,
            used_percent,
            reset_at,
            source,
            None,
        )
    }

    /// Records a quota reading with an optional explicit observation timestamp (`observed_at`).
    /// Never overwrites a newer `recorded_at` observation and skips duplicate identical rows at the
    /// same timestamp so re-scanning an old event cannot refresh its freshness.
    #[allow(clippy::too_many_arguments)]
    pub fn record_quota_at(
        &self,
        profile: &str,
        provider: &str,
        window_name: &str,
        used_percent: f64,
        reset_at: Option<&str>,
        source: &str,
        observed_at: Option<i64>,
    ) -> Result<i64> {
        let effective_ts = observed_at.unwrap_or_else(now_secs);
        let mut conn = self.lock()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .context("starting record_quota_at transaction")?;

        let latest: Option<(i64, f64, Option<String>, String, i64)> = tx
            .query_row(
                "SELECT id, used_percent, reset_at, source, recorded_at
                 FROM quota_readings
                 WHERE profile = ?1 AND provider = ?2 AND window_name = ?3
                 ORDER BY recorded_at DESC, id DESC
                 LIMIT 1",
                params![profile, provider, window_name],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ))
                },
            )
            .optional()
            .context("checking latest quota reading")?;

        if let Some((existing_id, existing_used, existing_reset, existing_src, existing_ts)) =
            latest
        {
            if existing_ts > effective_ts {
                return Ok(existing_id);
            }
            if existing_ts == effective_ts
                && (existing_used - used_percent).abs() < 1e-9
                && existing_reset.as_deref() == reset_at
                && existing_src == source
            {
                return Ok(existing_id);
            }
        }

        tx.execute(
            "INSERT INTO quota_readings (profile, provider, window_name, used_percent, reset_at, source, recorded_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![profile, provider, window_name, used_percent, reset_at, source, effective_ts],
        )
        .context("recording quota reading")?;
        let row_id = tx.last_insert_rowid();
        tx.commit().context("committing record_quota_at")?;
        Ok(row_id)
    }

    pub fn latest_quotas(&self) -> Result<Vec<QuotaReading>> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare(
            "SELECT q.id, q.profile, q.provider, q.window_name, q.used_percent, q.reset_at, q.source, q.recorded_at
             FROM quota_readings q
             WHERE NOT EXISTS (
                 SELECT 1
                 FROM quota_readings q2
                 WHERE q2.profile = q.profile
                   AND q2.provider = q.provider
                   AND q2.window_name = q.window_name
                   AND (
                       q2.recorded_at > q.recorded_at
                       OR (q2.recorded_at = q.recorded_at AND q2.id > q.id)
                   )
             )
             ORDER BY q.provider ASC, q.profile ASC, q.window_name ASC",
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

    pub fn update_run_status(&self, id: &str, status: &str) -> Result<bool> {
        if !matches!(status, "active" | "completed" | "cancelled" | "paused") {
            bail!("invalid run status '{status}'");
        }
        let conn = self.lock()?;
        let affected = conn
            .execute(
                "UPDATE runs SET status = ?2 WHERE id = ?1",
                params![id, status],
            )
            .with_context(|| format!("updating run '{id}' status"))?;
        Ok(affected > 0)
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
        self.create_task_extended(id, run_id, name, spec, deps, None, None, None, None)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn create_task_extended(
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
        let now = now_secs();
        let deps_json = serde_json::to_string(deps).context("serializing task deps")?;
        let mut conn = self.lock()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .context("starting create_task transaction")?;

        if let Some(parent_id) = parent_task_id {
            if parent_id == id {
                bail!("task '{id}' cannot be its own parent");
            }
            let parent_run_id: Option<String> = tx
                .query_row(
                    "SELECT run_id FROM tasks WHERE id = ?1",
                    params![parent_id],
                    |r| r.get(0),
                )
                .optional()
                .with_context(|| format!("checking parent task '{parent_id}'"))?;
            let Some(parent_run_id) = parent_run_id else {
                bail!("parent task '{parent_id}' not found");
            };
            if parent_run_id != run_id {
                bail!("parent task '{parent_id}' belongs to run '{parent_run_id}', not '{run_id}'");
            }
        }

        let mut all_deps_completed = true;
        for dep in deps {
            if dep == id {
                bail!("task '{id}' cannot depend on itself");
            }
            let dep_row: Option<(String, String)> = tx
                .query_row(
                    "SELECT run_id, status FROM tasks WHERE id = ?1",
                    params![dep],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()
                .with_context(|| format!("checking dependency '{dep}'"))?;
            let Some((dep_run_id, dep_status)) = dep_row else {
                bail!("dependency task '{dep}' not found");
            };
            if dep_run_id != run_id {
                bail!("dependency task '{dep}' belongs to run '{dep_run_id}', not '{run_id}'");
            }
            if dep_status != "completed" {
                all_deps_completed = false;
            }
        }

        let status = if deps.is_empty() || all_deps_completed {
            "ready"
        } else {
            "pending"
        };

        tx.execute(
            "INSERT INTO tasks (id, run_id, name, spec, deps_json, status, owner_dispatch_id, lease_expires_at, summary, updated_at, parent_task_id, role, verify_cmd, spec_file)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, NULL, NULL, NULL, ?7, ?8, ?9, ?10, ?11)",
            params![
                id,
                run_id,
                name,
                spec,
                deps_json,
                status,
                now,
                parent_task_id,
                role,
                verify_cmd,
                spec_file
            ],
        )
        .with_context(|| format!("creating task '{id}' in run '{run_id}'"))?;
        tx.commit().context("committing create_task")?;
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
            parent_task_id: parent_task_id.map(str::to_string),
            role: role.map(str::to_string),
            verify_cmd: verify_cmd.map(str::to_string),
            spec_file: spec_file.map(str::to_string),
        })
    }

    /// Inserts all tasks inside a single `Immediate` transaction, validating IDs/names,
    /// run existence/active state, parent/dependency existence (already in DB or earlier in the
    /// same batch in the same run), and rolling back the entire batch on any error.
    pub fn create_tasks_batch_atomic(&self, tasks: &[NewTaskInput]) -> Result<Vec<TaskRecord>> {
        self.create_tasks_batch_atomic_checked(tasks, true)
    }

    /// Inserts all tasks inside a single `Immediate` transaction with optional active-run check.
    pub fn create_tasks_batch_atomic_checked(
        &self,
        tasks: &[NewTaskInput],
        require_active_run: bool,
    ) -> Result<Vec<TaskRecord>> {
        if tasks.is_empty() {
            return Ok(Vec::new());
        }
        let now = now_secs();
        let mut conn = self.lock()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .context("starting create_tasks_batch_atomic transaction")?;

        let mut created = Vec::with_capacity(tasks.len());
        let mut verified_runs = HashSet::new();

        for task in tasks {
            validate_store_identifier("task id", &task.id)?;
            validate_store_identifier("run_id", &task.run_id)?;
            let trimmed_name = task.name.trim();
            if trimmed_name.is_empty() {
                bail!("invalid task name for '{}': must not be empty", task.id);
            }

            if verified_runs.insert(task.run_id.clone()) {
                let run_status: Option<String> = tx
                    .query_row(
                        "SELECT status FROM runs WHERE id = ?1",
                        params![&task.run_id],
                        |r| r.get(0),
                    )
                    .optional()
                    .with_context(|| format!("checking run '{}'", task.run_id))?;
                let Some(run_status) = run_status else {
                    bail!("run '{}' not found", task.run_id);
                };
                if require_active_run && run_status != "active" {
                    bail!(
                        "conflicting run state: run '{}' is not active (status '{}')",
                        task.run_id,
                        run_status
                    );
                }
            }

            if let Some(ref parent_id) = task.parent_task_id {
                validate_store_identifier("parent_task_id", parent_id)?;
                if parent_id == &task.id {
                    bail!("task '{}' cannot be its own parent", task.id);
                }
                let parent_run_id: Option<String> = tx
                    .query_row(
                        "SELECT run_id FROM tasks WHERE id = ?1",
                        params![parent_id],
                        |r| r.get(0),
                    )
                    .optional()
                    .with_context(|| format!("checking parent task '{parent_id}'"))?;
                let Some(parent_run_id) = parent_run_id else {
                    bail!("parent task '{parent_id}' not found");
                };
                if parent_run_id != task.run_id {
                    bail!(
                        "parent task '{parent_id}' belongs to run '{parent_run_id}', not '{}'",
                        task.run_id
                    );
                }
            }

            let mut all_deps_completed = true;
            for dep in &task.deps {
                validate_store_identifier("dependency id", dep)?;
                if dep == &task.id {
                    bail!("task '{}' cannot depend on itself", task.id);
                }
                let dep_row: Option<(String, String)> = tx
                    .query_row(
                        "SELECT run_id, status FROM tasks WHERE id = ?1",
                        params![dep],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .optional()
                    .with_context(|| format!("checking dependency '{dep}'"))?;
                let Some((dep_run_id, dep_status)) = dep_row else {
                    bail!("dependency task '{dep}' not found");
                };
                if dep_run_id != task.run_id {
                    bail!(
                        "dependency task '{dep}' belongs to run '{dep_run_id}', not '{}'",
                        task.run_id
                    );
                }
                if dep_status != "completed" {
                    all_deps_completed = false;
                }
            }

            let status = if task.deps.is_empty() || all_deps_completed {
                "ready"
            } else {
                "pending"
            };
            let deps_json = serde_json::to_string(&task.deps).context("serializing task deps")?;

            tx.execute(
                "INSERT INTO tasks (id, run_id, name, spec, deps_json, status, owner_dispatch_id, lease_expires_at, summary, updated_at, parent_task_id, role, verify_cmd, spec_file)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, NULL, NULL, NULL, ?7, ?8, ?9, ?10, ?11)",
                params![
                    &task.id,
                    &task.run_id,
                    trimmed_name,
                    &task.spec,
                    &deps_json,
                    status,
                    now,
                    task.parent_task_id.as_deref(),
                    task.role.as_deref(),
                    task.verify_cmd.as_deref(),
                    task.spec_file.as_deref()
                ],
            )
            .with_context(|| format!("creating task '{}' in run '{}'", task.id, task.run_id))?;

            created.push(TaskRecord {
                id: task.id.clone(),
                run_id: task.run_id.clone(),
                name: trimmed_name.to_string(),
                spec: task.spec.clone(),
                deps: task.deps.clone(),
                status: status.to_string(),
                owner_dispatch_id: None,
                lease_expires_at: None,
                summary: None,
                updated_at: now,
                parent_task_id: task.parent_task_id.clone(),
                role: task.role.clone(),
                verify_cmd: task.verify_cmd.clone(),
                spec_file: task.spec_file.clone(),
            });
        }

        tx.commit()
            .context("committing create_tasks_batch_atomic")?;
        Ok(created)
    }

    pub fn get_task(&self, task_id: &str) -> Result<Option<TaskRecord>> {
        let conn = self.lock()?;
        conn.query_row(
            "SELECT id, run_id, name, spec, deps_json, status, owner_dispatch_id, lease_expires_at, summary, updated_at, parent_task_id, role, verify_cmd, spec_file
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
            "SELECT id, run_id, name, spec, deps_json, status, owner_dispatch_id, lease_expires_at, summary, updated_at, parent_task_id, role, verify_cmd, spec_file
             FROM tasks
             WHERE run_id = ?1
             ORDER BY updated_at ASC, id ASC",
        )?;
        let rows = stmt
            .query_map(params![run_id], row_to_task)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Atomic single-owner initial execution lease acquisition.
    /// Rejects acquisition if another dispatch holds an active lease OR if an unresolved
    /// decision gate applies to the task or its run.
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
                     OR (status = 'running' AND (lease_expires_at IS NULL OR lease_expires_at <= ?3))
                   )
                   AND NOT EXISTS (
                        SELECT 1 FROM decision_gates g
                        WHERE g.run_id = tasks.run_id
                          AND (g.task_id IS NULL OR g.task_id = tasks.id)
                          AND g.resolution IS NULL
                   )",
                params![dispatch_id, expires_at, now, task_id],
            )
            .context("executing atomic lease claim")?;

        tx.commit().context("committing lease claim")?;
        Ok(updated == 1)
    }

    /// Renews an active lease owned by `dispatch_id`.
    /// Returns `Ok(false)` if the lease expired or belongs to another owner.
    pub fn renew_task_lease(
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
            .context("starting lease renewal transaction")?;

        let updated = tx
            .execute(
                "UPDATE tasks
                 SET lease_expires_at = ?1,
                     updated_at = ?2
                 WHERE id = ?3
                   AND status = 'running'
                   AND owner_dispatch_id = ?4
                   AND lease_expires_at IS NOT NULL
                   AND lease_expires_at > ?2",
                params![expires_at, now, task_id, dispatch_id],
            )
            .context("executing lease renewal")?;

        tx.commit().context("committing lease renewal")?;
        Ok(updated == 1)
    }

    /// Releases a lease back to `ready` only if still owned by `dispatch_id` (used for spawn rollback).
    pub fn release_task_lease_if_owner(&self, task_id: &str, dispatch_id: &str) -> Result<bool> {
        let now = now_secs();
        let mut conn = self.lock()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .context("starting lease release transaction")?;

        let updated = tx
            .execute(
                "UPDATE tasks
                 SET status = 'ready',
                     owner_dispatch_id = NULL,
                     lease_expires_at = NULL,
                     updated_at = ?1
                 WHERE id = ?2
                   AND status = 'running'
                   AND owner_dispatch_id = ?3",
                params![now, task_id, dispatch_id],
            )
            .context("releasing task lease")?;

        tx.commit().context("committing lease release")?;
        Ok(updated == 1)
    }

    pub fn record_dispatch(&self, dispatch: &DispatchRecord) -> Result<()> {
        let conn = self.lock()?;
        conn.execute(
            "INSERT INTO dispatches (id, task_id, pane_id, profile, worktree_path, branch, status, started_at, finished_at, parent_dispatch_id, access_mode)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
             ON CONFLICT(id) DO UPDATE SET
                pane_id = COALESCE(excluded.pane_id, dispatches.pane_id),
                worktree_path = COALESCE(excluded.worktree_path, dispatches.worktree_path),
                branch = COALESCE(excluded.branch, dispatches.branch),
                status = excluded.status,
                finished_at = COALESCE(excluded.finished_at, dispatches.finished_at),
                parent_dispatch_id = COALESCE(excluded.parent_dispatch_id, dispatches.parent_dispatch_id),
                access_mode = COALESCE(excluded.access_mode, dispatches.access_mode)",
            params![
                dispatch.id,
                dispatch.task_id,
                dispatch.pane_id,
                dispatch.profile,
                dispatch.worktree_path,
                dispatch.branch,
                dispatch.status,
                dispatch.started_at,
                dispatch.finished_at,
                dispatch.parent_dispatch_id,
                dispatch.access_mode
            ],
        )
        .with_context(|| format!("recording dispatch '{}'", dispatch.id))?;
        Ok(())
    }

    pub fn get_dispatch(&self, dispatch_id: &str) -> Result<Option<DispatchRecord>> {
        let conn = self.lock()?;
        conn.query_row(
            "SELECT id, task_id, pane_id, profile, worktree_path, branch, status, started_at, finished_at, parent_dispatch_id, access_mode
             FROM dispatches
             WHERE id = ?1",
            params![dispatch_id],
            row_to_dispatch,
        )
        .optional()
        .context("fetching dispatch")
    }

    pub fn update_dispatch_status(&self, dispatch_id: &str, status: &str) -> Result<bool> {
        let is_terminal = matches!(status, "completed" | "failed" | "stopped" | "released");
        let conn = self.lock()?;
        let changed = if is_terminal {
            let now = now_secs();
            conn.execute(
                "UPDATE dispatches
                 SET status = ?1, finished_at = ?2
                 WHERE id = ?3",
                params![status, now, dispatch_id],
            )
        } else {
            conn.execute(
                "UPDATE dispatches
                 SET status = ?1
                 WHERE id = ?2",
                params![status, dispatch_id],
            )
        }
        .with_context(|| format!("updating dispatch '{dispatch_id}' status"))?;
        Ok(changed == 1)
    }

    pub fn list_dispatches(&self, run_id: &str) -> Result<Vec<DispatchRecord>> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare(
            "SELECT d.id, d.task_id, d.pane_id, d.profile, d.worktree_path, d.branch, d.status, d.started_at, d.finished_at, d.parent_dispatch_id, d.access_mode
             FROM dispatches d
             INNER JOIN tasks t ON d.task_id = t.id
             WHERE t.run_id = ?1
             ORDER BY d.started_at ASC, d.id ASC",
        )?;
        let rows = stmt
            .query_map(params![run_id], row_to_dispatch)?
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

        let row: Option<(String, String, Option<String>, Option<i64>)> = tx
            .query_row(
                "SELECT run_id, status, owner_dispatch_id, lease_expires_at FROM tasks WHERE id = ?1",
                params![task_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()
            .context("loading task for settlement")?;

        let Some((run_id, current_status, owner_dispatch_id, lease_expires_at)) = row else {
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
        let Some(exp) = lease_expires_at else {
            bail!("task '{task_id}' lease expiry is missing");
        };
        if exp <= now {
            bail!("dispatch '{dispatch_id}' lease for task '{task_id}' has expired");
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
            .query_map(params![run_id], row_to_message)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Atomically verifies `reply_to` is an unconsumed `ask` message belonging to `run_id`,
    /// verifies any supplied `task_id` matches the ask's `task_id` (or inherits it when `None`),
    /// marks the ask consumed, and inserts the reply.
    pub fn reply_to_ask_atomic(
        &self,
        run_id: &str,
        task_id: Option<&str>,
        reply_to: i64,
        body: &str,
    ) -> Result<i64> {
        let now = now_secs();
        let mut conn = self.lock()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .context("starting reply transaction")?;

        let ask_task_id: Option<Option<String>> = tx
            .query_row(
                "SELECT task_id FROM messages WHERE id = ?1 AND run_id = ?2 AND kind = 'ask' AND consumed = 0",
                params![reply_to, run_id],
                |row| row.get(0),
            )
            .optional()
            .context("looking up ask message")?;

        let Some(resolved_task_id) = ask_task_id else {
            bail!(
                "ask message #{reply_to} not found, belongs to another run, or is already consumed"
            );
        };

        if let Some(supplied) = task_id
            && resolved_task_id.as_deref() != Some(supplied)
        {
            bail!(
                "invalid task_id '{supplied}' for ask message #{reply_to} (expected {:?})",
                resolved_task_id
            );
        }

        let consumed = tx
            .execute(
                "UPDATE messages
                 SET consumed = 1
                 WHERE id = ?1 AND run_id = ?2 AND kind = 'ask' AND consumed = 0",
                params![reply_to, run_id],
            )
            .context("consuming ask message")?;
        if consumed != 1 {
            bail!(
                "ask message #{reply_to} not found, belongs to another run, or is already consumed"
            );
        }

        tx.execute(
            "INSERT INTO messages (run_id, task_id, kind, body, options_json, reply_to, consumed, created_at)
             VALUES (?1, ?2, 'reply', ?3, NULL, ?4, 0, ?5)",
            params![run_id, resolved_task_id.as_deref(), body, reply_to, now],
        )
        .context("inserting reply message")?;
        let id = tx.last_insert_rowid();
        tx.commit().context("committing reply transaction")?;
        Ok(id)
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

        if !gate.options.is_empty() && !gate.options.iter().any(|o| o == resolution) {
            bail!(
                "decision gate '{id}' resolution '{resolution}' is not one of the declared options"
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

    /// Reads all five orchestration collections in a single consistent SQLite transaction.
    #[allow(clippy::type_complexity)]
    pub fn orch_snapshot(
        &self,
    ) -> Result<(
        Vec<RunRecord>,
        Vec<TaskRecord>,
        Vec<DispatchRecord>,
        Vec<MessageRecord>,
        Vec<DecisionGateRecord>,
    )> {
        let mut conn = self.lock()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Deferred)
            .context("starting orch_snapshot transaction")?;

        let runs = {
            let mut stmt = tx.prepare(
                "SELECT id, name, objective, status, created_at
                 FROM runs
                 ORDER BY created_at DESC, id ASC",
            )?;
            stmt.query_map([], |row| {
                Ok(RunRecord {
                    id: row.get(0)?,
                    name: row.get(1)?,
                    objective: row.get(2)?,
                    status: row.get(3)?,
                    created_at: row.get(4)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?
        };

        let tasks = {
            let mut stmt = tx.prepare(
                "SELECT id, run_id, name, spec, deps_json, status, owner_dispatch_id, lease_expires_at, summary, updated_at, parent_task_id, role, verify_cmd, spec_file
                 FROM tasks
                 ORDER BY updated_at ASC, id ASC",
            )?;
            stmt.query_map([], row_to_task)?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };

        let dispatches = {
            let mut stmt = tx.prepare(
                "SELECT id, task_id, pane_id, profile, worktree_path, branch, status, started_at, finished_at, parent_dispatch_id, access_mode
                 FROM dispatches
                 ORDER BY started_at ASC, id ASC",
            )?;
            stmt.query_map([], row_to_dispatch)?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };

        let messages = {
            let mut stmt = tx.prepare(
                "SELECT id, run_id, task_id, kind, body, options_json, reply_to, consumed, created_at
                 FROM messages
                 ORDER BY id ASC",
            )?;
            stmt.query_map([], row_to_message)?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };

        let gates = {
            let mut stmt = tx.prepare(
                "SELECT id, run_id, task_id, question, options_json, resolution, resolved_at, created_at
                 FROM decision_gates
                 ORDER BY created_at ASC, id ASC",
            )?;
            stmt.query_map([], row_to_gate)?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };

        tx.commit()
            .context("committing orch_snapshot transaction")?;
        Ok((runs, tasks, dispatches, messages, gates))
    }

    // ---------------------------------------------------------------------
    // Bot runs & Review comments
    // ---------------------------------------------------------------------

    pub fn claim_bot_run(
        &self,
        bot_name: &str,
        trigger: &str,
        slot_key: Option<&str>,
    ) -> Result<Option<i64>> {
        let now = now_secs();
        let mut conn = self.lock()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .context("starting claim_bot_run transaction")?;
        let changed = tx
            .execute(
                "INSERT OR IGNORE INTO bot_runs (bot_name, trigger, slot_key, status, pane_id, summary, started_at, finished_at)
                 VALUES (?1, ?2, ?3, 'running', NULL, NULL, ?4, NULL)",
                params![bot_name, trigger, slot_key, now],
            )
            .with_context(|| format!("claiming bot run for '{bot_name}'"))?;
        if changed == 0 {
            tx.rollback().ok();
            return Ok(None);
        }
        let id = tx.last_insert_rowid();
        tx.commit().context("committing claim_bot_run")?;
        Ok(Some(id))
    }

    pub fn finish_bot_run(
        &self,
        id: i64,
        status: &str,
        pane_id: Option<&str>,
        summary: Option<&str>,
    ) -> Result<()> {
        let finished_at = if status == "running" {
            None
        } else {
            Some(now_secs())
        };
        let conn = self.lock()?;
        let changed = conn
            .execute(
                "UPDATE bot_runs
                 SET status = ?1,
                     pane_id = COALESCE(?2, pane_id),
                     summary = COALESCE(?3, summary),
                     finished_at = ?4
                 WHERE id = ?5",
                params![status, pane_id, summary, finished_at, id],
            )
            .with_context(|| format!("finishing bot run #{id}"))?;
        if changed == 0 {
            bail!("bot run #{id} not found");
        }
        Ok(())
    }

    pub fn list_bot_runs(&self, bot_name: Option<&str>, limit: usize) -> Result<Vec<BotRunRecord>> {
        let clamped = limit.clamp(1, 200) as i64;
        let conn = self.lock()?;
        let rows = if let Some(name) = bot_name {
            let mut stmt = conn.prepare(
                "SELECT id, bot_name, trigger, slot_key, status, pane_id, summary, started_at, finished_at
                 FROM bot_runs
                 WHERE bot_name = ?1
                 ORDER BY id DESC
                 LIMIT ?2",
            )?;
            stmt.query_map(params![name, clamped], row_to_bot_run)?
                .collect::<rusqlite::Result<Vec<_>>>()?
        } else {
            let mut stmt = conn.prepare(
                "SELECT id, bot_name, trigger, slot_key, status, pane_id, summary, started_at, finished_at
                 FROM bot_runs
                 ORDER BY id DESC
                 LIMIT ?1",
            )?;
            stmt.query_map(params![clamped], row_to_bot_run)?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        Ok(rows)
    }

    pub fn add_review_comment(
        &self,
        dispatch_id: &str,
        file_path: &str,
        line_num: Option<i64>,
        severity: &str,
        body: &str,
    ) -> Result<ReviewCommentRecord> {
        let now = now_secs();
        let conn = self.lock()?;
        conn.execute(
            "INSERT INTO review_comments (dispatch_id, file_path, line_num, severity, body, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![dispatch_id, file_path, line_num, severity, body, now],
        )
        .with_context(|| format!("adding review comment for dispatch '{dispatch_id}'"))?;
        let id = conn.last_insert_rowid();
        Ok(ReviewCommentRecord {
            id,
            dispatch_id: dispatch_id.to_string(),
            file_path: file_path.to_string(),
            line_num,
            severity: severity.to_string(),
            body: body.to_string(),
            created_at: now,
        })
    }

    pub fn list_review_comments(&self, dispatch_id: &str) -> Result<Vec<ReviewCommentRecord>> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare(
            "SELECT id, dispatch_id, file_path, line_num, severity, body, created_at
             FROM review_comments
             WHERE dispatch_id = ?1
             ORDER BY id ASC",
        )?;
        let rows = stmt
            .query_map(params![dispatch_id], |row| {
                Ok(ReviewCommentRecord {
                    id: row.get(0)?,
                    dispatch_id: row.get(1)?,
                    file_path: row.get(2)?,
                    line_num: row.get(3)?,
                    severity: row.get(4)?,
                    body: row.get(5)?,
                    created_at: row.get(6)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }
}

fn validate_store_identifier(label: &str, name: &str) -> Result<()> {
    let bytes = name.as_bytes();
    if bytes.is_empty() || bytes.len() > 64 {
        bail!(
            "invalid {label} '{name}': must be 1..=64 ASCII characters (got len {})",
            bytes.len()
        );
    }
    if !bytes[0].is_ascii_alphanumeric() {
        bail!("invalid {label} '{name}': must start with an ASCII letter or digit");
    }
    if name.contains("..") {
        bail!("invalid {label} '{name}': must not contain '..'");
    }
    for &b in bytes {
        let ok = b.is_ascii_alphanumeric() || b == b'.' || b == b'_' || b == b'-';
        if !ok {
            bail!("invalid {label} '{name}': contains disallowed character");
        }
    }
    Ok(())
}

fn row_to_bot_run(row: &rusqlite::Row<'_>) -> rusqlite::Result<BotRunRecord> {
    Ok(BotRunRecord {
        id: row.get(0)?,
        bot_name: row.get(1)?,
        trigger: row.get(2)?,
        slot_key: row.get(3)?,
        status: row.get(4)?,
        pane_id: row.get(5)?,
        summary: row.get(6)?,
        started_at: row.get(7)?,
        finished_at: row.get(8)?,
    })
}

fn row_to_dispatch(row: &rusqlite::Row<'_>) -> rusqlite::Result<DispatchRecord> {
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
        parent_dispatch_id: row.get(9)?,
        access_mode: row.get(10)?,
    })
}

fn row_to_message(row: &rusqlite::Row<'_>) -> rusqlite::Result<MessageRecord> {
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
        parent_task_id: row.get(10)?,
        role: row.get(11)?,
        verify_cmd: row.get(12)?,
        spec_file: row.get(13)?,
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

        // Same-owner initial claim is rejected (must use renew_task_lease explicitly).
        assert!(
            !store
                .claim_task_lease("task-ready", "disp-1", 60)
                .expect("duplicate initial claim rejected")
        );

        // Current lease owner may renew its active lease via renew_task_lease.
        assert!(
            store
                .renew_task_lease("task-ready", "disp-1", 120)
                .expect("owner renewal")
        );

        // Release and re-expire to verify takeover after expiry.
        assert!(
            store
                .release_task_lease_if_owner("task-ready", "disp-1")
                .expect("release lease")
        );
        assert!(
            store
                .claim_task_lease("task-ready", "disp-1", -5)
                .expect("claim expired lease")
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
                parent_dispatch_id: None,
                access_mode: None,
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
                parent_dispatch_id: None,
                access_mode: None,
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

    #[test]
    fn test_expired_lease_cannot_settle_task() {
        let store = Store::open_in_memory().unwrap();
        store.create_run("r-exp", "Exp", "obj").unwrap();
        store.create_task("t-exp", "r-exp", "T", "s", &[]).unwrap();
        assert!(store.claim_task_lease("t-exp", "d-1", -1).unwrap());
        assert!(
            store
                .settle_task_done("t-exp", "d-1", true, "late")
                .is_err()
        );
        assert_eq!(store.get_task("t-exp").unwrap().unwrap().status, "running");
    }

    #[test]
    fn test_unresolved_decision_gate_blocks_lease_claim() {
        let store = Store::open_in_memory().unwrap();
        store.create_run("r-g", "Gate", "obj").unwrap();
        store.create_task("t-g", "r-g", "T", "s", &[]).unwrap();
        store
            .create_gate("g-block", "r-g", Some("t-g"), "Approve?", &["yes".into()])
            .unwrap();
        assert!(!store.claim_task_lease("t-g", "d-g1", 60).unwrap());
        store.resolve_gate("g-block", "yes").unwrap();
        assert!(store.claim_task_lease("t-g", "d-g1", 60).unwrap());
    }

    #[test]
    fn test_create_task_with_completed_dep_starts_ready_and_rejects_invalid_dep() {
        let store = Store::open_in_memory().unwrap();
        store.create_run("r-1", "One", "obj").unwrap();
        store.create_run("r-2", "Two", "obj").unwrap();
        store
            .create_task("t-done", "r-1", "Done", "s", &[])
            .unwrap();
        assert!(store.claim_task_lease("t-done", "d-1", 60).unwrap());
        store.settle_task_done("t-done", "d-1", true, "ok").unwrap();

        let next = store
            .create_task("t-next", "r-1", "Next", "s", &["t-done".into()])
            .unwrap();
        assert_eq!(next.status, "ready");
        assert!(
            store
                .create_task("t-self", "r-1", "Self", "s", &["t-self".into()])
                .is_err()
        );
        assert!(
            store
                .create_task("t-miss", "r-1", "Miss", "s", &["nope".into()])
                .is_err()
        );
        assert!(
            store
                .create_task("t-cross", "r-2", "Cross", "s", &["t-done".into()])
                .is_err()
        );
    }

    #[test]
    fn test_atomic_usage_scan_rejects_stale_offset_without_double_count() {
        let store = Store::open_in_memory().unwrap();
        let deltas = vec![("2026-12-28".to_string(), 100, 20, 5, 1)];
        assert!(
            store
                .commit_usage_scan_atomic("f.jsonl", 0, 512, 10, "codex", "codex", &deltas)
                .unwrap()
        );
        // Competing scanner with stale offset 0 MUST be rejected without adding deltas again.
        assert!(
            !store
                .commit_usage_scan_atomic("f.jsonl", 0, 512, 10, "codex", "codex", &deltas)
                .unwrap()
        );
        let daily = store.list_usage_daily(7).unwrap();
        assert_eq!(daily.len(), 1);
        assert_eq!(daily[0].input_tokens, 100);
        assert_eq!(daily[0].output_tokens, 20);
    }

    #[test]
    fn test_reset_usage_clears_checkpoints_and_daily_rows() {
        let store = Store::open_in_memory().unwrap();
        let today = Utc::now().format("%Y-%m-%d").to_string();
        let deltas = vec![(today.clone(), 250, 75, 30, 10)];

        assert!(
            store
                .commit_usage_scan_atomic("session.jsonl", 0, 1024, 42, "codex", "codex", &deltas)
                .unwrap()
        );
        assert!(store.get_checkpoint("session.jsonl").unwrap().is_some());
        assert_eq!(store.list_usage_daily(7).unwrap().len(), 1);

        // Reset clears both tables atomically.
        store.reset_usage().unwrap();
        assert!(store.get_checkpoint("session.jsonl").unwrap().is_none());
        assert!(store.list_usage_daily(7).unwrap().is_empty());

        // Subsequent scan can restart from byte 0 without hitting stale checkpoint conflict.
        assert!(
            store
                .commit_usage_scan_atomic("session.jsonl", 0, 1024, 42, "codex", "codex", &deltas)
                .unwrap()
        );
        let daily = store.list_usage_daily(7).unwrap();
        assert_eq!(daily.len(), 1);
        assert_eq!(daily[0].input_tokens, 250);
        assert_eq!(daily[0].output_tokens, 75);
    }

    #[test]
    fn test_pane_identity_change_clears_stale_session_file() {
        let store = Store::open_in_memory().unwrap();

        // Initial Claude session maps mapped-a.jsonl.
        store
            .ingest_hook_atomic(
                Some("pane-1"),
                Some("claude-work"),
                Some("claude"),
                Some("/repo"),
                Some("working"),
                None,
                Some("mapped-a.jsonl"),
                Some("PreToolUse"),
                "{}",
            )
            .unwrap();

        // Same profile/provider without session_file preserves mapped-a.jsonl.
        store
            .upsert_pane_state(
                "pane-1",
                Some("claude-work"),
                Some("claude"),
                None,
                "idle",
                None,
                None,
            )
            .unwrap();
        let st1 = store
            .list_pane_states()
            .unwrap()
            .into_iter()
            .find(|s| s.pane_id == "pane-1")
            .unwrap();
        assert_eq!(st1.session_file.as_deref(), Some("mapped-a.jsonl"));

        // Reused pane changes to codex without session_file -> clears stale session_file to None.
        store
            .ingest_hook_atomic(
                Some("pane-1"),
                Some("codex-plus"),
                Some("codex"),
                Some("/repo"),
                Some("working"),
                None,
                None,
                Some("Start"),
                "{}",
            )
            .unwrap();
        let st2 = store
            .list_pane_states()
            .unwrap()
            .into_iter()
            .find(|s| s.pane_id == "pane-1")
            .unwrap();
        assert_eq!(st2.profile.as_deref(), Some("codex-plus"));
        assert_eq!(st2.provider.as_deref(), Some("codex"));
        assert_eq!(st2.session_file, None);

        // Same-profile update with None/None identity preserves new session_file if set.
        store
            .upsert_pane_state(
                "pane-1",
                Some("codex-plus"),
                Some("codex"),
                None,
                "waiting_approval",
                None,
                Some("mapped-b.jsonl"),
            )
            .unwrap();
        store
            .upsert_pane_state("pane-1", None, None, None, "working", None, None)
            .unwrap();
        let st3 = store
            .list_pane_states()
            .unwrap()
            .into_iter()
            .find(|s| s.pane_id == "pane-1")
            .unwrap();
        assert_eq!(st3.session_file.as_deref(), Some("mapped-b.jsonl"));
    }

    #[test]
    fn test_reply_to_ask_atomic_verifies_and_inherits_task_id() {
        let store = Store::open_in_memory().unwrap();
        store.create_run("r-msg", "MsgRun", "obj").unwrap();
        store
            .create_task("t-1", "r-msg", "Task 1", "spec", &[])
            .unwrap();
        store
            .create_task("t-2", "r-msg", "Task 2", "spec", &[])
            .unwrap();

        let ask_id = store
            .post_message("r-msg", Some("t-1"), "ask", "Which port?", None, None)
            .unwrap();

        // Mismatched task_id is rejected without consuming the ask.
        assert!(
            store
                .reply_to_ask_atomic("r-msg", Some("t-2"), ask_id, "7420")
                .is_err()
        );
        let unconsumed = store.list_messages("r-msg", true).unwrap();
        assert_eq!(unconsumed.len(), 1);
        assert_eq!(unconsumed[0].id, ask_id);

        // Passing None inherits ask's task_id ("t-1").
        let reply_id = store
            .reply_to_ask_atomic("r-msg", None, ask_id, "7420")
            .unwrap();
        let all = store.list_messages("r-msg", false).unwrap();
        let reply = all.into_iter().find(|m| m.id == reply_id).unwrap();
        assert_eq!(reply.task_id.as_deref(), Some("t-1"));
        assert_eq!(reply.reply_to, Some(ask_id));

        // Run-level ask (task_id = None) also rejects non-None supplied task_id.
        let run_ask = store
            .post_message("r-msg", None, "ask", "Global question?", None, None)
            .unwrap();
        assert!(
            store
                .reply_to_ask_atomic("r-msg", Some("t-1"), run_ask, "yes")
                .is_err()
        );
        let run_reply = store
            .reply_to_ask_atomic("r-msg", None, run_ask, "yes")
            .unwrap();
        let all2 = store.list_messages("r-msg", false).unwrap();
        let rr = all2.into_iter().find(|m| m.id == run_reply).unwrap();
        assert_eq!(rr.task_id, None);
    }

    #[test]
    fn test_decision_gate_rejects_undeclared_option() {
        let store = Store::open_in_memory().unwrap();
        store.create_run("r-opt", "OptRun", "obj").unwrap();
        store
            .create_gate(
                "g-opt",
                "r-opt",
                None,
                "Choose strategy?",
                &["fast".into(), "safe".into()],
            )
            .unwrap();

        assert!(store.resolve_gate("g-opt", "yolo").is_err());
        let g = store.list_gates("r-opt").unwrap();
        assert_eq!(g[0].resolution, None);

        let resolved = store.resolve_gate("g-opt", "safe").unwrap();
        assert_eq!(resolved.resolution.as_deref(), Some("safe"));
    }

    #[test]
    fn test_orch_snapshot_returns_consistent_collections() {
        let store = Store::open_in_memory().unwrap();
        store.create_run("r-snap", "Snap", "obj").unwrap();
        store
            .create_task("t-snap", "r-snap", "T", "spec", &[])
            .unwrap();
        store.claim_task_lease("t-snap", "d-snap", 60).unwrap();
        store
            .record_dispatch(&DispatchRecord {
                id: "d-snap".into(),
                task_id: "t-snap".into(),
                pane_id: Some("9".into()),
                profile: "codex".into(),
                worktree_path: None,
                branch: None,
                status: "running".into(),
                started_at: now_secs(),
                finished_at: None,
                parent_dispatch_id: None,
                access_mode: None,
            })
            .unwrap();
        store
            .post_message("r-snap", Some("t-snap"), "ask", "Ready?", None, None)
            .unwrap();
        store
            .create_gate("g-snap", "r-snap", Some("t-snap"), "Ship?", &["yes".into()])
            .unwrap();

        let (runs, tasks, dispatches, messages, gates) = store.orch_snapshot().unwrap();
        assert_eq!(runs.len(), 1);
        assert_eq!(tasks.len(), 1);
        assert_eq!(dispatches.len(), 1);
        assert_eq!(messages.len(), 1);
        assert_eq!(gates.len(), 1);
    }

    #[test]
    fn test_v02_legacy_db_migration_preserves_data_and_adds_columns() {
        let tmp = std::env::temp_dir().join(format!("t0-store-mig-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&tmp);

        {
            let conn = Connection::open(&tmp).unwrap();
            conn.execute_batch(
                r#"
                CREATE TABLE runs (
                    id TEXT PRIMARY KEY,
                    name TEXT NOT NULL,
                    objective TEXT NOT NULL,
                    status TEXT NOT NULL,
                    created_at INTEGER NOT NULL
                );
                CREATE TABLE tasks (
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
                CREATE TABLE dispatches (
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
                INSERT INTO runs (id, name, objective, status, created_at)
                VALUES ('run-v2', 'Legacy', 'Upgrade cleanly', 'active', 100);
                INSERT INTO tasks (id, run_id, name, spec, deps_json, status, owner_dispatch_id, lease_expires_at, summary, updated_at)
                VALUES ('task-v2', 'run-v2', 'OldTask', 'Spec', '[]', 'running', 'disp-v2', 9999999999, NULL, 100);
                INSERT INTO dispatches (id, task_id, pane_id, profile, worktree_path, branch, status, started_at, finished_at)
                VALUES ('disp-v2', 'task-v2', '4', 'claude', NULL, NULL, 'running', 100, NULL);
                "#,
            )
            .unwrap();
        }

        // Re-open through Store::open (twice to verify idempotency).
        let store = Store::open(&tmp).unwrap();
        drop(store);
        let store = Store::open(&tmp).unwrap();

        let task = store.get_task("task-v2").unwrap().unwrap();
        assert_eq!(task.name, "OldTask");
        assert_eq!(task.parent_task_id, None);
        assert_eq!(task.role, None);
        assert_eq!(task.verify_cmd, None);
        assert_eq!(task.spec_file, None);

        let dispatch = store.get_dispatch("disp-v2").unwrap().unwrap();
        assert_eq!(dispatch.profile, "claude");
        assert_eq!(dispatch.parent_dispatch_id, None);
        assert_eq!(dispatch.access_mode, None);

        assert!(
            store
                .update_dispatch_status("disp-v2", "completed")
                .unwrap()
        );
        let finished = store.get_dispatch("disp-v2").unwrap().unwrap();
        assert_eq!(finished.status, "completed");
        assert!(finished.finished_at.is_some());

        drop(store);
        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn test_create_task_extended_parent_validation_cross_run_and_same_run() {
        let store = Store::open_in_memory().unwrap();
        store.create_run("r-a", "Run A", "obj").unwrap();
        store.create_run("r-b", "Run B", "obj").unwrap();

        let parent = store
            .create_task_extended(
                "t-parent",
                "r-a",
                "Parent",
                "spec",
                &[],
                None,
                Some("planner"),
                Some("cargo test"),
                Some("specs/p.md"),
            )
            .unwrap();
        assert_eq!(parent.role.as_deref(), Some("planner"));
        assert_eq!(parent.verify_cmd.as_deref(), Some("cargo test"));
        assert_eq!(parent.spec_file.as_deref(), Some("specs/p.md"));

        // Same-run parent accepted.
        let child = store
            .create_task_extended(
                "t-child",
                "r-a",
                "Child",
                "subspec",
                &[],
                Some("t-parent"),
                Some("worker"),
                None,
                None,
            )
            .unwrap();
        assert_eq!(child.parent_task_id.as_deref(), Some("t-parent"));

        // Cross-run parent rejected.
        assert!(
            store
                .create_task_extended(
                    "t-cross-parent",
                    "r-b",
                    "Cross",
                    "spec",
                    &[],
                    Some("t-parent"),
                    None,
                    None,
                    None,
                )
                .is_err()
        );

        // Missing or self parent rejected.
        assert!(
            store
                .create_task_extended(
                    "t-missing-parent",
                    "r-a",
                    "Missing",
                    "spec",
                    &[],
                    Some("does-not-exist"),
                    None,
                    None,
                    None,
                )
                .is_err()
        );
        assert!(
            store
                .create_task_extended(
                    "t-self-parent",
                    "r-a",
                    "Self",
                    "spec",
                    &[],
                    Some("t-self-parent"),
                    None,
                    None,
                    None,
                )
                .is_err()
        );
    }

    #[test]
    fn test_claim_bot_run_dedupes_cron_slot_atomically() {
        let store = Store::open_in_memory().unwrap();

        let first = store
            .claim_bot_run("triage", "cron", Some("2026-12-28T11:30"))
            .unwrap()
            .expect("first slot claim succeeds");
        let dup = store
            .claim_bot_run("triage", "cron", Some("2026-12-28T11:30"))
            .unwrap();
        assert_eq!(
            dup, None,
            "duplicate slot_key for same bot must return None"
        );

        // Different bot can claim the same slot_key.
        let other_bot = store
            .claim_bot_run("watcher", "cron", Some("2026-12-28T11:30"))
            .unwrap();
        assert!(other_bot.is_some());

        // Manual runs with None slot_key never collide.
        let manual_1 = store.claim_bot_run("triage", "manual", None).unwrap();
        let manual_2 = store.claim_bot_run("triage", "manual", None).unwrap();
        assert!(manual_1.is_some());
        assert!(manual_2.is_some());

        let manual_1_id = manual_1.unwrap();
        store
            .finish_bot_run(
                manual_1_id,
                "running",
                Some("pane-4"),
                Some("Dispatched to pane"),
            )
            .unwrap();
        let running_runs = store.list_bot_runs(Some("triage"), 10).unwrap();
        let running_entry = running_runs.iter().find(|r| r.id == manual_1_id).unwrap();
        assert_eq!(running_entry.status, "running");
        assert_eq!(running_entry.pane_id.as_deref(), Some("pane-4"));
        assert_eq!(running_entry.finished_at, None);

        store
            .finish_bot_run(first, "completed", Some("pane-9"), Some("All green"))
            .unwrap();
        let runs = store.list_bot_runs(Some("triage"), 10).unwrap();
        assert_eq!(runs.len(), 3);
        let finished = runs.iter().find(|r| r.id == first).unwrap();
        assert_eq!(finished.status, "completed");
        assert_eq!(finished.pane_id.as_deref(), Some("pane-9"));
        assert_eq!(finished.summary.as_deref(), Some("All green"));
        assert!(finished.finished_at.is_some());
    }

    #[test]
    fn test_review_comments_round_trip() {
        let store = Store::open_in_memory().unwrap();
        let c1 = store
            .add_review_comment(
                "disp-1",
                "crates/t0-store/src/lib.rs",
                Some(42),
                "warning",
                "Use parameterized query",
            )
            .unwrap();
        let c2 = store
            .add_review_comment(
                "disp-1",
                "crates/t0-bots/src/notify.rs",
                None,
                "error",
                "Block link-local metadata IP",
            )
            .unwrap();
        store
            .add_review_comment("disp-other", "foo.rs", Some(1), "info", "Nit")
            .unwrap();

        let comments = store.list_review_comments("disp-1").unwrap();
        assert_eq!(comments, vec![c1, c2]);
        assert_eq!(comments[0].line_num, Some(42));
        assert_eq!(comments[1].line_num, None);
    }

    #[test]
    fn test_meta_get_set_roundtrip() {
        let store = Store::open_in_memory().unwrap();
        assert_eq!(store.get_meta("usage_accounting_version").unwrap(), None);

        store.set_meta("usage_accounting_version", "1").unwrap();
        assert_eq!(
            store
                .get_meta("usage_accounting_version")
                .unwrap()
                .as_deref(),
            Some("1")
        );

        store.set_meta("usage_accounting_version", "2").unwrap();
        assert_eq!(
            store
                .get_meta("usage_accounting_version")
                .unwrap()
                .as_deref(),
            Some("2")
        );
    }

    #[test]
    fn test_create_tasks_batch_atomic_rolls_back_on_error() {
        let store = Store::open_in_memory().unwrap();
        store.create_run("r-batch", "Batch", "Atomic DAG").unwrap();
        store.create_run("r-other", "Other", "Cross run").unwrap();
        store
            .create_task("t-other", "r-other", "OtherTask", "spec", &[])
            .unwrap();

        // Valid batch with intra-batch dependency and parent_task_id succeeds.
        let valid = vec![
            NewTaskInput {
                id: "t-1".into(),
                run_id: "r-batch".into(),
                name: "First".into(),
                spec: "spec 1".into(),
                deps: vec![],
                parent_task_id: None,
                role: Some("planner".into()),
                verify_cmd: None,
                spec_file: None,
            },
            NewTaskInput {
                id: "t-2".into(),
                run_id: "r-batch".into(),
                name: "Second".into(),
                spec: "spec 2".into(),
                deps: vec!["t-1".into()],
                parent_task_id: Some("t-1".into()),
                role: Some("worker".into()),
                verify_cmd: Some("cargo test".into()),
                spec_file: None,
            },
        ];
        let created = store.create_tasks_batch_atomic(&valid).unwrap();
        assert_eq!(created.len(), 2);
        assert_eq!(created[0].status, "ready");
        assert_eq!(created[1].status, "pending");

        // Invalid batch (3rd task has missing dep) MUST roll back 1st and 2nd tasks completely.
        let failing_missing_dep = vec![
            NewTaskInput {
                id: "t-rollback-1".into(),
                run_id: "r-batch".into(),
                name: "RB1".into(),
                spec: "s".into(),
                deps: vec!["t-1".into()],
                parent_task_id: None,
                role: None,
                verify_cmd: None,
                spec_file: None,
            },
            NewTaskInput {
                id: "t-rollback-2".into(),
                run_id: "r-batch".into(),
                name: "RB2".into(),
                spec: "s".into(),
                deps: vec!["t-rollback-1".into()],
                parent_task_id: None,
                role: None,
                verify_cmd: None,
                spec_file: None,
            },
            NewTaskInput {
                id: "t-rollback-3".into(),
                run_id: "r-batch".into(),
                name: "RB3".into(),
                spec: "s".into(),
                deps: vec!["does-not-exist".into()],
                parent_task_id: None,
                role: None,
                verify_cmd: None,
                spec_file: None,
            },
        ];
        assert!(
            store
                .create_tasks_batch_atomic(&failing_missing_dep)
                .is_err()
        );
        assert_eq!(store.list_tasks("r-batch").unwrap().len(), 2);
        assert!(store.get_task("t-rollback-1").unwrap().is_none());
        assert!(store.get_task("t-rollback-2").unwrap().is_none());

        // Self-dep, cross-run dep, missing run_id, and duplicate id also roll back cleanly.
        let failing_self_dep = vec![
            NewTaskInput {
                id: "t-rb-a".into(),
                run_id: "r-batch".into(),
                name: "A".into(),
                spec: "s".into(),
                deps: vec![],
                parent_task_id: None,
                role: None,
                verify_cmd: None,
                spec_file: None,
            },
            NewTaskInput {
                id: "t-rb-self".into(),
                run_id: "r-batch".into(),
                name: "Self".into(),
                spec: "s".into(),
                deps: vec!["t-rb-self".into()],
                parent_task_id: None,
                role: None,
                verify_cmd: None,
                spec_file: None,
            },
        ];
        assert!(store.create_tasks_batch_atomic(&failing_self_dep).is_err());
        assert!(store.get_task("t-rb-a").unwrap().is_none());

        let failing_cross_run = vec![NewTaskInput {
            id: "t-rb-b".into(),
            run_id: "r-batch".into(),
            name: "B".into(),
            spec: "s".into(),
            deps: vec!["t-other".into()],
            parent_task_id: None,
            role: None,
            verify_cmd: None,
            spec_file: None,
        }];
        assert!(store.create_tasks_batch_atomic(&failing_cross_run).is_err());
        assert_eq!(store.list_tasks("r-batch").unwrap().len(), 2);

        let failing_bad_run = vec![NewTaskInput {
            id: "t-bad-run".into(),
            run_id: "no-such-run".into(),
            name: "BadRun".into(),
            spec: "s".into(),
            deps: vec![],
            parent_task_id: None,
            role: None,
            verify_cmd: None,
            spec_file: None,
        }];
        assert!(store.create_tasks_batch_atomic(&failing_bad_run).is_err());

        // Inactive run and invalid batch IDs / blank names must be rejected inside BEGIN IMMEDIATE.
        store.create_run("r-done", "Done", "Inactive").unwrap();
        assert!(store.update_run_status("r-done", "completed").unwrap());
        let failing_inactive = vec![NewTaskInput {
            id: "t-inactive".into(),
            run_id: "r-done".into(),
            name: "ShouldFail".into(),
            spec: "s".into(),
            deps: vec![],
            parent_task_id: None,
            role: None,
            verify_cmd: None,
            spec_file: None,
        }];
        let err_inactive = store
            .create_tasks_batch_atomic(&failing_inactive)
            .unwrap_err();
        assert!(err_inactive.to_string().contains("conflicting run state"));
        assert!(store.list_tasks("r-done").unwrap().is_empty());

        let failing_bad_id = vec![NewTaskInput {
            id: "bad:id".into(),
            run_id: "r-batch".into(),
            name: "ValidName".into(),
            spec: "s".into(),
            deps: vec![],
            parent_task_id: None,
            role: None,
            verify_cmd: None,
            spec_file: None,
        }];
        assert!(store.create_tasks_batch_atomic(&failing_bad_id).is_err());

        let failing_blank_name = vec![NewTaskInput {
            id: "t-blank-name".into(),
            run_id: "r-batch".into(),
            name: "   \t ".into(),
            spec: "s".into(),
            deps: vec![],
            parent_task_id: None,
            role: None,
            verify_cmd: None,
            spec_file: None,
        }];
        assert!(
            store
                .create_tasks_batch_atomic(&failing_blank_name)
                .is_err()
        );
        assert!(store.get_task("t-blank-name").unwrap().is_none());
    }

    #[test]
    fn test_migrate_usage_accounting_version_atomic_and_rejects_future_version() {
        let store = Store::open_in_memory().unwrap();
        store
            .add_usage_daily("2026-12-29", "codex", "codex", 100, 50, 0, 0)
            .unwrap();
        store.set_meta("usage_accounting_version", "1").unwrap();

        // Missing/older version migrates atomically and clears stale usage data.
        assert!(store.migrate_usage_accounting_version(2).unwrap());
        assert_eq!(
            store
                .get_meta("usage_accounting_version")
                .unwrap()
                .as_deref(),
            Some("2")
        );
        assert_eq!(
            store.get_meta("usage_rebuild_complete").unwrap().as_deref(),
            Some("0")
        );
        assert!(store.list_usage_daily(30).unwrap().is_empty());

        // Same version is idempotent and leaves new usage rows intact.
        store
            .add_usage_daily("2026-12-29", "codex", "codex", 42, 10, 0, 0)
            .unwrap();
        assert!(!store.migrate_usage_accounting_version(2).unwrap());
        assert_eq!(store.list_usage_daily(30).unwrap().len(), 1);

        // Future version refuses downgrade and preserves existing usage rows.
        store.set_meta("usage_accounting_version", "3").unwrap();
        let err = store.migrate_usage_accounting_version(2).unwrap_err();
        assert!(err.to_string().contains("downgrade"));
        assert_eq!(store.list_usage_daily(30).unwrap().len(), 1);

        // Unparseable non-empty version also refuses migration cleanly.
        store.set_meta("usage_accounting_version", "vNext").unwrap();
        let bad_err = store.migrate_usage_accounting_version(2).unwrap_err();
        assert!(bad_err.to_string().contains("unparseable"));
        assert_eq!(store.list_usage_daily(30).unwrap().len(), 1);
    }

    #[test]
    fn test_record_quota_at_preserves_observed_at_and_skips_stale_or_duplicate() {
        let store = Store::open_in_memory().unwrap();
        let id1 = store
            .record_quota_at(
                "codex",
                "codex",
                "5h",
                40.0,
                None,
                "codex_jsonl",
                Some(1_000),
            )
            .unwrap();
        // Identical observation at the same timestamp must not insert a duplicate row.
        let id_dup = store
            .record_quota_at(
                "codex",
                "codex",
                "5h",
                40.0,
                None,
                "codex_jsonl",
                Some(1_000),
            )
            .unwrap();
        assert_eq!(id_dup, id1);

        // Older observation must not overwrite newer observation.
        let id_older = store
            .record_quota_at("codex", "codex", "5h", 10.0, None, "codex_jsonl", Some(900))
            .unwrap();
        assert_eq!(id_older, id1);

        let rows = store.latest_quotas().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].recorded_at, 1_000);
        assert!((rows[0].used_percent - 40.0).abs() < f64::EPSILON);

        // Newer observation advances recorded_at.
        let id2 = store
            .record_quota_at(
                "codex",
                "codex",
                "5h",
                65.0,
                None,
                "codex_jsonl",
                Some(1_500),
            )
            .unwrap();
        assert_ne!(id2, id1);
        let rows2 = store.latest_quotas().unwrap();
        assert_eq!(rows2[0].recorded_at, 1_500);
        assert!((rows2[0].used_percent - 65.0).abs() < f64::EPSILON);
    }
}
