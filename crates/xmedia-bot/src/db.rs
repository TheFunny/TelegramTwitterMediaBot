//! Shared SQLite plumbing for the three tables in `data/task_queue.db`
//! (`tasks` in queue.rs, `chat_state` in state.rs, `link_cache` in
//! link_cache.rs).
//!
//! All I/O runs inside `spawn_blocking` via [`DbPool::with_conn`] — rusqlite
//! connections are not Send-friendly to hold across an await point, and
//! blocking the async executor stalls every handler. Connections are reused
//! through a small per-store pool instead of opening a fresh connection per
//! operation: WAL lets readers run alongside writer leases, and the pool's
//! semaphore bounds how many DB operations run concurrently, giving natural
//! backpressure on hot paths (every message / URL / callback touches
//! chat_state or the link cache).

use parking_lot::Mutex;
use rusqlite::{Connection, Transaction, TransactionBehavior, params};
use std::sync::Arc;
use std::time::Duration;

/// Upper bound on pooled (reused) connections and on concurrent DB
/// operations. Sized to cover every consumer at once — 4 queue workers +
/// 8 URL workers, plus dispatcher handlers and the sweep — so the semaphore
/// stops queueing operations behind each other; SQLite's single writer
/// serializes writes regardless, and WAL readers rarely block.
const POOL_SIZE: usize = 16;

/// A tiny connection pool for one SQLite file. Connections are checked out
/// on a blocking thread and returned afterwards; `acquire` opens a new
/// connection only when the idle list is empty, so the steady-state cost of
/// an operation is a list pop instead of a fresh open (+ busy timeout + WAL
/// pragma). The semaphore caps the number of concurrent operations, so a
/// burst of handlers queues up instead of opening unbounded connections.
pub struct DbPool {
    // Arc so [`DbPool::with_conn`] can hand an owned handle to
    // `spawn_blocking` without borrowing across the await point.
    inner: Arc<PoolInner>,
}

struct PoolInner {
    path: String,
    permits: tokio::sync::Semaphore,
    idle: Mutex<Vec<Connection>>,
}

impl DbPool {
    pub fn new(path: &str) -> Self {
        DbPool {
            inner: Arc::new(PoolInner {
                path: path.to_string(),
                permits: tokio::sync::Semaphore::new(POOL_SIZE),
                idle: Mutex::new(Vec::new()),
            }),
        }
    }

    /// Runs `f` against a pooled connection on a blocking thread, returning
    /// the closure's result. Owns the semaphore + `spawn_blocking` +
    /// `expect` ceremony shared by every table access; the caller maps
    /// errors to its own log line.
    pub async fn with_conn<T, F>(&self, f: F) -> rusqlite::Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&mut Connection) -> rusqlite::Result<T> + Send + 'static,
    {
        let _permit = self
            .inner
            .permits
            .acquire()
            .await
            .expect("db pool semaphore closed");
        let inner = Arc::clone(&self.inner);
        tokio::task::spawn_blocking(move || {
            let mut conn = inner.acquire()?;
            let result = f(&mut conn);
            // Drop the connection instead of returning it to the idle pool if
            // the closure errored or left an uncommitted transaction open.
            if result.is_ok() && conn.is_autocommit() {
                inner.release(conn);
            }
            result
        })
        .await
        .expect("db worker panicked")
    }

    /// The database file this pool serves (used by tests that need a raw
    /// connection, e.g. to seed rows directly).
    #[cfg(test)]
    pub fn path(&self) -> &str {
        &self.inner.path
    }

    /// [`with_conn`] for the many callers that answer a failed statement with
    /// a default plus one log line: `what` names the operation and `level`
    /// says how bad it is (`Error` when the failure loses work the caller
    /// expected, `Warn` when the user is still served).
    ///
    /// [`with_conn`]: DbPool::with_conn
    pub async fn with_conn_or<T, F>(&self, level: log::Level, what: &str, default: T, f: F) -> T
    where
        T: Send + 'static,
        F: FnOnce(&mut Connection) -> rusqlite::Result<T> + Send + 'static,
    {
        match self.with_conn(f).await {
            Ok(value) => value,
            Err(e) => {
                log::log!(level, "{what}: {e}");
                default
            }
        }
    }

    /// Runs a non-blocking WAL checkpoint so long-running processes keep `-wal`
    /// growth bounded without blocking active readers or writers.
    pub async fn wal_checkpoint(&self) -> Option<(i64, i64, i64)> {
        self.with_conn_or(log::Level::Warn, "wal checkpoint failed", None, |conn| {
            let row = conn.query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            })?;
            Ok(Some(row))
        })
        .await
    }

    /// Cheap connectivity check for `/health`.
    pub async fn health_check(&self) -> bool {
        self.with_conn(|conn| {
            conn.prepare_cached("SELECT 1")?
                .query_row([], |row| row.get::<_, i64>(0))
        })
        .await
        .is_ok_and(|v| v == 1)
    }

    /// Collects DB health plus task-queue, link-cache, and live-edit counts in
    /// one pooled connection checkout for admin `/status`.
    pub async fn status_snapshot(&self) -> DbStatusSnapshot {
        self.with_conn_or(
            log::Level::Warn,
            "db status snapshot failed",
            DbStatusSnapshot::default(),
            |conn| {
                let mut snap = DbStatusSnapshot {
                    ok: conn
                        .prepare_cached("SELECT 1")?
                        .query_row([], |row| row.get::<_, i64>(0))
                        .is_ok_and(|v| v == 1),
                    ..DbStatusSnapshot::default()
                };
                if let Ok(mut stmt) = conn.prepare_cached(
                    "SELECT status, COUNT(*) FROM tasks \
                     WHERE status IN ('pending', 'in_progress', 'done') GROUP BY status",
                ) && let Ok(mut rows) = stmt.query([])
                {
                    while let Ok(Some(row)) = rows.next() {
                        if let (Ok(status), Ok(count)) =
                            (row.get::<_, String>(0), row.get::<_, i64>(1))
                        {
                            match status.as_str() {
                                "pending" => snap.pending = count,
                                "in_progress" => snap.in_progress = count,
                                "done" => snap.done = count,
                                _ => {}
                            }
                        }
                    }
                }
                snap.cache_entries = conn
                    .prepare_cached("SELECT COUNT(*) FROM link_cache")
                    .and_then(|mut s| s.query_row([], |row| row.get(0)))
                    .unwrap_or(-1);
                snap.live_edits = conn
                    .prepare_cached("SELECT COUNT(*) FROM edit_messages")
                    .and_then(|mut s| s.query_row([], |row| row.get(0)))
                    .unwrap_or(-1);
                Ok(snap)
            },
        )
        .await
    }
}

/// Consolidated DB status metrics collected in a single connection checkout.
#[derive(Clone, Copy, Debug)]
pub struct DbStatusSnapshot {
    pub ok: bool,
    pub pending: i64,
    pub in_progress: i64,
    pub done: i64,
    pub cache_entries: i64,
    pub live_edits: i64,
}

impl Default for DbStatusSnapshot {
    fn default() -> Self {
        Self {
            ok: false,
            pending: 0,
            in_progress: 0,
            done: 0,
            cache_entries: -1,
            live_edits: -1,
        }
    }
}

impl PoolInner {
    /// Reuses an idle connection or opens a fresh one.
    fn acquire(&self) -> rusqlite::Result<Connection> {
        if let Some(conn) = self.idle.lock().pop() {
            return Ok(conn);
        }
        open_pooled_conn(&self.path)
    }

    /// Returns a connection to the pool (dropped when the pool is full).
    fn release(&self, conn: Connection) {
        let mut idle = self.idle.lock();
        if idle.len() < POOL_SIZE {
            idle.push(conn);
        }
    }
}

/// Opens a pooled connection with per-connection pragmas only.
///
/// `journal_mode=WAL` is a persistent database-level setting applied once by
/// [`open_db`]; skipping it here avoids taking a write lock every time the pool
/// grows.
fn open_pooled_conn(path: &str) -> rusqlite::Result<Connection> {
    let conn = Connection::open(path)?;
    conn.busy_timeout(Duration::from_secs(5))?;
    // synchronous = NORMAL is safe and recommended under WAL, avoiding an extra
    // fsync on every commit; temp_store = MEMORY keeps temp B-trees off disk;
    // cache_size = -8000 gives each connection an 8 MiB page cache.
    conn.pragma_update(None, "synchronous", "NORMAL")?;
    conn.pragma_update(None, "temp_store", "MEMORY")?;
    conn.pragma_update(None, "cache_size", -8000)?;
    Ok(conn)
}

/// Opens the shared DB with WAL enabled and per-connection pragmas.
pub fn open_db(path: &str) -> rusqlite::Result<Connection> {
    let conn = open_pooled_conn(path)?;
    // WAL lets readers run alongside writer leases instead of blocking on
    // the rollback journal.
    conn.pragma_update(None, "journal_mode", "WAL")?;
    Ok(conn)
}

/// Opens the shared DB file, runs the merged schema for all three tables and
/// returns a pool for it. One call per process in production (the stores
/// share the returned pool); tests call it per tempdir. The file's directory
/// must exist already — [`crate::handlers::db_path`] is what creates it, and
/// it is the only caller that takes a path it did not get from a tempdir.
pub fn open_store(path: &str) -> rusqlite::Result<Arc<DbPool>> {
    let mut conn = open_db(path)?;
    schema_init(&conn)?;
    migrate(&mut conn)?;
    Ok(Arc::new(DbPool::new(path)))
}

/// Schema migrations, applied in order and tracked by `PRAGMA user_version`
/// (the index in this array + 1 is the version a statement brings the
/// database to). Append only — never edit or reorder an entry, or databases
/// already past it would skip or repeat work.
const MIGRATIONS: &[&str] = &[
    // 1: lease fencing. A worker's write-backs (`delete`/`reschedule`/the
    // lease heartbeat) are guarded by the token it was leased with, so a
    // lease that expired and was re-leased by another worker can no longer be
    // written by its former holder — which used to duplicate a send or drop
    // the new holder's retry state, silently.
    "ALTER TABLE tasks ADD COLUMN lease_token TEXT",
    // 2: the 300 s sweep prunes the link cache by `created_at`
    // (`DELETE FROM link_cache WHERE created_at < ?`). Without an index that
    // is a full scan of every post sent inside the TTL window — up to a week
    // of them — on every sweep; the `url` primary key cannot serve it.
    "CREATE INDEX IF NOT EXISTS idx_link_cache_created_at ON link_cache(created_at)",
    // 3: move ephemeral edit-before-forward prompts out of `chat_state`'s
    // JSON blob into an indexed table so the 300 s expiry sweep queries
    // `created_at <= ?` instead of scanning and deserializing every chat row.
    "CREATE TABLE IF NOT EXISTS edit_messages (\
     chat_id INTEGER NOT NULL, \
     prompt_message_id INTEGER NOT NULL, \
     payload TEXT NOT NULL, \
     created_at INTEGER NOT NULL, \
     PRIMARY KEY (chat_id, prompt_message_id)\
     ); \
     CREATE INDEX IF NOT EXISTS idx_edit_messages_created_at ON edit_messages(created_at);",
];

/// Moves any existing `edit_message` entries out of `chat_state.payload` into
/// the normalized `edit_messages` table inside migration 3's transaction.
fn backfill_edit_messages(tx: &Transaction<'_>) -> rusqlite::Result<()> {
    let rows: Vec<(String, String)> = {
        let mut stmt = tx.prepare("SELECT chat_id, payload FROM chat_state")?;
        let mapped = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
        mapped.collect::<rusqlite::Result<Vec<_>>>()?
    };
    for (chat_id_str, payload) in rows {
        let Ok(chat_id) = chat_id_str.parse::<i64>() else {
            continue;
        };
        let Ok(mut root) = serde_json::from_str::<serde_json::Value>(&payload) else {
            continue;
        };
        let Some(map) = root.get_mut("edit_message").and_then(|v| v.as_object_mut()) else {
            continue;
        };
        if map.is_empty() {
            continue;
        }
        for (prompt_key, entry_val) in map.iter() {
            let Ok(prompt_id) = prompt_key.parse::<i64>() else {
                continue;
            };
            let created_at = entry_val
                .get("created_at")
                .and_then(|v| v.as_i64())
                .unwrap_or(0);
            let entry_json = serde_json::to_string(entry_val).expect("edit entry serializes");
            tx.execute(
                "INSERT OR REPLACE INTO edit_messages (chat_id, prompt_message_id, payload, created_at) \
                 VALUES (?1, ?2, ?3, ?4)",
                params![chat_id, prompt_id, entry_json, created_at],
            )?;
        }
        map.clear();
        let cleaned = serde_json::to_string(&root).expect("chat_state serializes");
        tx.execute(
            "UPDATE chat_state SET payload = ?1 WHERE chat_id = ?2",
            params![cleaned, chat_id_str],
        )?;
    }
    Ok(())
}

/// Brings an existing database up to [`MIGRATIONS`]. Idempotent: a database
/// already at the latest version does no work.
fn migrate(conn: &mut Connection) -> rusqlite::Result<()> {
    let version: i64 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    for (index, statement) in MIGRATIONS.iter().enumerate() {
        let target = index as i64 + 1;
        if version >= target {
            continue;
        }
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute_batch(statement)?;
        if target == 3 {
            backfill_edit_messages(&tx)?;
        }
        tx.execute_batch(&format!("PRAGMA user_version = {target}"))?;
        tx.commit()?;
    }
    Ok(())
}

/// Creates the `tasks`, `chat_state` and `link_cache` tables (idempotent).
/// The three stores used to own their own schema; keeping it in one place
/// means one initialization for the whole database file.
///
/// This is the **baseline** schema (version 0): a fresh database is created
/// exactly like this, and anything that must *change* an existing one is
/// appended to [`MIGRATIONS`] instead of being edited in here — otherwise a
/// database created before the change would never gain the new column and a
/// freshly created one would try to apply the migration a second time.
pub fn schema_init(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS tasks (id TEXT PRIMARY KEY, payload TEXT NOT NULL, \
         run_after REAL NOT NULL, attempts INTEGER NOT NULL, status TEXT NOT NULL, \
         locked_until REAL NOT NULL, created_at REAL NOT NULL); \
         CREATE INDEX IF NOT EXISTS idx_tasks_pending ON tasks(status, run_after); \
         CREATE TABLE IF NOT EXISTS chat_state (chat_id TEXT PRIMARY KEY, payload TEXT NOT NULL); \
         CREATE TABLE IF NOT EXISTS link_cache (url TEXT PRIMARY KEY, payload TEXT NOT NULL, \
         created_at REAL NOT NULL);",
    )
}

/// Unix timestamp in fractional seconds. Shared by the queue, chat store and
/// link cache (previously four private copies).
pub fn now_f64() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

/// Unix timestamp in whole seconds. Same clock as [`now_f64`], for fields
/// that store integer seconds (chat-state expiry, edit prompts).
pub fn unix_now() -> i64 {
    now_f64() as i64
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;

    /// The schema as it shipped *before* the first migration: what an existing
    /// deployment has on disk when it starts on the new binary. Written out
    /// literally rather than derived from `schema_init`, so an edit to the
    /// baseline shows up here instead of being followed silently.
    const V0_SCHEMA: &str = "CREATE TABLE tasks (id TEXT PRIMARY KEY, payload TEXT NOT NULL, \
         run_after REAL NOT NULL, attempts INTEGER NOT NULL, status TEXT NOT NULL, \
         locked_until REAL NOT NULL, created_at REAL NOT NULL); \
         CREATE INDEX idx_tasks_pending ON tasks(status, run_after); \
         CREATE TABLE chat_state (chat_id TEXT PRIMARY KEY, payload TEXT NOT NULL); \
         CREATE TABLE link_cache (url TEXT PRIMARY KEY, payload TEXT NOT NULL, \
         created_at REAL NOT NULL);";

    /// The migrations that have already shipped, verbatim. Appending is the only
    /// allowed change: editing one that a database has already applied leaves
    /// deployments on different schemas with nothing to notice it — the version
    /// counter says "done" and skips the new text.
    const SHIPPED_MIGRATIONS: &[&str] = &[
        "ALTER TABLE tasks ADD COLUMN lease_token TEXT",
        "CREATE INDEX IF NOT EXISTS idx_link_cache_created_at ON link_cache(created_at)",
        "CREATE TABLE IF NOT EXISTS edit_messages (\
         chat_id INTEGER NOT NULL, \
         prompt_message_id INTEGER NOT NULL, \
         payload TEXT NOT NULL, \
         created_at INTEGER NOT NULL, \
         PRIMARY KEY (chat_id, prompt_message_id)\
         ); \
         CREATE INDEX IF NOT EXISTS idx_edit_messages_created_at ON edit_messages(created_at);",
    ];

    fn columns(conn: &Connection, table: &str) -> Vec<String> {
        let mut stmt = conn
            .prepare(&format!("PRAGMA table_info({table})"))
            .unwrap();
        let mut names: Vec<String> = stmt
            .query_map([], |row| row.get::<_, String>(1))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        names.sort();
        names
    }

    fn user_version(conn: &Connection) -> i64 {
        conn.query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap()
    }

    fn temp_db_path(name: &str) -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(name);
        (dir, path)
    }

    #[tokio::test]
    async fn a_pre_migration_database_upgrades_and_keeps_its_rows() {
        let (_dir, path) = temp_db_path("old.db");
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(V0_SCHEMA).unwrap();
            conn.execute(
                "INSERT INTO tasks (id, payload, run_after, attempts, status, locked_until, created_at) \
                 VALUES ('task_old', '{\"chat_id\":1}', 0, 0, 'pending', 0, 0)",
                [],
            )
            .unwrap();
            assert_eq!(user_version(&conn), 0, "the fixture starts un-migrated");
            assert!(
                !columns(&conn, "tasks").contains(&"lease_token".to_string()),
                "the fixture is the pre-migration shape"
            );
        }

        let pool = open_store(path.to_str().unwrap()).unwrap();
        pool.with_conn(|conn| {
            assert_eq!(user_version(conn), MIGRATIONS.len() as i64);
            let mut expected = vec![
                "id",
                "payload",
                "run_after",
                "attempts",
                "status",
                "locked_until",
                "created_at",
                "lease_token",
            ];
            expected.sort();
            assert_eq!(
                columns(conn, "tasks"),
                expected,
                "an upgrade must add the migration's column and nothing else"
            );
            let payload: String = conn
                .query_row(
                    "SELECT payload FROM tasks WHERE id = 'task_old'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(payload, "{\"chat_id\":1}", "rows survive the upgrade");
            // The link-cache prune's index arrives with the migrations (the
            // baseline schema has none): without it every sweep scans the
            // whole table.
            let index: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master \
                     WHERE type = 'index' AND name = 'idx_link_cache_created_at'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(index, 1, "the migration's index must exist");
            Ok(())
        })
        .await
        .unwrap();
    }

    #[test]
    fn shipped_migrations_are_frozen() {
        assert!(
            MIGRATIONS.len() >= SHIPPED_MIGRATIONS.len(),
            "migrations were removed or reordered, not appended"
        );
        for (index, (shipped, current)) in SHIPPED_MIGRATIONS.iter().zip(MIGRATIONS).enumerate() {
            assert_eq!(
                shipped,
                current,
                "migration {} already shipped: append a new one instead of editing it",
                index + 1
            );
        }
    }

    #[tokio::test]
    async fn a_fresh_database_lands_at_the_latest_version() {
        let (_dir, path) = temp_db_path("fresh.db");
        let pool = open_store(path.to_str().unwrap()).unwrap();
        // Every migration is applied on creation, so a deployment that only ever
        // saw fresh databases is on the same schema as an upgraded one.
        pool.with_conn(|conn| {
            assert_eq!(user_version(conn), MIGRATIONS.len() as i64);
            Ok(())
        })
        .await
        .unwrap();
        // Opening the same file again is a no-op (the version gate skips it).
        open_store(path.to_str().unwrap()).unwrap();
    }

    #[tokio::test]
    async fn migration_3_backfills_edit_messages_and_wal_helpers_work() {
        let (_dir, path) = temp_db_path("v2.db");
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(V0_SCHEMA).unwrap();
            conn.execute_batch(
                "ALTER TABLE tasks ADD COLUMN lease_token TEXT;
                 CREATE INDEX idx_link_cache_created_at ON link_cache(created_at);
                 PRAGMA user_version = 2;",
            )
            .unwrap();
            let legacy_chat = serde_json::json!({
                "forward_channel_id": -100,
                "edit_before_forward": true,
                "edit_message": {
                    "77": {
                        "url": "https://x.com/u/status/1",
                        "chat_id": 10,
                        "forward_message_ids": [99],
                        "template": "tpl",
                        "created_at": 12345
                    }
                },
                "template": { "tpl": "[]" },
                "message_format": {}
            });
            conn.execute(
                "INSERT INTO chat_state (chat_id, payload) VALUES ('10', ?1)",
                params![legacy_chat.to_string()],
            )
            .unwrap();
        }

        let pool = open_store(path.to_str().unwrap()).unwrap();
        assert!(pool.wal_checkpoint().await.is_some());
        pool.with_conn(|conn| {
            assert_eq!(user_version(conn), MIGRATIONS.len() as i64);
            let (entry_payload, created_at): (String, i64) = conn.query_row(
                "SELECT payload, created_at FROM edit_messages WHERE chat_id = 10 AND prompt_message_id = 77",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            assert_eq!(created_at, 12345);
            assert!(entry_payload.contains("https://x.com/u/status/1"));

            let cleaned: String = conn.query_row(
                "SELECT payload FROM chat_state WHERE chat_id = '10'",
                [],
                |row| row.get(0),
            )?;
            let val: serde_json::Value = serde_json::from_str(&cleaned).unwrap();
            assert!(val["edit_message"].as_object().unwrap().is_empty());
            assert_eq!(val["forward_channel_id"], -100);
            Ok(())
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn with_conn_discards_errored_or_non_autocommit_connections() {
        let (_dir, path) = temp_db_path("hygiene.db");
        let pool = open_store(path.to_str().unwrap()).unwrap();

        // Healthy call returns connection to the idle list.
        pool.with_conn(|conn| conn.query_row("SELECT 1", [], |row| row.get::<_, i64>(0)))
            .await
            .unwrap();
        assert_eq!(pool.inner.idle.lock().len(), 1);

        // Errored closure discards the connection instead of reusing it.
        let err = pool
            .with_conn(|conn| conn.execute("SELECT * FROM nonexistent_table", []))
            .await;
        assert!(err.is_err());
        assert_eq!(
            pool.inner.idle.lock().len(),
            0,
            "errored connection must not be returned to the idle pool"
        );

        // A closure that leaves an uncommitted transaction open is also dropped.
        pool.with_conn(|conn| {
            conn.execute_batch("BEGIN")?;
            Ok(())
        })
        .await
        .unwrap();
        assert_eq!(
            pool.inner.idle.lock().len(),
            0,
            "connection with open transaction must not be returned to the idle pool"
        );

        // Subsequent queries open a fresh clean connection and succeed.
        assert!(pool.health_check().await);
        assert_eq!(pool.inner.idle.lock().len(), 1);

        // status_snapshot reflects table counts and with_conn_or falls back on SQL error.
        let snap = pool.status_snapshot().await;
        assert!(snap.ok);
        assert_eq!(snap.pending, 0);
        assert_eq!(snap.in_progress, 0);
        assert_eq!(snap.cache_entries, 0);
        let fallback = pool
            .with_conn_or(log::Level::Debug, "test fallback", 42i64, |conn| {
                conn.query_row("SELECT * FROM no_such_table", [], |r| r.get(0))
            })
            .await;
        assert_eq!(fallback, 42);
    }
}
