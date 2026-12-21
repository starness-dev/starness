//! SQLite persistence store (`:memory:` or WAL file on disk) for multi-instance `starness serve`.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Mutex;

use anyhow::Context;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::TraceRecord;
use crate::blob_store::{BlobRef, StoredBlobMeta};
use crate::engine::{PersistedRaise, PersistedTimer, earliest_wall_epoch_ms};

/// Lifecycle state of a hosted statechart instance.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InstanceStatus {
    /// Non-final state with an active `invoke`, `after` timer, or delayed send in flight.
    Active,
    /// Non-final quiescent state waiting purely on external `on = [...]` events.
    Waiting,
    /// Reached a top-level `final_state` (`done == true`).
    Completed,
    /// Terminated due to a runtime execution error.
    Failed,
    /// Explicitly cancelled/stopped via `DELETE /machines/:machine/instances/:id`.
    Cancelled,
}

impl InstanceStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Waiting => "waiting",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    pub fn parse_str(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "active" | "running" => Some(Self::Active),
            "waiting" | "idle" => Some(Self::Waiting),
            "completed" | "done" => Some(Self::Completed),
            "failed" | "error" => Some(Self::Failed),
            "cancelled" | "canceled" | "stopped" => Some(Self::Cancelled),
            _ => None,
        }
    }

    /// Returns `true` when the instance will never execute further transitions (`completed`, `failed`, or `cancelled`).
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Cancelled)
    }
}

/// Durable snapshot of one statechart instance stored in SQLite and returned over HTTP.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InstanceSnapshot {
    pub machine: String,
    pub id: String,
    pub status: InstanceStatus,
    pub done: bool,
    pub active_states: Vec<String>,
    #[serde(default)]
    pub history: HashMap<String, String>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub deep_history: HashMap<String, Vec<String>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pending_timers: Vec<PersistedTimer>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pending_raises: Vec<PersistedRaise>,
    #[serde(default)]
    pub next_wake_at_epoch_ms: Option<i64>,
    pub context: Value,
    #[serde(default)]
    pub output: Value,
    #[serde(default)]
    pub error: Option<String>,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
}

/// Result of an atomic terminal-only instance purge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PurgeOutcome {
    Purged(Vec<String>),
    NotFound,
    NotTerminal,
}

/// Persistence backend trait abstracting instance snapshots, trace history, and usage accounting.
///
/// [`SqliteStore`] is the default local implementation; hosted deployments can plug in
/// Postgres, Turso/LibSQL, or remote stores via [`crate::ServeOptions::instance_store`].
pub trait InstanceStore: Send + Sync + std::fmt::Debug {
    /// Returns `:memory:`, a file path, or an implementation-defined store identifier.
    fn target(&self) -> &str;

    /// Inserts a new instance snapshot, returning `Ok(false)` if `(machine, id)` already exists.
    fn insert_new_instance(&self, snap: &InstanceSnapshot) -> anyhow::Result<bool>;

    /// Inserts or updates an instance snapshot while preserving its original `created_at_ms`.
    fn upsert_instance(&self, snap: &InstanceSnapshot) -> anyhow::Result<()>;

    /// Fetches a single instance snapshot by `(machine_id, instance_id)`.
    fn get_instance(
        &self,
        machine_id: &str,
        instance_id: &str,
    ) -> anyhow::Result<Option<InstanceSnapshot>>;

    /// Lists instances for `machine_id`, optionally filtered by `status`, newest updates first.
    fn list_instances(
        &self,
        machine_id: &str,
        status_filter: Option<InstanceStatus>,
        limit: Option<usize>,
    ) -> anyhow::Result<Vec<InstanceSnapshot>>;

    /// Counts instances grouped by `status` for `machine_id`.
    fn count_instances_by_status(
        &self,
        machine_id: &str,
    ) -> anyhow::Result<HashMap<String, usize>>;

    /// Lists all non-terminal (`active` or `waiting`) instances across all machines for startup rehydration.
    fn list_resumable_instances(&self) -> anyhow::Result<Vec<InstanceSnapshot>>;

    /// Returns the earliest pending `next_wake_at_epoch_ms` across non-terminal instances, or `None`.
    fn earliest_next_wake_at_epoch_ms(&self) -> anyhow::Result<Option<i64>>;

    /// Lists up to `limit` `(machine_id, instance_id)` pairs for non-terminal instances with a
    /// `next_wake_at_epoch_ms <= now_epoch_ms`, ordered earliest first.
    fn list_due_instances(
        &self,
        now_epoch_ms: i64,
        limit: usize,
    ) -> anyhow::Result<Vec<(String, String)>>;

    /// Lists up to `limit` due `(machine_id, instance_id, next_wake_at_epoch_ms)` rows restricted to
    /// `machine_ids`, optionally resuming after the keyset cursor `(due_ms, machine_id, instance_id)`.
    fn list_due_instances_for_machines(
        &self,
        now_epoch_ms: i64,
        machine_ids: &[String],
        after: Option<(i64, &str, &str)>,
        limit: usize,
    ) -> anyhow::Result<Vec<(String, String, i64)>> {
        let _ = (machine_ids, after);
        Ok(self
            .list_due_instances(now_epoch_ms, limit)?
            .into_iter()
            .filter(|(m, _)| machine_ids.is_empty() || machine_ids.iter().any(|x| x == m))
            .map(|(m, id)| (m, id, now_epoch_ms))
            .collect())
    }

    /// Deletes an instance and its persisted trace/usage records.
    fn delete_instance(&self, machine_id: &str, instance_id: &str) -> anyhow::Result<bool>;

    /// Appends one or more [`TraceRecord`]s for `(machine_id, instance_id)`.
    fn insert_trace_records(
        &self,
        machine_id: &str,
        instance_id: &str,
        records: &[TraceRecord],
    ) -> anyhow::Result<()>;

    /// Returns the highest persisted `seq` for `(machine_id, instance_id)`, or `0` when none exist.
    fn max_trace_seq(&self, machine_id: &str, instance_id: &str) -> anyhow::Result<u64>;

    /// Reads ordered `(seq, record_json)` rows for one instance with `seq > after_seq`.
    fn read_instance_traces_after(
        &self,
        machine_id: &str,
        instance_id: &str,
        after_seq: u64,
        limit: usize,
    ) -> anyhow::Result<Vec<(u64, String)>>;

    /// Reads ordered `(cursor, seq, record_json)` across all machines & instances with `cursor > after_cursor`.
    fn read_global_traces_after(
        &self,
        after_rowid: i64,
        limit: usize,
    ) -> anyhow::Result<Vec<(i64, u64, String)>>;

    /// Persists the authoritative [`crate::UsageSnapshot`] for `(machine_id, instance_id)`.
    fn upsert_instance_usage(
        &self,
        machine_id: &str,
        instance_id: &str,
        snapshot: &crate::UsageSnapshot,
        updated_at_ms: u64,
    ) -> anyhow::Result<()>;

    /// Loads the persisted [`crate::UsageSnapshot`] for `(machine_id, instance_id)` when present.
    fn load_instance_usage_snapshot(
        &self,
        machine_id: &str,
        instance_id: &str,
    ) -> anyhow::Result<Option<crate::UsageSnapshot>>;

    /// Loads the persisted [`crate::UsageReport`] for `(machine_id, instance_id)` (empty report when absent).
    fn load_instance_usage(
        &self,
        machine_id: &str,
        instance_id: &str,
    ) -> anyhow::Result<crate::UsageReport>;

    /// Inserts indexed metadata for a stored blob belonging to `(machine_id, instance_id)`.
    fn insert_blob(&self, record: &StoredBlobMeta) -> anyhow::Result<()>;

    /// Fetches indexed metadata for `(machine_id, instance_id, blob_id)`, or `None` when absent.
    fn get_blob(
        &self,
        machine_id: &str,
        instance_id: &str,
        blob_id: &str,
    ) -> anyhow::Result<Option<StoredBlobMeta>>;

    /// Lists indexed blob metadata for `(machine_id, instance_id)`, ordered by `(created_at_ms, blob_id)`.
    fn list_blobs(&self, machine_id: &str, instance_id: &str) -> anyhow::Result<Vec<StoredBlobMeta>>;

    /// Deletes one indexed blob metadata row, returning `true` if a row existed.
    fn delete_blob(
        &self,
        machine_id: &str,
        instance_id: &str,
        blob_id: &str,
    ) -> anyhow::Result<bool>;

    /// Deletes all indexed blob metadata rows for `(machine_id, instance_id)`, returning the count deleted.
    fn delete_blobs_for_instance(&self, machine_id: &str, instance_id: &str)
    -> anyhow::Result<usize>;

    /// Atomically checks that `(machine_id, instance_id)` exists and is terminal, queues every
    /// associated blob `object_key` in the durable outbox, and deletes the instance (cascading its
    /// metadata, traces, and usage).
    fn purge_instance_and_queue_blob_deletes(
        &self,
        machine_id: &str,
        instance_id: &str,
    ) -> anyhow::Result<PurgeOutcome>;

    /// Lists up to `limit` queued blob object keys awaiting deletion from `ObjectStore`.
    fn list_pending_blob_deletes(&self, limit: usize) -> anyhow::Result<Vec<String>>;

    /// Removes a successfully deleted (or already-missing) `object_key` from the delete outbox.
    fn ack_pending_blob_delete(&self, object_key: &str) -> anyhow::Result<()>;
}

/// Thread-safe SQLite store backing `starness serve` (`:memory:` by default, or WAL file on disk).
pub struct SqliteStore {
    target: String,
    conn: Mutex<Connection>,
}

impl std::fmt::Debug for SqliteStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SqliteStore")
            .field("target", &self.target)
            .finish_non_exhaustive()
    }
}

impl SqliteStore {
    /// Opens an in-memory SQLite database (`target == ":memory:"` or `""`) or a file-backed WAL database.
    pub fn open(target: &str) -> anyhow::Result<Self> {
        let trimmed = target.trim();
        let is_memory = trimmed.is_empty() || trimmed == ":memory:";
        let normalized_target = if is_memory {
            ":memory:".to_owned()
        } else {
            trimmed.to_owned()
        };

        let conn = if is_memory {
            Connection::open_in_memory().context("failed to open in-memory SQLite database")?
        } else {
            let p = Path::new(&normalized_target);
            if let Some(parent) = p.parent()
                && !parent.as_os_str().is_empty()
            {
                std::fs::create_dir_all(parent).with_context(|| {
                    format!(
                        "failed to create parent directory `{}` for SQLite database",
                        parent.display()
                    )
                })?;
            }
            Connection::open(p)
                .with_context(|| format!("failed to open SQLite database `{normalized_target}`"))?
        };

        if !is_memory {
            conn.execute_batch("PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL;")
                .context("failed configuring WAL pragmas on SQLite database")?;
        }
        conn.execute_batch(
            "PRAGMA foreign_keys = ON;
             PRAGMA busy_timeout = 5000;

             CREATE TABLE IF NOT EXISTS instances (
                 machine_id     TEXT NOT NULL,
                 instance_id    TEXT NOT NULL,
                 status         TEXT NOT NULL,
                 done           INTEGER NOT NULL,
                 active_states  TEXT NOT NULL,
                 history        TEXT NOT NULL,
                 deep_history   TEXT NOT NULL DEFAULT '{}',
                 pending_timers         TEXT NOT NULL DEFAULT '[]',
                 pending_raises         TEXT NOT NULL DEFAULT '[]',
                 next_wake_at_epoch_ms  INTEGER,
                 context                TEXT NOT NULL,
                 output                 TEXT NOT NULL,
                 error                  TEXT,
                 created_at_ms          INTEGER NOT NULL,
                 updated_at_ms          INTEGER NOT NULL,
                 PRIMARY KEY (machine_id, instance_id)
             );

             CREATE INDEX IF NOT EXISTS idx_instances_machine_status
                 ON instances (machine_id, status, updated_at_ms DESC);

             CREATE TABLE IF NOT EXISTS trace_events (
                 machine_id     TEXT NOT NULL,
                 instance_id    TEXT NOT NULL,
                 seq            INTEGER NOT NULL,
                 t_ms           INTEGER NOT NULL,
                 kind           TEXT NOT NULL,
                 record_json    TEXT NOT NULL,
                 PRIMARY KEY (machine_id, instance_id, seq),
                 FOREIGN KEY (machine_id, instance_id)
                     REFERENCES instances (machine_id, instance_id)
                     ON DELETE CASCADE
             );

             CREATE TABLE IF NOT EXISTS instance_usage (
                 machine_id     TEXT NOT NULL,
                 instance_id    TEXT NOT NULL,
                 usage_json     TEXT NOT NULL,
                 updated_at_ms  INTEGER NOT NULL,
                 PRIMARY KEY (machine_id, instance_id),
                 FOREIGN KEY (machine_id, instance_id)
                     REFERENCES instances (machine_id, instance_id)
                     ON DELETE CASCADE
             );

             CREATE TABLE IF NOT EXISTS instance_blobs (
                 machine_id    TEXT NOT NULL,
                 instance_id   TEXT NOT NULL,
                 blob_id       TEXT NOT NULL,
                 object_key    TEXT NOT NULL,
                 sha256        TEXT NOT NULL,
                 name          TEXT NOT NULL,
                 mime          TEXT NOT NULL,
                 size          INTEGER NOT NULL,
                 created_at_ms INTEGER NOT NULL,
                 PRIMARY KEY (machine_id, instance_id, blob_id),
                 FOREIGN KEY (machine_id, instance_id)
                     REFERENCES instances (machine_id, instance_id)
                     ON DELETE CASCADE
             );

             CREATE INDEX IF NOT EXISTS idx_instance_blobs_lookup
                 ON instance_blobs (machine_id, instance_id, created_at_ms, blob_id);

             CREATE INDEX IF NOT EXISTS idx_instance_blobs_sha256
                 ON instance_blobs (machine_id, instance_id, sha256);

             CREATE TABLE IF NOT EXISTS pending_blob_deletes (
                 object_key   TEXT PRIMARY KEY,
                 queued_at_ms INTEGER NOT NULL
             );",
        )
        .context("failed initializing SQLite schema")?;

        let has_next_wake_col = {
            let mut stmt = conn.prepare("PRAGMA table_info(instances)")?;
            let cols = stmt.query_map([], |row| row.get::<_, String>(1))?;
            let mut found = false;
            for c in cols {
                if c? == "next_wake_at_epoch_ms" {
                    found = true;
                    break;
                }
            }
            found
        };
        if !has_next_wake_col {
            conn.execute(
                "ALTER TABLE instances ADD COLUMN next_wake_at_epoch_ms INTEGER",
                [],
            )
            .context("failed adding next_wake_at_epoch_ms column to instances")?;
        }
        // One-time idempotent backfill for pre-existing sleeping rows upgraded without `next_wake_at_epoch_ms`.
        {
            let mut stmt = conn.prepare(
                "SELECT machine_id, instance_id, COALESCE(pending_timers, '[]'), COALESCE(pending_raises, '[]')
                   FROM instances
                  WHERE status IN ('active', 'waiting')
                    AND next_wake_at_epoch_ms IS NULL
                    AND (COALESCE(pending_timers, '[]') != '[]' OR COALESCE(pending_raises, '[]') != '[]')",
            )?;
            let candidates = stmt
                .query_map([], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            drop(stmt);
            for (machine_id, instance_id, timers_str, raises_str) in candidates {
                let timers: Vec<PersistedTimer> =
                    serde_json::from_str(&timers_str).unwrap_or_default();
                let raises: Vec<PersistedRaise> =
                    serde_json::from_str(&raises_str).unwrap_or_default();
                if let Some(due_ms) = earliest_wall_epoch_ms(&timers, &raises) {
                    conn.execute(
                        "UPDATE instances SET next_wake_at_epoch_ms = ?1
                          WHERE machine_id = ?2 AND instance_id = ?3 AND next_wake_at_epoch_ms IS NULL",
                        params![due_ms, machine_id, instance_id],
                    )
                    .context("failed backfilling next_wake_at_epoch_ms")?;
                }
            }
        }
        conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_instances_next_wake
                 ON instances (next_wake_at_epoch_ms)
              WHERE next_wake_at_epoch_ms IS NOT NULL AND status IN ('active', 'waiting')",
            [],
        )
        .context("failed creating next_wake_at_epoch_ms index")?;

        Ok(Self {
            target: normalized_target,
            conn: Mutex::new(conn),
        })
    }

    /// Returns `:memory:` or the configured database file path.
    pub fn target(&self) -> &str {
        &self.target
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Inserts a new instance snapshot, returning `Ok(false)` if `(machine, id)` already exists.
    pub fn insert_new_instance(&self, snap: &InstanceSnapshot) -> anyhow::Result<bool> {
        let active_states = serde_json::to_string(&snap.active_states)?;
        let history = serde_json::to_string(&snap.history)?;
        let deep_history = serde_json::to_string(&snap.deep_history)?;
        let pending_timers = serde_json::to_string(&snap.pending_timers)?;
        let pending_raises = serde_json::to_string(&snap.pending_raises)?;
        let next_wake = if snap.status.is_terminal() {
            None
        } else {
            earliest_wall_epoch_ms(&snap.pending_timers, &snap.pending_raises)
        };
        let context = serde_json::to_string(&snap.context)?;
        let output = serde_json::to_string(&snap.output)?;
        let conn = self.lock();
        let inserted = conn.execute(
            "INSERT OR IGNORE INTO instances (
                machine_id, instance_id, status, done, active_states, history, deep_history,
                pending_timers, pending_raises, next_wake_at_epoch_ms, context, output, error,
                created_at_ms, updated_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)",
            params![
                snap.machine,
                snap.id,
                snap.status.as_str(),
                i32::from(snap.done),
                active_states,
                history,
                deep_history,
                pending_timers,
                pending_raises,
                next_wake,
                context,
                output,
                snap.error,
                i64::try_from(snap.created_at_ms).unwrap_or(i64::MAX),
                i64::try_from(snap.updated_at_ms).unwrap_or(i64::MAX),
            ],
        )?;
        Ok(inserted > 0)
    }

    /// Inserts or updates an instance snapshot while preserving its original `created_at_ms`.
    pub fn upsert_instance(&self, snap: &InstanceSnapshot) -> anyhow::Result<()> {
        let active_states = serde_json::to_string(&snap.active_states)?;
        let history = serde_json::to_string(&snap.history)?;
        let deep_history = serde_json::to_string(&snap.deep_history)?;
        let pending_timers = serde_json::to_string(&snap.pending_timers)?;
        let pending_raises = serde_json::to_string(&snap.pending_raises)?;
        let next_wake = if snap.status.is_terminal() {
            None
        } else {
            earliest_wall_epoch_ms(&snap.pending_timers, &snap.pending_raises)
        };
        let context = serde_json::to_string(&snap.context)?;
        let output = serde_json::to_string(&snap.output)?;
        let conn = self.lock();
        conn.execute(
            "INSERT INTO instances (
                machine_id, instance_id, status, done, active_states, history, deep_history,
                pending_timers, pending_raises, next_wake_at_epoch_ms, context, output, error,
                created_at_ms, updated_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)
             ON CONFLICT(machine_id, instance_id) DO UPDATE SET
                status = excluded.status,
                done = excluded.done,
                active_states = excluded.active_states,
                history = excluded.history,
                deep_history = excluded.deep_history,
                pending_timers = excluded.pending_timers,
                pending_raises = excluded.pending_raises,
                next_wake_at_epoch_ms = excluded.next_wake_at_epoch_ms,
                context = excluded.context,
                output = excluded.output,
                error = excluded.error,
                updated_at_ms = excluded.updated_at_ms",
            params![
                snap.machine,
                snap.id,
                snap.status.as_str(),
                i32::from(snap.done),
                active_states,
                history,
                deep_history,
                pending_timers,
                pending_raises,
                next_wake,
                context,
                output,
                snap.error,
                i64::try_from(snap.created_at_ms).unwrap_or(i64::MAX),
                i64::try_from(snap.updated_at_ms).unwrap_or(i64::MAX),
            ],
        )?;
        Ok(())
    }

    /// Fetches a single instance snapshot by `(machine_id, instance_id)`.
    pub fn get_instance(
        &self,
        machine_id: &str,
        instance_id: &str,
    ) -> anyhow::Result<Option<InstanceSnapshot>> {
        let conn = self.lock();
        let mut stmt = conn.prepare_cached(
            "SELECT machine_id, instance_id, status, done, active_states, history,
                    COALESCE(deep_history, '{}'), COALESCE(pending_timers, '[]'),
                    COALESCE(pending_raises, '[]'), next_wake_at_epoch_ms, context, output, error,
                    created_at_ms, updated_at_ms
               FROM instances
              WHERE machine_id = ?1 AND instance_id = ?2",
        )?;
        stmt.query_row(params![machine_id, instance_id], row_to_snapshot)
            .optional()
            .map_err(Into::into)
    }

    /// Lists instances for `machine_id`, optionally filtered by `status`, newest updates first.
    pub fn list_instances(
        &self,
        machine_id: &str,
        status_filter: Option<InstanceStatus>,
        limit: Option<usize>,
    ) -> anyhow::Result<Vec<InstanceSnapshot>> {
        let max_rows = i64::try_from(limit.unwrap_or(1000)).unwrap_or(1000);
        let conn = self.lock();
        let mut out = Vec::new();
        if let Some(st) = status_filter {
            let mut stmt = conn.prepare_cached(
                "SELECT machine_id, instance_id, status, done, active_states, history,
                        COALESCE(deep_history, '{}'), COALESCE(pending_timers, '[]'),
                        COALESCE(pending_raises, '[]'), next_wake_at_epoch_ms, context, output, error,
                        created_at_ms, updated_at_ms
                   FROM instances
                  WHERE machine_id = ?1 AND status = ?2
                  ORDER BY updated_at_ms DESC, instance_id ASC
                  LIMIT ?3",
            )?;
            let rows = stmt.query_map(params![machine_id, st.as_str(), max_rows], row_to_snapshot)?;
            for r in rows {
                out.push(r?);
            }
        } else {
            let mut stmt = conn.prepare_cached(
                "SELECT machine_id, instance_id, status, done, active_states, history,
                        COALESCE(deep_history, '{}'), COALESCE(pending_timers, '[]'),
                        COALESCE(pending_raises, '[]'), next_wake_at_epoch_ms, context, output, error,
                        created_at_ms, updated_at_ms
                   FROM instances
                  WHERE machine_id = ?1
                  ORDER BY updated_at_ms DESC, instance_id ASC
                  LIMIT ?2",
            )?;
            let rows = stmt.query_map(params![machine_id, max_rows], row_to_snapshot)?;
            for r in rows {
                out.push(r?);
            }
        }
        Ok(out)
    }

    /// Counts instances grouped by `status` for `machine_id`.
    pub fn count_instances_by_status(
        &self,
        machine_id: &str,
    ) -> anyhow::Result<HashMap<String, usize>> {
        let conn = self.lock();
        let mut stmt = conn.prepare_cached(
            "SELECT status, COUNT(*) FROM instances WHERE machine_id = ?1 GROUP BY status",
        )?;
        let rows = stmt.query_map(params![machine_id], |row| {
            let status: String = row.get(0)?;
            let count: i64 = row.get(1)?;
            Ok((status, usize::try_from(count).unwrap_or(0)))
        })?;
        let mut counts = HashMap::new();
        for pair in rows {
            let (k, v) = pair?;
            counts.insert(k, v);
        }
        Ok(counts)
    }

    /// Lists all non-terminal (`active` or `waiting`) instances across all machines for startup rehydration.
    pub fn list_resumable_instances(&self) -> anyhow::Result<Vec<InstanceSnapshot>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT machine_id, instance_id, status, done, active_states, history,
                    COALESCE(deep_history, '{}'), COALESCE(pending_timers, '[]'),
                    COALESCE(pending_raises, '[]'), next_wake_at_epoch_ms, context, output, error,
                    created_at_ms, updated_at_ms
               FROM instances
              WHERE status IN ('active', 'waiting')
              ORDER BY created_at_ms ASC, instance_id ASC",
        )?;
        let rows = stmt.query_map([], row_to_snapshot)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// Returns the earliest pending `next_wake_at_epoch_ms` across non-terminal instances, or `None`.
    pub fn earliest_next_wake_at_epoch_ms(&self) -> anyhow::Result<Option<i64>> {
        let conn = self.lock();
        let mut stmt = conn.prepare_cached(
            "SELECT MIN(next_wake_at_epoch_ms)
               FROM instances
              WHERE next_wake_at_epoch_ms IS NOT NULL
                AND status IN ('active', 'waiting')",
        )?;
        let min_wake: Option<i64> = stmt.query_row([], |row| row.get(0))?;
        Ok(min_wake)
    }

    /// Lists up to `limit` `(machine_id, instance_id)` pairs for non-terminal instances whose
    /// persisted `next_wake_at_epoch_ms` is due (`<= now_epoch_ms`), ordered earliest first.
    pub fn list_due_instances(
        &self,
        now_epoch_ms: i64,
        limit: usize,
    ) -> anyhow::Result<Vec<(String, String)>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let lim = i64::try_from(limit).unwrap_or(i64::MAX);
        let conn = self.lock();
        let mut stmt = conn.prepare_cached(
            "SELECT machine_id, instance_id
               FROM instances
              WHERE status IN ('active', 'waiting')
                AND next_wake_at_epoch_ms IS NOT NULL
                AND next_wake_at_epoch_ms <= ?1
              ORDER BY next_wake_at_epoch_ms ASC, machine_id ASC, instance_id ASC
              LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![now_epoch_ms, lim], |row| {
            let machine: String = row.get(0)?;
            let id: String = row.get(1)?;
            Ok((machine, id))
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// Lists up to `limit` due `(machine_id, instance_id, next_wake_at_epoch_ms)` rows restricted to
    /// `machine_ids`, optionally resuming after keyset cursor `(due_ms, machine_id, instance_id)`.
    pub fn list_due_instances_for_machines(
        &self,
        now_epoch_ms: i64,
        machine_ids: &[String],
        after: Option<(i64, &str, &str)>,
        limit: usize,
    ) -> anyhow::Result<Vec<(String, String, i64)>> {
        if limit == 0 || machine_ids.is_empty() {
            return Ok(Vec::new());
        }
        let lim = i64::try_from(limit).unwrap_or(i64::MAX);
        let placeholders = std::iter::repeat_n("?", machine_ids.len())
            .collect::<Vec<_>>()
            .join(", ");
        let sql = if after.is_some() {
            format!(
                "SELECT machine_id, instance_id, next_wake_at_epoch_ms
                   FROM instances
                  WHERE status IN ('active', 'waiting')
                    AND next_wake_at_epoch_ms IS NOT NULL
                    AND next_wake_at_epoch_ms <= ?1
                    AND machine_id IN ({placeholders})
                    AND (
                        next_wake_at_epoch_ms > ?{}
                        OR (next_wake_at_epoch_ms = ?{} AND machine_id > ?{})
                        OR (next_wake_at_epoch_ms = ?{} AND machine_id = ?{} AND instance_id > ?{})
                    )
                  ORDER BY next_wake_at_epoch_ms ASC, machine_id ASC, instance_id ASC
                  LIMIT ?{}",
                machine_ids.len() + 2,
                machine_ids.len() + 2,
                machine_ids.len() + 3,
                machine_ids.len() + 2,
                machine_ids.len() + 3,
                machine_ids.len() + 4,
                machine_ids.len() + 5,
            )
        } else {
            format!(
                "SELECT machine_id, instance_id, next_wake_at_epoch_ms
                   FROM instances
                  WHERE status IN ('active', 'waiting')
                    AND next_wake_at_epoch_ms IS NOT NULL
                    AND next_wake_at_epoch_ms <= ?1
                    AND machine_id IN ({placeholders})
                  ORDER BY next_wake_at_epoch_ms ASC, machine_id ASC, instance_id ASC
                  LIMIT ?{}",
                machine_ids.len() + 2,
            )
        };
        let conn = self.lock();
        let mut stmt = conn.prepare(&sql)?;
        let mut dyn_params: Vec<rusqlite::types::Value> = Vec::with_capacity(machine_ids.len() + 5);
        dyn_params.push(rusqlite::types::Value::Integer(now_epoch_ms));
        for m in machine_ids {
            dyn_params.push(rusqlite::types::Value::Text(m.clone()));
        }
        if let Some((due_ms, m, id)) = after {
            dyn_params.push(rusqlite::types::Value::Integer(due_ms));
            dyn_params.push(rusqlite::types::Value::Text(m.to_owned()));
            dyn_params.push(rusqlite::types::Value::Text(id.to_owned()));
        }
        dyn_params.push(rusqlite::types::Value::Integer(lim));
        let rows = stmt.query_map(rusqlite::params_from_iter(dyn_params), |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// Deletes an instance and all of its cascaded `trace_events` and `instance_usage` rows from SQLite.
    ///
    /// Note: bypasses the `pending_blob_deletes` outbox. Production purge flows must use
    /// [`Self::purge_instance_and_queue_blob_deletes`] so object storage stays consistent.
    pub fn delete_instance(&self, machine_id: &str, instance_id: &str) -> anyhow::Result<bool> {
        let conn = self.lock();
        let deleted = conn.execute(
            "DELETE FROM instances WHERE machine_id = ?1 AND instance_id = ?2",
            params![machine_id, instance_id],
        )?;
        Ok(deleted > 0)
    }

    /// Appends one or more [`TraceRecord`]s for `(machine_id, instance_id)`.
    pub fn insert_trace_records(
        &self,
        machine_id: &str,
        instance_id: &str,
        records: &[TraceRecord],
    ) -> anyhow::Result<()> {
        if records.is_empty() {
            return Ok(());
        }
        let mut conn = self.lock();
        let tx = conn.transaction()?;
        {
            let mut stmt = tx.prepare_cached(
                "INSERT OR IGNORE INTO trace_events (
                    machine_id, instance_id, seq, t_ms, kind, record_json
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            )?;
            for rec in records {
                let line = rec.to_json_line();
                stmt.execute(params![
                    machine_id,
                    instance_id,
                    i64::try_from(rec.seq).unwrap_or(i64::MAX),
                    i64::try_from(rec.t_ms).unwrap_or(i64::MAX),
                    trace_event_kind(&rec.event),
                    line,
                ])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Returns the highest persisted `seq` for `(machine_id, instance_id)`, or `0` when none exist.
    pub fn max_trace_seq(&self, machine_id: &str, instance_id: &str) -> anyhow::Result<u64> {
        let conn = self.lock();
        let mut stmt = conn.prepare_cached(
            "SELECT COALESCE(MAX(seq), 0) FROM trace_events WHERE machine_id = ?1 AND instance_id = ?2",
        )?;
        let max_seq: i64 = stmt.query_row(params![machine_id, instance_id], |r| r.get(0))?;
        Ok(u64::try_from(max_seq).unwrap_or(0))
    }

    /// Reads ordered `(seq, record_json)` rows for one instance with `seq > after_seq`.
    pub fn read_instance_traces_after(
        &self,
        machine_id: &str,
        instance_id: &str,
        after_seq: u64,
        limit: usize,
    ) -> anyhow::Result<Vec<(u64, String)>> {
        let conn = self.lock();
        let mut stmt = conn.prepare_cached(
            "SELECT seq, record_json
               FROM trace_events
              WHERE machine_id = ?1 AND instance_id = ?2 AND seq > ?3
              ORDER BY seq ASC
              LIMIT ?4",
        )?;
        let rows = stmt.query_map(
            params![
                machine_id,
                instance_id,
                i64::try_from(after_seq).unwrap_or(i64::MAX),
                i64::try_from(limit).unwrap_or(500),
            ],
            |row| {
                let seq: i64 = row.get(0)?;
                let json_line: String = row.get(1)?;
                Ok((u64::try_from(seq).unwrap_or(0), json_line))
            },
        )?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// Reads ordered `(rowid, seq, record_json)` across all machines & instances with `rowid > after_rowid`.
    pub fn read_global_traces_after(
        &self,
        after_rowid: i64,
        limit: usize,
    ) -> anyhow::Result<Vec<(i64, u64, String)>> {
        let conn = self.lock();
        let mut stmt = conn.prepare_cached(
            "SELECT rowid, seq, record_json
               FROM trace_events
              WHERE rowid > ?1
              ORDER BY rowid ASC
              LIMIT ?2",
        )?;
        let rows = stmt.query_map(
            params![after_rowid, i64::try_from(limit).unwrap_or(500)],
            |row| {
                let rowid: i64 = row.get(0)?;
                let seq: i64 = row.get(1)?;
                let json_line: String = row.get(2)?;
                Ok((rowid, u64::try_from(seq).unwrap_or(0), json_line))
            },
        )?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// Inserts or updates the persisted [`UsageSnapshot`](crate::UsageSnapshot) for an instance.
    pub fn upsert_instance_usage(
        &self,
        machine_id: &str,
        instance_id: &str,
        snapshot: &crate::UsageSnapshot,
        updated_at_ms: u64,
    ) -> anyhow::Result<()> {
        let usage_json = serde_json::to_string(snapshot)?;
        let conn = self.lock();
        conn.execute(
            "INSERT INTO instance_usage (machine_id, instance_id, usage_json, updated_at_ms)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(machine_id, instance_id) DO UPDATE SET
                usage_json = excluded.usage_json,
                updated_at_ms = excluded.updated_at_ms",
            params![
                machine_id,
                instance_id,
                usage_json,
                i64::try_from(updated_at_ms).unwrap_or(i64::MAX),
            ],
        )?;
        Ok(())
    }

    /// Loads the persisted [`UsageSnapshot`](crate::UsageSnapshot) for `(machine_id, instance_id)`.
    pub fn load_instance_usage_snapshot(
        &self,
        machine_id: &str,
        instance_id: &str,
    ) -> anyhow::Result<Option<crate::UsageSnapshot>> {
        let conn = self.lock();
        let mut stmt = conn.prepare_cached(
            "SELECT usage_json FROM instance_usage WHERE machine_id = ?1 AND instance_id = ?2",
        )?;
        let raw: Option<String> = stmt
            .query_row(params![machine_id, instance_id], |row| row.get(0))
            .optional()?;
        match raw {
            Some(json) => Ok(Some(serde_json::from_str(&json).with_context(|| {
                format!("corrupt instance_usage JSON for `{machine_id}/{instance_id}`")
            })?)),
            None => Ok(None),
        }
    }

    /// Loads an instance's persisted [`UsageReport`](crate::UsageReport) from `instance_usage`
    /// (works across restarts and for completed/inactive instances).
    pub fn load_instance_usage(
        &self,
        machine: &str,
        instance_id: &str,
    ) -> anyhow::Result<crate::UsageReport> {
        Ok(self
            .load_instance_usage_snapshot(machine, instance_id)?
            .map(|snap| snap.report)
            .unwrap_or_default())
    }

    /// Inserts indexed metadata for a stored blob in `instance_blobs`.
    pub fn insert_blob(&self, record: &StoredBlobMeta) -> anyhow::Result<()> {
        let conn = self.lock();
        conn.execute(
            "INSERT INTO instance_blobs (
                machine_id, instance_id, blob_id, object_key, sha256, name, mime, size, created_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                record.machine_id,
                record.instance_id,
                record.blob_ref.blob_id,
                record.object_key,
                record.blob_ref.sha256,
                record.blob_ref.name,
                record.blob_ref.mime,
                i64::try_from(record.blob_ref.size).unwrap_or(i64::MAX),
                i64::try_from(record.created_at_ms).unwrap_or(i64::MAX),
            ],
        )?;
        Ok(())
    }

    /// Fetches indexed metadata for `(machine_id, instance_id, blob_id)`.
    pub fn get_blob(
        &self,
        machine_id: &str,
        instance_id: &str,
        blob_id: &str,
    ) -> anyhow::Result<Option<StoredBlobMeta>> {
        let conn = self.lock();
        let mut stmt = conn.prepare_cached(
            "SELECT machine_id, instance_id, blob_id, object_key, sha256, name, mime, size, created_at_ms
               FROM instance_blobs
              WHERE machine_id = ?1 AND instance_id = ?2 AND blob_id = ?3",
        )?;
        stmt.query_row(params![machine_id, instance_id, blob_id], row_to_blob_meta)
            .optional()
            .map_err(Into::into)
    }

    /// Lists indexed blob metadata for `(machine_id, instance_id)`, ordered by `(created_at_ms, blob_id)`.
    pub fn list_blobs(
        &self,
        machine_id: &str,
        instance_id: &str,
    ) -> anyhow::Result<Vec<StoredBlobMeta>> {
        let conn = self.lock();
        let mut stmt = conn.prepare_cached(
            "SELECT machine_id, instance_id, blob_id, object_key, sha256, name, mime, size, created_at_ms
               FROM instance_blobs
              WHERE machine_id = ?1 AND instance_id = ?2
              ORDER BY created_at_ms ASC, blob_id ASC",
        )?;
        let rows = stmt.query_map(params![machine_id, instance_id], row_to_blob_meta)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// Deletes one indexed blob metadata row, returning `true` if it existed.
    pub fn delete_blob(
        &self,
        machine_id: &str,
        instance_id: &str,
        blob_id: &str,
    ) -> anyhow::Result<bool> {
        let conn = self.lock();
        let deleted = conn.execute(
            "DELETE FROM instance_blobs WHERE machine_id = ?1 AND instance_id = ?2 AND blob_id = ?3",
            params![machine_id, instance_id, blob_id],
        )?;
        Ok(deleted > 0)
    }

    /// Deletes all indexed blob metadata rows for `(machine_id, instance_id)`.
    pub fn delete_blobs_for_instance(
        &self,
        machine_id: &str,
        instance_id: &str,
    ) -> anyhow::Result<usize> {
        let conn = self.lock();
        let deleted = conn.execute(
            "DELETE FROM instance_blobs WHERE machine_id = ?1 AND instance_id = ?2",
            params![machine_id, instance_id],
        )?;
        Ok(deleted)
    }

    /// Atomically verifies `(machine_id, instance_id)` exists, queues every associated
    /// `instance_blobs.object_key` into `pending_blob_deletes`, and deletes the instance
    /// row (cascading `instance_blobs`, `trace_events`, and `instance_usage`).
    pub fn purge_instance_and_queue_blob_deletes(
        &self,
        machine_id: &str,
        instance_id: &str,
    ) -> anyhow::Result<PurgeOutcome> {
        let queued_at_ms = i64::try_from(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis(),
        )
        .unwrap_or(i64::MAX);
        let mut conn = self.lock();
        let tx = conn.transaction()?;

        let status: Option<String> = tx
            .query_row(
                "SELECT status FROM instances WHERE machine_id = ?1 AND instance_id = ?2",
                params![machine_id, instance_id],
                |row| row.get(0),
            )
            .optional()?;
        let Some(status_str) = status else {
            return Ok(PurgeOutcome::NotFound);
        };
        if !matches!(status_str.as_str(), "completed" | "failed" | "cancelled") {
            return Ok(PurgeOutcome::NotTerminal);
        }

        let keys: Vec<String> = {
            let mut stmt = tx.prepare_cached(
                "SELECT object_key FROM instance_blobs
                  WHERE machine_id = ?1 AND instance_id = ?2
                  ORDER BY created_at_ms ASC, blob_id ASC",
            )?;
            let rows = stmt.query_map(params![machine_id, instance_id], |row| row.get(0))?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r?);
            }
            out
        };

        if !keys.is_empty() {
            let mut insert_outbox = tx.prepare_cached(
                "INSERT OR IGNORE INTO pending_blob_deletes (object_key, queued_at_ms)
                 VALUES (?1, ?2)",
            )?;
            for key in &keys {
                insert_outbox.execute(params![key, queued_at_ms])?;
            }
        }

        tx.execute(
            "DELETE FROM instances WHERE machine_id = ?1 AND instance_id = ?2",
            params![machine_id, instance_id],
        )?;
        tx.commit()?;
        Ok(PurgeOutcome::Purged(keys))
    }

    /// Lists up to `limit` queued blob object keys ordered oldest first.
    pub fn list_pending_blob_deletes(&self, limit: usize) -> anyhow::Result<Vec<String>> {
        let conn = self.lock();
        let mut stmt = conn.prepare_cached(
            "SELECT object_key FROM pending_blob_deletes
              ORDER BY queued_at_ms ASC, object_key ASC
              LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![i64::try_from(limit).unwrap_or(1000)], |row| {
            row.get(0)
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// Acknowledges deletion of `object_key`, removing it from `pending_blob_deletes`.
    pub fn ack_pending_blob_delete(&self, object_key: &str) -> anyhow::Result<()> {
        let conn = self.lock();
        conn.execute(
            "DELETE FROM pending_blob_deletes WHERE object_key = ?1",
            params![object_key],
        )?;
        Ok(())
    }
}

impl InstanceStore for SqliteStore {
    fn target(&self) -> &str {
        Self::target(self)
    }

    fn insert_new_instance(&self, snap: &InstanceSnapshot) -> anyhow::Result<bool> {
        Self::insert_new_instance(self, snap)
    }

    fn upsert_instance(&self, snap: &InstanceSnapshot) -> anyhow::Result<()> {
        Self::upsert_instance(self, snap)
    }

    fn get_instance(
        &self,
        machine_id: &str,
        instance_id: &str,
    ) -> anyhow::Result<Option<InstanceSnapshot>> {
        Self::get_instance(self, machine_id, instance_id)
    }

    fn list_instances(
        &self,
        machine_id: &str,
        status_filter: Option<InstanceStatus>,
        limit: Option<usize>,
    ) -> anyhow::Result<Vec<InstanceSnapshot>> {
        Self::list_instances(self, machine_id, status_filter, limit)
    }

    fn count_instances_by_status(
        &self,
        machine_id: &str,
    ) -> anyhow::Result<HashMap<String, usize>> {
        Self::count_instances_by_status(self, machine_id)
    }

    fn list_resumable_instances(&self) -> anyhow::Result<Vec<InstanceSnapshot>> {
        Self::list_resumable_instances(self)
    }

    fn earliest_next_wake_at_epoch_ms(&self) -> anyhow::Result<Option<i64>> {
        Self::earliest_next_wake_at_epoch_ms(self)
    }

    fn list_due_instances(
        &self,
        now_epoch_ms: i64,
        limit: usize,
    ) -> anyhow::Result<Vec<(String, String)>> {
        Self::list_due_instances(self, now_epoch_ms, limit)
    }

    fn list_due_instances_for_machines(
        &self,
        now_epoch_ms: i64,
        machine_ids: &[String],
        after: Option<(i64, &str, &str)>,
        limit: usize,
    ) -> anyhow::Result<Vec<(String, String, i64)>> {
        Self::list_due_instances_for_machines(self, now_epoch_ms, machine_ids, after, limit)
    }

    fn delete_instance(&self, machine_id: &str, instance_id: &str) -> anyhow::Result<bool> {
        Self::delete_instance(self, machine_id, instance_id)
    }

    fn insert_trace_records(
        &self,
        machine_id: &str,
        instance_id: &str,
        records: &[TraceRecord],
    ) -> anyhow::Result<()> {
        Self::insert_trace_records(self, machine_id, instance_id, records)
    }

    fn max_trace_seq(&self, machine_id: &str, instance_id: &str) -> anyhow::Result<u64> {
        Self::max_trace_seq(self, machine_id, instance_id)
    }

    fn read_instance_traces_after(
        &self,
        machine_id: &str,
        instance_id: &str,
        after_seq: u64,
        limit: usize,
    ) -> anyhow::Result<Vec<(u64, String)>> {
        Self::read_instance_traces_after(self, machine_id, instance_id, after_seq, limit)
    }

    fn read_global_traces_after(
        &self,
        after_rowid: i64,
        limit: usize,
    ) -> anyhow::Result<Vec<(i64, u64, String)>> {
        Self::read_global_traces_after(self, after_rowid, limit)
    }

    fn upsert_instance_usage(
        &self,
        machine_id: &str,
        instance_id: &str,
        snapshot: &crate::UsageSnapshot,
        updated_at_ms: u64,
    ) -> anyhow::Result<()> {
        Self::upsert_instance_usage(self, machine_id, instance_id, snapshot, updated_at_ms)
    }

    fn load_instance_usage_snapshot(
        &self,
        machine_id: &str,
        instance_id: &str,
    ) -> anyhow::Result<Option<crate::UsageSnapshot>> {
        Self::load_instance_usage_snapshot(self, machine_id, instance_id)
    }

    fn load_instance_usage(
        &self,
        machine_id: &str,
        instance_id: &str,
    ) -> anyhow::Result<crate::UsageReport> {
        Self::load_instance_usage(self, machine_id, instance_id)
    }

    fn insert_blob(&self, record: &StoredBlobMeta) -> anyhow::Result<()> {
        Self::insert_blob(self, record)
    }

    fn get_blob(
        &self,
        machine_id: &str,
        instance_id: &str,
        blob_id: &str,
    ) -> anyhow::Result<Option<StoredBlobMeta>> {
        Self::get_blob(self, machine_id, instance_id, blob_id)
    }

    fn list_blobs(&self, machine_id: &str, instance_id: &str) -> anyhow::Result<Vec<StoredBlobMeta>> {
        Self::list_blobs(self, machine_id, instance_id)
    }

    fn delete_blob(
        &self,
        machine_id: &str,
        instance_id: &str,
        blob_id: &str,
    ) -> anyhow::Result<bool> {
        Self::delete_blob(self, machine_id, instance_id, blob_id)
    }

    fn delete_blobs_for_instance(
        &self,
        machine_id: &str,
        instance_id: &str,
    ) -> anyhow::Result<usize> {
        Self::delete_blobs_for_instance(self, machine_id, instance_id)
    }

    fn purge_instance_and_queue_blob_deletes(
        &self,
        machine_id: &str,
        instance_id: &str,
    ) -> anyhow::Result<PurgeOutcome> {
        Self::purge_instance_and_queue_blob_deletes(self, machine_id, instance_id)
    }

    fn list_pending_blob_deletes(&self, limit: usize) -> anyhow::Result<Vec<String>> {
        Self::list_pending_blob_deletes(self, limit)
    }

    fn ack_pending_blob_delete(&self, object_key: &str) -> anyhow::Result<()> {
        Self::ack_pending_blob_delete(self, object_key)
    }
}

fn trace_event_kind(ev: &crate::TraceEvent) -> &'static str {
    match ev {
        crate::TraceEvent::Started { .. } => "started",
        crate::TraceEvent::Transition { .. } => "transition",
        crate::TraceEvent::EventDropped { .. } => "event_dropped",
        crate::TraceEvent::Error { .. } => "error",
        crate::TraceEvent::Stopped { .. } => "stopped",
        crate::TraceEvent::ServiceStarted { .. } => "service_started",
        crate::TraceEvent::ServiceProgress { .. } => "service_progress",
        crate::TraceEvent::ServiceFinished { .. } => "service_finished",
        crate::TraceEvent::UsageRecorded { .. } => "usage_recorded",
        crate::TraceEvent::EventEmitted { .. } => "event_emitted",
    }
}

fn row_to_snapshot(row: &rusqlite::Row<'_>) -> rusqlite::Result<InstanceSnapshot> {
    let machine: String = row.get(0)?;
    let id: String = row.get(1)?;
    let status_str: String = row.get(2)?;
    let done_int: i32 = row.get(3)?;
    let active_states_str: String = row.get(4)?;
    let history_str: String = row.get(5)?;
    let deep_history_str: String = row.get(6)?;
    let pending_timers_str: String = row.get(7)?;
    let pending_raises_str: String = row.get(8)?;
    let next_wake_at_epoch_ms: Option<i64> = row.get(9)?;
    let context_str: String = row.get(10)?;
    let output_str: String = row.get(11)?;
    let error: Option<String> = row.get(12)?;
    let created_i64: i64 = row.get(13)?;
    let updated_i64: i64 = row.get(14)?;

    let status = InstanceStatus::parse_str(&status_str).unwrap_or(InstanceStatus::Waiting);
    let active_states: Vec<String> = serde_json::from_str(&active_states_str).unwrap_or_default();
    let history: HashMap<String, String> = serde_json::from_str(&history_str).unwrap_or_default();
    let deep_history: HashMap<String, Vec<String>> =
        serde_json::from_str(&deep_history_str).unwrap_or_default();
    let pending_timers: Vec<PersistedTimer> =
        serde_json::from_str(&pending_timers_str).unwrap_or_default();
    let pending_raises: Vec<PersistedRaise> =
        serde_json::from_str(&pending_raises_str).unwrap_or_default();
    let context: Value = serde_json::from_str(&context_str).unwrap_or(Value::Null);
    let output: Value = serde_json::from_str(&output_str).unwrap_or(Value::Null);

    Ok(InstanceSnapshot {
        machine,
        id,
        status,
        done: done_int != 0,
        active_states,
        history,
        deep_history,
        pending_timers,
        pending_raises,
        next_wake_at_epoch_ms,
        context,
        output,
        error,
        created_at_ms: u64::try_from(created_i64).unwrap_or(0),
        updated_at_ms: u64::try_from(updated_i64).unwrap_or(0),
    })
}

fn row_to_blob_meta(row: &rusqlite::Row<'_>) -> rusqlite::Result<StoredBlobMeta> {
    let machine_id: String = row.get(0)?;
    let instance_id: String = row.get(1)?;
    let blob_id: String = row.get(2)?;
    let object_key: String = row.get(3)?;
    let sha256: String = row.get(4)?;
    let name: String = row.get(5)?;
    let mime: String = row.get(6)?;
    let size_i64: i64 = row.get(7)?;
    let created_i64: i64 = row.get(8)?;

    Ok(StoredBlobMeta {
        machine_id,
        instance_id,
        object_key,
        created_at_ms: u64::try_from(created_i64).unwrap_or(0),
        blob_ref: BlobRef {
            blob_id,
            sha256,
            name,
            mime,
            size: u64::try_from(size_i64).unwrap_or(0),
            path: None,
        },
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::TraceEvent;

    #[test]
    fn in_memory_sqlite_store_roundtrips_instances_and_cascades_trace_delete() {
        let store = SqliteStore::open(":memory:").expect("open :memory:");
        assert_eq!(store.target(), ":memory:");

        let snap = InstanceSnapshot {
            machine: "deployment_pipeline".into(),
            id: "deploy-42".into(),
            status: InstanceStatus::Waiting,
            done: false,
            active_states: vec!["awaiting_approval".into()],
            history: HashMap::new(),
            deep_history: HashMap::new(),
            pending_timers: Vec::new(),
            pending_raises: Vec::new(),
            next_wake_at_epoch_ms: None,
            context: json!({"approvals": 1}),
            output: Value::Null,
            error: None,
            created_at_ms: 1000,
            updated_at_ms: 1000,
        };

        assert!(store.insert_new_instance(&snap).unwrap());
        assert!(!store.insert_new_instance(&snap).unwrap());

        store
            .insert_trace_records(
                "deployment_pipeline",
                "deploy-42",
                &[TraceRecord {
                    seq: 1,
                    t_ms: 0,
                    machine: "deployment_pipeline".into(),
                    instance_id: Some("deploy-42".into()),
                    parent_invoke_id: None,
                    machine_path: None,
                    event: TraceEvent::Started {
                        states: vec!["awaiting_approval".into()],
                        actions: vec![],
                        context: json!({"approvals": 0}),
                        status: "running".into(),
                    },
                }],
            )
            .unwrap();

        assert_eq!(store.max_trace_seq("deployment_pipeline", "deploy-42").unwrap(), 1);
        assert_eq!(store.list_resumable_instances().unwrap().len(), 1);

        let mut completed = snap.clone();
        completed.status = InstanceStatus::Completed;
        completed.done = true;
        completed.active_states = vec!["live".into()];
        completed.output = json!({"status": "live"});
        completed.updated_at_ms = 2500;
        store.upsert_instance(&completed).unwrap();

        let fetched = store
            .get_instance("deployment_pipeline", "deploy-42")
            .unwrap()
            .expect("exists");
        assert_eq!(fetched.status, InstanceStatus::Completed);
        assert!(fetched.done);
        assert_eq!(fetched.created_at_ms, 1000);
        assert_eq!(fetched.updated_at_ms, 2500);
        assert!(store.list_resumable_instances().unwrap().is_empty());

        assert!(store.delete_instance("deployment_pipeline", "deploy-42").unwrap());
        assert_eq!(store.max_trace_seq("deployment_pipeline", "deploy-42").unwrap(), 0);
    }

    #[test]
    fn sqlite_store_persists_usage_snapshot_and_loads_completed_instance_usage() {
        use starness_ir::{
            BudgetDef, BudgetExceededAction, BuiltinService, CostSource, ResolvedBilling,
            TokenUsage,
        };

        let store = SqliteStore::open(":memory:").expect("open :memory:");
        let snap = InstanceSnapshot {
            machine: "billing_demo".into(),
            id: "inst-1".into(),
            status: InstanceStatus::Completed,
            done: true,
            active_states: vec!["done".into()],
            history: HashMap::new(),
            deep_history: HashMap::new(),
            context: json!({}),
            output: Value::Null,
            error: None,
            pending_timers: Vec::new(),
            pending_raises: Vec::new(),
            next_wake_at_epoch_ms: None,
            created_at_ms: 100,
            updated_at_ms: 200,
        };
        store.insert_new_instance(&snap).unwrap();

        let empty_report = store.load_instance_usage("billing_demo", "inst-1").unwrap();
        assert_eq!(empty_report.totals.calls, 0);

        let tracker = crate::UsageTracker::new(Some(BudgetDef {
            max_cost_usd: Some(0.05),
            warn_at_ratio: Some(0.5),
            on_exceeded: BudgetExceededAction::Fail,
            ..BudgetDef::default()
        }));
        let _ = tracker.record(
            "inv_1",
            "work",
            BuiltinService::Llm.service_name(),
            crate::UsageSample {
                provider: "openai".into(),
                model: "gpt-5".into(),
                billing: ResolvedBilling::Api,
                tokens: TokenUsage {
                    input_tokens: 120,
                    output_tokens: 30,
                    total_tokens: 150,
                    ..TokenUsage::default()
                },
                metered_cost_usd: Some(0.08),
                equivalent_cost_usd: None,
                cost_source: CostSource::ProviderReported,
            },
        );
        let usage_snap = tracker.snapshot();
        store
            .upsert_instance_usage("billing_demo", "inst-1", &usage_snap, 200)
            .unwrap();

        let loaded_report = store.load_instance_usage("billing_demo", "inst-1").unwrap();
        assert_eq!(loaded_report.totals.calls, 1);
        assert_eq!(loaded_report.totals.tokens.total_tokens, 150);
        assert!(loaded_report.budget_exceeded);

        let loaded_snap = store
            .load_instance_usage_snapshot("billing_demo", "inst-1")
            .unwrap()
            .expect("snapshot exists");
        assert!(loaded_snap.exceeded.is_some());
        let restored = crate::UsageTracker::from_snapshot(loaded_snap);
        assert!(restored.check_before_invoke().is_err());

        assert!(store.delete_instance("billing_demo", "inst-1").unwrap());
        assert!(
            store
                .load_instance_usage_snapshot("billing_demo", "inst-1")
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn sqlite_store_indexes_instance_blobs_enforces_fk_and_cascades_delete() {
        let store = SqliteStore::open(":memory:").expect("open :memory:");

        let orphan = StoredBlobMeta {
            machine_id: "docs".into(),
            instance_id: "missing".into(),
            object_key: "docs/missing/b0".into(),
            created_at_ms: 100,
            blob_ref: BlobRef {
                blob_id: "b0".into(),
                sha256: "00".repeat(32),
                name: "orphan.bin".into(),
                mime: "application/octet-stream".into(),
                size: 1,
                path: None,
            },
        };
        assert!(
            store.insert_blob(&orphan).is_err(),
            "FK constraint must reject blob for missing parent instance"
        );

        let snap = InstanceSnapshot {
            machine: "docs".into(),
            id: "i1".into(),
            status: InstanceStatus::Waiting,
            done: false,
            active_states: vec!["idle".into()],
            history: HashMap::new(),
            deep_history: HashMap::new(),
            pending_timers: Vec::new(),
            pending_raises: Vec::new(),
            next_wake_at_epoch_ms: None,
            context: json!({}),
            output: Value::Null,
            error: None,
            created_at_ms: 100,
            updated_at_ms: 100,
        };
        store.insert_new_instance(&snap).unwrap();

        let make_blob = |id: &str, created_at_ms: u64| StoredBlobMeta {
            machine_id: "docs".into(),
            instance_id: "i1".into(),
            object_key: format!("docs/i1/{id}"),
            created_at_ms,
            blob_ref: BlobRef {
                blob_id: id.into(),
                sha256: "aa".repeat(32),
                name: format!("{id}.png"),
                mime: "image/png".into(),
                size: 10,
                path: None,
            },
        };

        let b_late = make_blob("b_late", 300);
        let b_tie_b = make_blob("b_tie_b", 200);
        let b_tie_a = make_blob("b_tie_a", 200);
        let b_early = make_blob("b_early", 100);
        store.insert_blob(&b_late).unwrap();
        store.insert_blob(&b_tie_b).unwrap();
        store.insert_blob(&b_tie_a).unwrap();
        store.insert_blob(&b_early).unwrap();

        let listed = store.list_blobs("docs", "i1").unwrap();
        let ids: Vec<&str> = listed.iter().map(|b| b.blob_ref.blob_id.as_str()).collect();
        assert_eq!(ids, vec!["b_early", "b_tie_a", "b_tie_b", "b_late"]);

        assert_eq!(store.get_blob("docs", "i1", "b_tie_a").unwrap(), Some(b_tie_a));
        assert!(store.get_blob("other", "i1", "b_tie_a").unwrap().is_none());

        assert!(store.delete_blob("docs", "i1", "b_late").unwrap());
        assert!(!store.delete_blob("docs", "i1", "b_late").unwrap());
        assert_eq!(store.list_blobs("docs", "i1").unwrap().len(), 3);

        // Deleting parent instance must cascade to instance_blobs.
        assert!(store.delete_instance("docs", "i1").unwrap());
        assert!(store.list_blobs("docs", "i1").unwrap().is_empty());
        assert!(store.get_blob("docs", "i1", "b_early").unwrap().is_none());
    }

    #[test]
    fn sqlite_store_migrates_pre_wave4c_schema_backfills_and_ignores_stale_next_wake() {
        let dir = std::env::temp_dir().join(format!(
            "starness_migrate_wake_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("legacy.db");

        // Create pre-PR-#79 `instances` table without `next_wake_at_epoch_ms`.
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE instances (
                    machine_id TEXT NOT NULL,
                    instance_id TEXT NOT NULL,
                    status TEXT NOT NULL,
                    done INTEGER NOT NULL,
                    active_states TEXT NOT NULL,
                    history TEXT NOT NULL,
                    deep_history TEXT NOT NULL DEFAULT '{}',
                    pending_timers TEXT NOT NULL DEFAULT '[]',
                    pending_raises TEXT NOT NULL DEFAULT '[]',
                    context TEXT NOT NULL,
                    output TEXT NOT NULL,
                    error TEXT,
                    created_at_ms INTEGER NOT NULL,
                    updated_at_ms INTEGER NOT NULL,
                    PRIMARY KEY (machine_id, instance_id)
                );",
            )
            .unwrap();
            let timers = json!([{
                "owner_state": "waiting",
                "after_index": 0,
                "deadline": { "wall_epoch_ms": { "due_at_epoch_ms": 5_000 } }
            }]);
            conn.execute(
                "INSERT INTO instances (
                    machine_id, instance_id, status, done, active_states, history,
                    deep_history, pending_timers, pending_raises, context, output,
                    error, created_at_ms, updated_at_ms
                 ) VALUES ('m', 'legacy-1', 'waiting', 0, '[\"waiting\"]', '{}', '{}', ?1, '[]', '{}', 'null', NULL, 100, 100)",
                params![timers.to_string()],
            )
            .unwrap();
        }

        let store = SqliteStore::open(db_path.to_str().unwrap()).unwrap();
        let due = store.list_due_instances(5_000, 10).unwrap();
        assert_eq!(due, vec![("m".to_owned(), "legacy-1".to_owned())]);

        // Stale `next_wake_at_epoch_ms` on an empty timer list must be ignored on write.
        let mut stale = store.get_instance("m", "legacy-1").unwrap().unwrap();
        stale.pending_timers.clear();
        stale.pending_raises.clear();
        stale.next_wake_at_epoch_ms = Some(1234);
        store.upsert_instance(&stale).unwrap();
        let reloaded = store.get_instance("m", "legacy-1").unwrap().unwrap();
        assert_eq!(reloaded.next_wake_at_epoch_ms, None);
        assert!(store.list_due_instances(999_999, 10).unwrap().is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn proptest_snapshot_timer_deadline_roundtrip_under_arbitrary_precision() {
        use proptest::prelude::*;
        use crate::engine::{EngineLifecycle, EngineSnapshot, TimerDeadline};

        let deadline_strat = prop_oneof![
            (0.0_f64..1_000_000.0_f64).prop_map(|ms| TimerDeadline::RelativeMs {
                remaining_ms: ms.round(),
            }),
            (0_i64..2_000_000_000_000_i64)
                .prop_map(|due_at_epoch_ms| TimerDeadline::WallEpochMs { due_at_epoch_ms }),
        ];
        let timers_strat = proptest::collection::vec(deadline_strat.clone(), 0..6);
        let raises_strat = proptest::collection::vec(deadline_strat, 0..6);

        let mut runner = proptest::test_runner::TestRunner::new(
            proptest::test_runner::Config::with_cases(128),
        );
        runner
            .run(&(timers_strat, raises_strat), |(t_deadlines, r_deadlines)| {
                let pending_timers: Vec<PersistedTimer> = t_deadlines
                    .into_iter()
                    .enumerate()
                    .map(|(idx, deadline)| PersistedTimer {
                        owner_state: format!("s{idx}"),
                        after_index: idx,
                        deadline,
                    })
                    .collect();
                let pending_raises: Vec<PersistedRaise> = r_deadlines
                    .into_iter()
                    .enumerate()
                    .map(|(idx, deadline)| PersistedRaise {
                        send_id: if idx % 2 == 0 {
                            Some(format!("r{idx}"))
                        } else {
                            None
                        },
                        event: format!("EV_{idx}"),
                        payload: json!({"n": idx}),
                        deadline,
                    })
                    .collect();
                let expected = earliest_wall_epoch_ms(&pending_timers, &pending_raises);

                let es = EngineSnapshot {
                    active_states: vec!["waiting".into()],
                    history: HashMap::new(),
                    deep_history: HashMap::new(),
                    context: json!({"k": 1}),
                    lifecycle: EngineLifecycle::Running,
                    pending_timers: pending_timers.clone(),
                    pending_raises: pending_raises.clone(),
                };
                let es_rt: EngineSnapshot =
                    serde_json::from_str(&serde_json::to_string(&es).unwrap()).unwrap();
                prop_assert_eq!(es_rt.next_wake_at_epoch_ms(), expected);
                prop_assert_eq!(es_rt.pending_timers.len(), pending_timers.len());
                prop_assert_eq!(es_rt.pending_raises.len(), pending_raises.len());

                let is = InstanceSnapshot {
                    machine: "m".into(),
                    id: "i".into(),
                    status: InstanceStatus::Waiting,
                    done: false,
                    active_states: vec!["waiting".into()],
                    history: HashMap::new(),
                    deep_history: HashMap::new(),
                    pending_timers,
                    pending_raises,
                    next_wake_at_epoch_ms: expected,
                    context: json!({}),
                    output: Value::Null,
                    error: None,
                    created_at_ms: 1,
                    updated_at_ms: 2,
                };
                let is_rt: InstanceSnapshot =
                    serde_json::from_str(&serde_json::to_string(&is).unwrap()).unwrap();
                prop_assert_eq!(is_rt.next_wake_at_epoch_ms, expected);
                Ok(())
            })
            .unwrap();
    }

    #[test]
    fn sqlite_store_atomic_purge_queues_and_acks_pending_blob_deletes() {
        let store = SqliteStore::open(":memory:").expect("open :memory:");

        // Missing instance returns NotFound and queues nothing.
        assert_eq!(
            store
                .purge_instance_and_queue_blob_deletes("docs", "missing")
                .unwrap(),
            PurgeOutcome::NotFound
        );
        assert!(store.list_pending_blob_deletes(100).unwrap().is_empty());

        let snap = |id: &str| InstanceSnapshot {
            machine: "docs".into(),
            id: id.into(),
            status: InstanceStatus::Cancelled,
            done: false,
            active_states: vec!["idle".into()],
            history: HashMap::new(),
            deep_history: HashMap::new(),
            pending_timers: Vec::new(),
            pending_raises: Vec::new(),
            next_wake_at_epoch_ms: None,
            context: json!({}),
            output: Value::Null,
            error: None,
            created_at_ms: 100,
            updated_at_ms: 100,
        };
        store.insert_new_instance(&snap("i1")).unwrap();
        store.insert_new_instance(&snap("i2")).unwrap();

        let make_blob = |inst: &str, id: &str, created_at_ms: u64| StoredBlobMeta {
            machine_id: "docs".into(),
            instance_id: inst.into(),
            object_key: format!("docs/{inst}/{id}"),
            created_at_ms,
            blob_ref: BlobRef {
                blob_id: id.into(),
                sha256: "bb".repeat(32),
                name: format!("{id}.bin"),
                mime: "application/octet-stream".into(),
                size: 5,
                path: None,
            },
        };
        store.insert_blob(&make_blob("i1", "b1", 10)).unwrap();
        store.insert_blob(&make_blob("i1", "b2", 20)).unwrap();
        store.insert_blob(&make_blob("i2", "b3", 30)).unwrap();

        store
            .insert_trace_records(
                "docs",
                "i1",
                &[TraceRecord {
                    seq: 1,
                    t_ms: 0,
                    machine: "docs".into(),
                    instance_id: Some("i1".into()),
                    parent_invoke_id: None,
                    machine_path: None,
                    event: TraceEvent::Started {
                        states: vec!["idle".into()],
                        actions: vec![],
                        context: json!({}),
                        status: "running".into(),
                    },
                }],
            )
            .unwrap();

        let queued = match store
            .purge_instance_and_queue_blob_deletes("docs", "i1")
            .unwrap()
        {
            PurgeOutcome::Purged(keys) => keys,
            other => panic!("expected Purged, got {other:?}"),
        };
        assert_eq!(queued, vec!["docs/i1/b1", "docs/i1/b2"]);

        // Active instance must be rejected transactionally as NotTerminal.
        let mut active_snap = snap("i_active");
        active_snap.status = InstanceStatus::Waiting;
        store.insert_new_instance(&active_snap).unwrap();
        assert_eq!(
            store
                .purge_instance_and_queue_blob_deletes("docs", "i_active")
                .unwrap(),
            PurgeOutcome::NotTerminal
        );
        assert!(store.get_instance("docs", "i_active").unwrap().is_some());

        // Instance and cascaded rows are gone; sibling i2 is untouched.
        assert!(store.get_instance("docs", "i1").unwrap().is_none());
        assert!(store.list_blobs("docs", "i1").unwrap().is_empty());
        assert_eq!(store.max_trace_seq("docs", "i1").unwrap(), 0);
        assert!(store.get_instance("docs", "i2").unwrap().is_some());
        assert_eq!(store.list_blobs("docs", "i2").unwrap().len(), 1);

        // Outbox holds i1's keys until explicitly acknowledged.
        assert_eq!(
            store.list_pending_blob_deletes(100).unwrap(),
            vec!["docs/i1/b1", "docs/i1/b2"]
        );
        assert_eq!(store.list_pending_blob_deletes(1).unwrap().len(), 1);

        store.ack_pending_blob_delete("docs/i1/b1").unwrap();
        assert_eq!(
            store.list_pending_blob_deletes(100).unwrap(),
            vec!["docs/i1/b2"]
        );
        store.ack_pending_blob_delete("docs/i1/b2").unwrap();
        assert!(store.list_pending_blob_deletes(100).unwrap().is_empty());
    }

    #[test]
    fn earliest_next_wake_returns_min_non_terminal_deadline() {
        use crate::engine::{PersistedTimer, TimerDeadline};

        let store = SqliteStore::open(":memory:").unwrap();
        assert_eq!(store.earliest_next_wake_at_epoch_ms().unwrap(), None);

        let mk = |id: &str, status: InstanceStatus, due: Option<i64>| InstanceSnapshot {
            machine: "m_wake".to_owned(),
            id: id.to_owned(),
            status,
            done: status == InstanceStatus::Completed,
            active_states: vec!["s1".to_owned()],
            history: HashMap::new(),
            deep_history: HashMap::new(),
            pending_timers: due
                .map(|ms| {
                    vec![PersistedTimer {
                        owner_state: "s1".to_owned(),
                        after_index: 0,
                        deadline: TimerDeadline::WallEpochMs {
                            due_at_epoch_ms: ms,
                        },
                    }]
                })
                .unwrap_or_default(),
            pending_raises: Vec::new(),
            next_wake_at_epoch_ms: due,
            context: Value::Null,
            output: Value::Null,
            error: None,
            created_at_ms: 1,
            updated_at_ms: 1,
        };

        store
            .upsert_instance(&mk("i_none", InstanceStatus::Waiting, None))
            .unwrap();
        assert_eq!(store.earliest_next_wake_at_epoch_ms().unwrap(), None);

        store
            .upsert_instance(&mk("i_late", InstanceStatus::Active, Some(25_000)))
            .unwrap();
        store
            .upsert_instance(&mk("i_early", InstanceStatus::Active, Some(12_500)))
            .unwrap();
        store
            .upsert_instance(&mk("i_done", InstanceStatus::Completed, Some(5_000)))
            .unwrap();

        assert_eq!(
            store.earliest_next_wake_at_epoch_ms().unwrap(),
            Some(12_500)
        );
    }
}
