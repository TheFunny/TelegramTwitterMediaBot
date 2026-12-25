//! Generic persistent task queue backed by SQLite (table `tasks`).
//!
//! Concepts kept from the Python `utils/task_queue.py` (untrusted, redesigned):
//! the table schema, the lease/lock/recovery model, and the retry→dead-letter
//! flow. The Python dict-mutation hack (attempts inside the payload) is
//! replaced by dedicated columns.

use crate::db::now_f64;
use parking_lot::Mutex;
use rusqlite::{TransactionBehavior, params};
use serde_json::Value;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;
use tokio::sync::Notify;
use tokio::task::JoinHandle;

pub const MAX_RETRIES: u32 = 2;

/// Attempts for a *terminal* row write (delete / reschedule). These are not
/// like a task retry: failing them leaves the row in `in_progress`, where the
/// expiry sweep can re-run a task that already ran, so a contended DB gets a
/// few quick chances before the caller falls back to a terminal state.
const TERMINAL_WRITE_ATTEMPTS: u32 = 3;

/// 100ms, 200ms, … between terminal write attempts.
fn terminal_write_backoff(attempt: u32) -> Duration {
    Duration::from_millis(100 * (1u64 << attempt.min(4)))
}
pub const LOCK_TTL_SECONDS: f64 = 120.0;

/// Heartbeat cadence: a running handler's lease is re-extended this often.
const HEARTBEAT_SECONDS: f64 = 30.0;

/// Whether a failed heartbeat must abandon the attempt. The lease was last
/// confirmed `secs_since_confirmed` ago and expires `LOCK_TTL_SECONDS` after
/// that; if the next beat would land at or past expiry, another worker may
/// already re-lease the row, so the attempt has to stop before then.
fn heartbeat_failure_is_fatal(secs_since_confirmed: f64) -> bool {
    secs_since_confirmed + HEARTBEAT_SECONDS >= LOCK_TTL_SECONDS
}

tokio::task_local! {
    /// The lease of the attempt running on this worker task. A handler reads it
    /// (via [`lease_still_held`]) to verify with a fresh DB read that it still
    /// owns the row before running side effects a re-lease would duplicate.
    static CURRENT_LEASE: Lease;
}

/// Handle to the row lease one queue attempt runs under.
#[derive(Clone)]
pub struct Lease {
    pool: Arc<crate::db::DbPool>,
    id: String,
    token: String,
}

impl Lease {
    /// Whether this attempt still owns the row. A fresh read on purpose: while
    /// a stalled attempt sits between heartbeats its lease can expire and be
    /// re-leased by the sweep, and only the DB knows.
    pub async fn still_held(&self) -> bool {
        let id = self.id.clone();
        let token = self.token.clone();
        self.pool
            .with_conn_or(
                log::Level::Warn,
                "queue lease check failed",
                false,
                move |conn| {
                    conn.prepare_cached(
                        "SELECT EXISTS(SELECT 1 FROM tasks \
                         WHERE id=?1 AND status='in_progress' AND lease_token=?2)",
                    )?
                    .query_row(params![id, token], |row| row.get::<_, bool>(0))
                },
            )
            .await
    }
}

/// Whether the attempt running on this worker task still owns its row. Answers
/// `true` outside a queue worker (a direct handler call, as in tests), so a
/// caller never skips its effects for want of a lease.
pub async fn lease_still_held() -> bool {
    match CURRENT_LEASE.try_with(|lease| lease.clone()) {
        Ok(lease) => lease.still_held().await,
        Err(_) => true,
    }
}

/// Runs `f` with a lease installed as the current worker lease. Test-only seam
/// for driving a handler's lease check without a live worker loop.
#[cfg(test)]
pub(crate) async fn scope_lease_for_test<F: Future>(
    pool: Arc<crate::db::DbPool>,
    id: &str,
    token: &str,
    f: F,
) -> F::Output {
    let lease = Lease {
        pool,
        id: id.to_string(),
        token: token.to_string(),
    };
    CURRENT_LEASE.scope(lease, f).await
}

/// Number of concurrent worker loops. Tasks are independent (retries and
/// forward resumes); leases serialize row claims via SQLite transactions, so
/// extra workers drain backlogs faster. Each worker can be mid-send to
/// Telegram at the same time as handler tasks, so keep this modest.
const QUEUE_WORKERS: usize = 4;

/// What a handler returns instead of throwing. The payload it carries is the
/// (possibly updated) task state to persist for the next attempt.
pub enum QueueError {
    /// Reschedule with the given delay; after `MAX_RETRIES` attempts the task
    /// is dead-lettered instead.
    Retryable { delay_seconds: f64, payload: Value },
    /// Give up now.
    Permanent { message: String, payload: Value },
}

type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;
type Handler = dyn Fn(Value) -> BoxFuture<'static, Result<(), QueueError>> + Send + Sync;
type DeadLetter = dyn Fn(Value, String) -> BoxFuture<'static, ()> + Send + Sync;

pub struct PersistentTaskQueue {
    pool: std::sync::Arc<crate::db::DbPool>,
    /// Wakes the workers when a row becomes leasable. `notify_one` stores a
    /// permit, so nothing else may share it: a waiter that is not a worker
    /// (the sweep) can consume the permit and leave the due row pending until
    /// the next enqueue.
    notify: Arc<Notify>,
    /// Wakes the lease-expiry sweep; `stop` is the only producer.
    sweep_notify: Arc<Notify>,
    stop: Arc<AtomicBool>,
    worker: Mutex<Vec<JoinHandle<()>>>,
    counter: AtomicU64,
}

struct LeasedRow {
    id: String,
    payload: Arc<str>,
    attempts: i32,
    /// Random token for *this* lease. Every write-back the worker makes is
    /// guarded by it, so a lease that expired (heartbeat starved, host
    /// suspended) and was re-leased by another worker cannot be written by
    /// its former holder.
    lease_token: String,
}

enum LeaseAttempt {
    Leased(LeasedRow),
    NextDue(Option<f64>),
}

/// The row is no longer ours: its lease expired and another worker took it.
/// The former holder must not write anything back — a `delete` would erase the
/// new holder's row (or a `reschedule` would overwrite its retry state) — so
/// the attempt stops at the next heartbeat instead.
struct LeaseLost;

/// Owned worker state so the spawned loop does not borrow the queue handle.
#[derive(Clone)]
struct QueueWorker {
    pool: std::sync::Arc<crate::db::DbPool>,
    notify: Arc<Notify>,
    stop: Arc<AtomicBool>,
    handler: Arc<Handler>,
    dead_letter: Arc<DeadLetter>,
}

/// Resets rows left `in_progress` with an expired lock TTL back to `pending`
/// so they can be leased again (crash/panic recovery). Returns how many rows
/// came back, which is what decides whether a worker needs waking.
fn recover_update(conn: &rusqlite::Connection) -> rusqlite::Result<usize> {
    conn.prepare_cached(
        "UPDATE tasks SET status='pending', locked_until=0 WHERE status='in_progress' AND locked_until < ?1",
    )?
    .execute(params![now_f64()])
}

/// Runs [`recover_update`] and wakes a worker when something actually came
/// back. A recovered row is due immediately, but every worker may be parked on
/// `notify` — with no pending row there is no `earliest_run_after` to sleep on
/// — so without this the recovered task waits for the next unrelated enqueue.
/// Same permit semantics as `enqueue`: `notify_one` stores a permit when no
/// worker is registered.
async fn recover_expired(pool: &std::sync::Arc<crate::db::DbPool>, notify: &Notify) {
    match pool.with_conn(move |conn| recover_update(conn)).await {
        Ok(recovered) if recovered > 0 => {
            log::warn!("queue: recovered {recovered} row(s) from an expired lease");
            for _ in 0..recovered.min(QUEUE_WORKERS) {
                notify.notify_one();
            }
        }
        Ok(_) => {}
        Err(e) => log::error!("queue recovery failed: {e}"),
    }
}

/// Base delay × 2^attempts (attempts = retries already done), capped at 300s.
/// Applied at the queue layer so the attempt count actually reaches the
/// backoff computation. The cap only ever scales *up*: a delay the server
/// asked for (Telegram `RetryAfter`) must not be shortened, retrying earlier
/// than allowed just re-triggers the flood control it came from.
fn scaled_retry_delay(base: f64, attempts: i32) -> f64 {
    (base * 2f64.powi(attempts)).min(300.0).max(base)
}

impl PersistentTaskQueue {
    /// Wraps the shared DB pool; the schema is initialized once by
    /// [`crate::db::open_store`] (all three stores share the pool).
    pub fn new(pool: std::sync::Arc<crate::db::DbPool>) -> Self {
        Self {
            pool,
            notify: Arc::new(Notify::new()),
            sweep_notify: Arc::new(Notify::new()),
            stop: Arc::new(AtomicBool::new(false)),
            worker: Mutex::new(Vec::new()),
            counter: AtomicU64::new(0),
        }
    }

    /// Starts the worker loops. Also recovers rows left `in_progress` by a
    /// previous process (lease expired).
    pub async fn start<H, F, D, G>(&self, handler: H, dead_letter: D)
    where
        H: Fn(Value) -> F + Send + Sync + 'static,
        F: Future<Output = Result<(), QueueError>> + Send + 'static,
        D: Fn(Value, String) -> G + Send + Sync + 'static,
        G: Future<Output = ()> + Send + 'static,
    {
        let handler: Arc<Handler> = Arc::new(move |payload| Box::pin(handler(payload)));
        let dead_letter: Arc<DeadLetter> =
            Arc::new(move |payload, message| Box::pin(dead_letter(payload, message)));
        recover_expired(&self.pool, &self.notify).await;
        let mut handles = Vec::with_capacity(QUEUE_WORKERS + 1);
        for _ in 0..QUEUE_WORKERS {
            let worker = QueueWorker {
                pool: std::sync::Arc::clone(&self.pool),
                notify: Arc::clone(&self.notify),
                stop: Arc::clone(&self.stop),
                handler: Arc::clone(&handler),
                dead_letter: Arc::clone(&dead_letter),
            };
            handles.push(tokio::spawn(worker.run_loop_supervised()));
        }
        // Periodic lease-expiry sweep: recovers rows a crashed/panicked
        // worker left `in_progress` (the lock TTL bounds the wait). Its own
        // notify (not the workers'): sharing that one let this task consume a
        // `notify_one` permit meant for a worker, which then slept through a
        // due row until some later event. Only `stop` wakes it.
        let sweep_pool = std::sync::Arc::clone(&self.pool);
        let sweep_notify = Arc::clone(&self.sweep_notify);
        let sweep_stop = Arc::clone(&self.stop);
        let sweep_workers = Arc::clone(&self.notify);
        handles.push(tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(30));
            loop {
                let notified = sweep_notify.notified();
                tokio::pin!(notified);
                // Register before re-checking stop (same rule as the worker
                // loop): a stop() landing between the previous iteration and
                // here would wake nobody, and the sweep would sit out a full
                // 30s tick — long enough for the shutdown timeout to treat the
                // drain as stuck.
                notified.as_mut().enable();
                if sweep_stop.load(Ordering::Relaxed) {
                    break;
                }
                tokio::select! {
                    _ = &mut notified => {}
                    _ = interval.tick() => {}
                }
                if sweep_stop.load(Ordering::Relaxed) {
                    break;
                }
                recover_expired(&sweep_pool, &sweep_workers).await;
            }
        }));
        *self.worker.lock() = handles;
    }

    pub async fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
        self.notify.notify_waiters();
        self.sweep_notify.notify_waiters();
        let handles = std::mem::take(&mut *self.worker.lock());
        for handle in handles {
            let _ = handle.await;
        }
    }

    /// Persists a task. `run_after` is an absolute unix timestamp (seconds).
    /// Notifies the worker only after the insert has committed, so the worker
    /// never wakes to an invisible row.
    pub async fn enqueue(&self, payload: Value, run_after: f64) -> rusqlite::Result<()> {
        let id = format!(
            "task_{}_{}",
            (now_f64() * 1000.0) as u64,
            self.counter.fetch_add(1, Ordering::Relaxed)
        );
        let payload = payload.to_string();
        log::debug!("enqueued {id} (run_after {run_after:.1})");
        self.pool
            .with_conn(move |conn| {
                conn.prepare_cached(
                    "INSERT OR REPLACE INTO tasks (id, payload, run_after, attempts, status, locked_until, created_at) \
                     VALUES (?1, ?2, ?3, 0, 'pending', 0, ?4)",
                )?
                .execute(params![id, payload, run_after, now_f64()])?;
                Ok(())
            })
            .await?;
        // `notify_one` stores a permit when no worker is registered, so a
        // notification fired between a worker's DB reads and its `notified()`
        // registration is not lost (notify_waiters would drop it). The
        // awakened worker re-leases and finds the new row.
        self.notify.notify_one();
        Ok(())
    }

    /// Pending task count and the oldest `run_after`, for the periodic sweep's
    /// health line. Deliberately separate from the worker's own
    /// `earliest_run_after`: that one runs on every idle worker cycle and must
    /// stay a single indexed `MIN`, while the count is only asked for once per
    /// sweep.
    /// `(id, payload)` of every row that can still run (`pending`,
    /// `in_progress`). The startup repair reads these before the workers start:
    /// with no worker running, no row can be leased while it writes.
    pub async fn runnable_rows(&self) -> rusqlite::Result<Vec<(String, String)>> {
        self.pool
            .with_conn(|conn| {
                let mut stmt = conn.prepare(
                    "SELECT id, payload FROM tasks WHERE status IN ('pending', 'in_progress') ORDER BY run_after",
                )?;
                let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
                rows.collect::<rusqlite::Result<Vec<(String, String)>>>()
            })
            .await
    }

    /// Replaces a runnable row's payload and restarts its attempt budget: the
    /// new payload is a fresh delivery of the same task, so the retries it has
    /// already spent do not carry over. Startup repair only — a worker's
    /// write-back is lease-token guarded instead (`replace_payload` cannot race
    /// one: it runs before any worker does).
    pub async fn replace_payload(&self, id: &str, payload: &Value) -> rusqlite::Result<bool> {
        let logged_id = id.to_string();
        let (id, payload) = (id.to_string(), payload.to_string());
        let result = self
            .pool
            .with_conn(move |conn| {
                let affected = conn.execute(
                    "UPDATE tasks SET payload=?1, attempts=0, run_after=?2, status='pending', locked_until=0 \
                     WHERE id=?3 AND status IN ('pending', 'in_progress')",
                    params![payload, now_f64(), id],
                )?;
                Ok(affected == 1)
            })
            .await?;
        if !result {
            log::warn!("queue: row {logged_id} vanished before its payload could be replaced");
        }
        Ok(result)
    }

    /// Removes an unrepairable runnable row (startup repair only — runs before
    /// any worker exists).
    pub async fn delete_row(&self, id: &str) -> rusqlite::Result<bool> {
        let id = id.to_string();
        self.pool
            .with_conn(move |conn| {
                let affected = conn.execute(
                    "DELETE FROM tasks WHERE id = ?1 AND status IN ('pending', 'in_progress')",
                    params![id],
                )?;
                Ok(affected == 1)
            })
            .await
    }

    /// Removes `'done'` tombstone rows left by fallback completion updates.
    pub async fn prune_done(&self) -> usize {
        self.pool
            .with_conn_or(log::Level::Warn, "queue done prune failed", 0, |conn| {
                conn.prepare_cached("DELETE FROM tasks WHERE status='done'")?
                    .execute([])
            })
            .await
    }

    pub async fn pending_backlog(&self) -> Option<(i64, f64)> {
        self.pool
            .with_conn_or(
                log::Level::Error,
                "queue backlog query failed",
                None,
                |conn| {
                    let (count, oldest) = conn
                        .prepare_cached(
                            "SELECT COUNT(*), MIN(run_after) FROM tasks WHERE status='pending'",
                        )?
                        .query_row([], |row| {
                            Ok((row.get::<_, i64>(0)?, row.get::<_, Option<f64>>(1)?))
                        })?;
                    Ok(match oldest {
                        Some(oldest) if count > 0 => Some((count, oldest)),
                        _ => None,
                    })
                },
            )
            .await
    }
}

/// Last-resort terminal state for a row whose `DELETE` would not go through:
/// `done` is invisible to `lease_next` (`status='pending'`), to the expiry
/// sweep (`status='in_progress'`) and to the backlog line, so a task that
/// already ran cannot be leased and run again. Token-guarded like every other
/// write-back: `Ok(false)` means the row was re-leased and is not ours to
/// tombstone.
async fn mark_done(
    pool: &std::sync::Arc<crate::db::DbPool>,
    id: &str,
    lease_token: &str,
) -> rusqlite::Result<bool> {
    let id = id.to_string();
    let lease_token = lease_token.to_string();
    pool.with_conn(move |conn| {
        let affected = conn
            .prepare_cached(
                "UPDATE tasks SET status='done', locked_until=0 \
                 WHERE id = ?1 AND lease_token = ?2 AND status='in_progress'",
            )?
            .execute(params![id, lease_token])?;
        Ok(affected == 1)
    })
    .await
}

/// Lazy log context for a leased queue task: captures `chat_id` and raw
/// `source_url` cheaply before `payload` is moved into the handler, and only
/// runs `log_key` (site URL regex matching) when a log line actually formats it.
struct RowFields {
    chat: Option<i64>,
    source_url: Option<String>,
}

impl RowFields {
    fn from_payload(payload: &Value) -> Self {
        let chat = payload
            .get("chat_id")
            .or_else(|| payload.get("from_chat_id"))
            .and_then(Value::as_i64);
        let source_url = payload
            .get("source_url")
            .and_then(Value::as_str)
            .map(str::to_string);
        Self { chat, source_url }
    }
}

#[cfg(test)]
fn row_fields(payload: &Value) -> String {
    RowFields::from_payload(payload).to_string()
}

impl std::fmt::Display for RowFields {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let key = self.source_url.as_deref().map(crate::handlers::log_key);
        match (self.chat, key) {
            (Some(chat), Some(key)) => write!(f, "chat={chat} [key={key}]"),
            (Some(chat), None) => write!(f, "chat={chat}"),
            (None, Some(key)) => write!(f, "[key={key}]"),
            (None, None) => Ok(()),
        }
    }
}

/// Base delay (in seconds) before retrying a task whose worker panicked.
/// Shortened in unit tests so panic-retry coverage runs without waiting seconds
/// of wall-clock time.
#[cfg(not(test))]
const PANIC_RETRY_BASE_DELAY_SECS: f64 = 1.0;
#[cfg(test)]
const PANIC_RETRY_BASE_DELAY_SECS: f64 = 0.001;

impl QueueWorker {
    /// Supervised worker: the inner loop runs in its own task so a panic
    /// (e.g. inside a handler or a DB closure) kills only that task; the
    /// supervisor respawns it until stop is set. The row a dead worker had
    /// leased is recovered by the periodic sweep once its lock TTL expires.
    async fn run_loop_supervised(self) {
        while !self.stop.load(Ordering::Relaxed) {
            let worker = self.clone();
            if let Err(e) = tokio::spawn(async move { worker.run_loop().await }).await {
                log::error!("queue worker panicked, restarting: {e}");
            }
        }
    }

    async fn run_loop(self) {
        while !self.stop.load(Ordering::Relaxed) {
            match self.lease_or_next_due().await {
                Ok(LeaseAttempt::Leased(row)) => {
                    let id = row.id.clone();
                    let token = row.lease_token.clone();
                    let raw_payload = Arc::clone(&row.payload);
                    let attempts = row.attempts;
                    let worker = self.clone();
                    if let Err(e) = tokio::spawn(async move { worker.process(row).await }).await {
                        // Parse the raw payload only when the task actually
                        // panicked instead of eagerly parsing on every run.
                        let payload: Value =
                            serde_json::from_str(&raw_payload).unwrap_or(Value::Null);
                        self.recover_panicked_row(&id, &token, payload, attempts, e)
                            .await;
                    }
                }
                Ok(LeaseAttempt::NextDue(wait_until)) => {
                    let notified = self.notify.notified();
                    tokio::pin!(notified);
                    notified.as_mut().enable();
                    if self.stop.load(Ordering::Relaxed) {
                        return;
                    }
                    match wait_until {
                        Some(until) => {
                            let delay = (until - now_f64()).max(0.0);
                            tokio::select! {
                                _ = &mut notified => {}
                                _ = tokio::time::sleep(Duration::from_secs_f64(delay)) => {}
                            }
                        }
                        None => notified.await,
                    }
                }
                Err(e) => {
                    log::error!("queue lease failed: {e}");
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
            }
        }
    }

    /// Turns a handler panic into one normal attempt outcome: retry with the
    /// same parsed JSON payload while budget remains, then delete and dead-letter
    /// it. Keeping the payload as a JSON value preserves cache/source fields
    /// used by the dead-letter callback.
    async fn recover_panicked_row(
        &self,
        id: &str,
        lease_token: &str,
        payload: Value,
        attempts: i32,
        error: tokio::task::JoinError,
    ) {
        log::error!("queue task {id} panicked: {error}");
        if attempts as u32 >= MAX_RETRIES {
            let message = "queue worker panicked".to_string();
            if self.delete_row(id, lease_token).await {
                (self.dead_letter)(payload, message).await;
            }
        } else {
            self.reschedule(
                id,
                lease_token,
                payload,
                scaled_retry_delay(PANIC_RETRY_BASE_DELAY_SECS, attempts),
                attempts + 1,
            )
            .await;
        }
    }

    /// Probes for a due pending row and leases it in one `with_conn` call.
    ///
    /// Runs a lightweight read-only `MIN(run_after)` probe first so idle
    /// workers (empty queue or only future-scheduled tasks) never acquire
    /// SQLite's global `BEGIN IMMEDIATE` write lock and never need a second
    /// `spawn_blocking` round trip to compute their sleep deadline.
    async fn lease_or_next_due(&self) -> Result<LeaseAttempt, rusqlite::Error> {
        self.pool
            .with_conn(|conn| {
                let now = now_f64();
                let next_due: Option<f64> = conn
                    .prepare_cached("SELECT MIN(run_after) FROM tasks WHERE status='pending'")?
                    .query_row([], |row| row.get(0))?;
                match next_due {
                    None => return Ok(LeaseAttempt::NextDue(None)),
                    Some(earliest) if earliest > now => {
                        return Ok(LeaseAttempt::NextDue(Some(earliest)));
                    }
                    Some(_) => {}
                }

                // BEGIN IMMEDIATE: with several workers, a deferred transaction
                // that read before another worker's lease commit would fail with
                // SQLITE_BUSY_SNAPSHOT. Taking the write lock up front serializes
                // leases and re-reads the freshest committed state.
                let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                let now = now_f64();
                let row = tx
                    .prepare_cached(
                        "SELECT id, payload, attempts FROM tasks \
                         WHERE status='pending' AND run_after <= ?1 AND locked_until <= ?1 \
                         ORDER BY run_after LIMIT 1",
                    )?
                    .query_row(params![now], |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, i32>(2)?,
                        ))
                    });
                let (id, payload, attempts) = match row {
                    Ok(row) => row,
                    Err(rusqlite::Error::QueryReturnedNoRows) => {
                        let next_due: Option<f64> = tx
                            .prepare_cached(
                                "SELECT MIN(run_after) FROM tasks WHERE status='pending'",
                            )?
                            .query_row([], |row| row.get(0))?;
                        tx.commit()?;
                        return Ok(LeaseAttempt::NextDue(next_due));
                    }
                    Err(e) => return Err(e),
                };
                let lease_token = format!("{:016x}", rand::random::<u64>());
                tx.prepare_cached(
                    "UPDATE tasks SET status='in_progress', locked_until=?1, lease_token=?2 \
                     WHERE id=?3",
                )?
                .execute(params![now + LOCK_TTL_SECONDS, lease_token, id])?;
                tx.commit()?;
                Ok(LeaseAttempt::Leased(LeasedRow {
                    id,
                    payload: Arc::from(payload),
                    attempts,
                    lease_token,
                }))
            })
            .await
    }

    /// Processes one leased row, keeping the lease alive while the handler
    /// runs. Without the heartbeat a task longer than [`LOCK_TTL_SECONDS`]
    /// (slow download, ugoira encode, rate-limited batch forward) would have
    /// its lease expire mid-run; the expiry sweep would flip the row back to
    /// `pending` and another worker would process it again — duplicate sends.
    async fn process(&self, row: LeasedRow) {
        let payload: Value = match serde_json::from_str(&row.payload) {
            Ok(value) => value,
            Err(e) => {
                log::error!("queue: unparseable payload for {}: {e}", row.id);
                if self.delete_row(&row.id, &row.lease_token).await {
                    (self.dead_letter)(Value::Null, format!("invalid stored payload: {e}")).await;
                }
                return;
            }
        };
        let fields = RowFields::from_payload(&payload);
        log::debug!(
            "processing {} {fields} (attempt {})",
            row.id,
            row.attempts + 1
        );
        let attempt_started = std::time::Instant::now();
        // The attempt runs under its own lease handle, exposed to the handler
        // through a task-local: a handler about to run duplicate-able side
        // effects verifies it still owns the row first (see `lease_still_held`).
        let lease = Lease {
            pool: Arc::clone(&self.pool),
            id: row.id.clone(),
            token: row.lease_token.clone(),
        };
        let outcome = match CURRENT_LEASE
            .scope(
                lease,
                self.run_with_lease(&row.id, &row.lease_token, payload),
            )
            .await
        {
            Ok(outcome) => outcome,
            Err(LeaseLost) => {
                // Another worker owns this row now and is delivering the same
                // task: write nothing (no delete, no reschedule, no
                // dead-letter) and leave it to them.
                log::warn!(
                    "queue: lost the lease on {} {fields} (attempt {}); abandoning this attempt",
                    row.id,
                    row.attempts + 1
                );
                return;
            }
        };
        let attempt_ms = attempt_started.elapsed().as_millis();
        match outcome {
            Ok(()) => {
                log::debug!("task {} {fields} completed in {attempt_ms}ms", row.id);
                self.delete_row(&row.id, &row.lease_token).await;
            }
            Err(QueueError::Retryable {
                delay_seconds,
                payload,
            }) => {
                if row.attempts as u32 >= MAX_RETRIES {
                    // The queue keeps only the payload, not the last error, so
                    // the cause of an exhausted retry is just that: exhausted.
                    // (The dead-letter message is read by the user, so it must
                    // not restate its own wrapper — see `failure_text`.)
                    let message = "retries exhausted".to_string();
                    log::error!(
                        "dead-lettering {} {fields}: {message} after {} attempt(s)",
                        row.id,
                        row.attempts + 1
                    );
                    if self.delete_row(&row.id, &row.lease_token).await {
                        (self.dead_letter)(payload, message).await;
                    }
                } else {
                    let delay = scaled_retry_delay(delay_seconds, row.attempts);
                    log::debug!(
                        "task {} {fields} attempt {} took {attempt_ms}ms, rescheduled in {delay:.1}s",
                        row.id,
                        row.attempts + 1
                    );
                    self.reschedule(&row.id, &row.lease_token, payload, delay, row.attempts + 1)
                        .await;
                }
            }
            Err(QueueError::Permanent { message, payload }) => {
                log::error!(
                    "dead-lettering {} {fields}: {}",
                    row.id,
                    crate::handlers::log_escape(&message)
                );
                if self.delete_row(&row.id, &row.lease_token).await {
                    (self.dead_letter)(payload, message).await;
                }
            }
        }
    }

    /// Drives the handler to completion, refreshing the row's `locked_until`
    /// every 30 s so the expiry sweep never re-leases a still-running task.
    /// The heartbeat is part of this future, not a separate spawned task: if
    /// the worker task dies (panic) the heartbeat dies with it and the sweep
    /// recovers the row exactly as before.
    async fn run_with_lease(
        &self,
        id: &str,
        lease_token: &str,
        payload: Value,
    ) -> Result<Result<(), QueueError>, LeaseLost> {
        let fut = (self.handler)(payload);
        tokio::pin!(fut);
        let mut interval = tokio::time::interval(Duration::from_secs_f64(HEARTBEAT_SECONDS));
        // The first interval tick fires immediately; skip it (the lease was
        // just set by lease_next).
        interval.tick().await;
        // The lease was set by lease_next just before this, so the first
        // confirmation point is now.
        let mut confirmed = std::time::Instant::now();
        let id_owned = id.to_string();
        let token_owned = lease_token.to_string();
        loop {
            tokio::select! {
                result = &mut fut => return Ok(result),
                _ = interval.tick() => {
                    let now = now_f64();
                    let sent = std::time::Instant::now();
                    let id = id_owned.clone();
                    let token = token_owned.clone();
                    let result = self
                        .pool
                        .with_conn(move |conn| {
                            conn.prepare_cached(
                                "UPDATE tasks SET locked_until=?1 \
                                 WHERE id=?2 AND status='in_progress' AND lease_token=?3",
                            )?
                            .execute(params![now + LOCK_TTL_SECONDS, id, token])
                        })
                        .await;
                    match result {
                        // Still ours: the lease is extended, and this beat is
                        // the new confirmation point.
                        Ok(1) => confirmed = sent,
                        // The row is no longer leased to us (another worker
                        // re-leased it, or it is gone): dropping the handler
                        // future here stops this attempt instead of racing the
                        // new holder through the same send.
                        Ok(_) => return Err(LeaseLost),
                        // A failed write says nothing about the lease itself,
                        // which stays valid until `locked_until`. Abandoning
                        // the attempt here re-ran tasks whose side effects were
                        // half done, so keep going and beat again; stop only
                        // when the next beat could land past expiry.
                        Err(e) => {
                            if heartbeat_failure_is_fatal(confirmed.elapsed().as_secs_f64()) {
                                log::error!(
                                    "queue lease heartbeat failed: {e}; lease can no longer be confirmed, abandoning attempt"
                                );
                                return Err(LeaseLost);
                            }
                            log::warn!("queue lease heartbeat failed: {e}; retrying at the next beat");
                        }
                    }
                }
            }
        }
    }

    /// Deletes a finished row. A failure here is not cosmetic: the row would
    /// stay `in_progress` with a live lease, the next sweep would flip it back
    /// to `pending`, and the *completed* task would run again — a second album,
    /// a second edit prompt, a second channel copy. So the delete is retried
    /// (a busy/contended DB is the usual cause and clears), and if the DB still
    /// refuses, the row is marked `done` — a status neither the lease query
    /// (`pending`) nor the sweep (`in_progress`) looks at — so a task that
    /// already ran can never be re-leased. Returns `false` when the token is
    /// no longer ours; callers must not run dead-letter side effects then.
    async fn delete_row(&self, id: &str, lease_token: &str) -> bool {
        for attempt in 0..TERMINAL_WRITE_ATTEMPTS {
            match self.try_delete_row(id, lease_token).await {
                Ok(true) => return true,
                // The row is not ours any more (re-leased while we worked):
                // leaving it alone *is* the clean outcome — retrying or
                // tombstoning here would erase the new holder's work.
                Ok(false) => {
                    log::warn!("queue: row {id} was re-leased; not deleting it");
                    return false;
                }
                Err(e) => {
                    log::error!("queue delete failed (attempt {}): {e}", attempt + 1);
                    tokio::time::sleep(terminal_write_backoff(attempt)).await;
                }
            }
        }
        match mark_done(&self.pool, id, lease_token).await {
            Ok(true) => {
                log::warn!("queue: row {id} marked done instead of deleted");
                true
            }
            Ok(false) => {
                log::warn!("queue: row {id} was re-leased; nothing to tombstone");
                false
            }
            Err(e) => {
                log::error!(
                    "queue: row {id} could not be deleted or marked done ({e}); \
                     the expiry sweep may run this finished task again"
                );
                false
            }
        }
    }

    /// `Ok(false)` when the `WHERE` matched no row — the lease is not ours.
    async fn try_delete_row(&self, id: &str, lease_token: &str) -> rusqlite::Result<bool> {
        let id = id.to_string();
        let lease_token = lease_token.to_string();
        self.pool
            .with_conn(move |conn| {
                let affected = conn
                    .prepare_cached(
                        "DELETE FROM tasks WHERE id = ?1 AND lease_token = ?2 AND status='in_progress'",
                    )?
                    .execute(params![id, lease_token])?;
                Ok(affected == 1)
            })
            .await
    }

    /// Writes back a retryable attempt's state. A failure is retried: the row
    /// would otherwise stay `in_progress`, and the expiry sweep would re-run
    /// the attempt from its *previous* payload — re-sending batches the last
    /// attempt had already delivered. Unlike [`Self::delete_row`] there is no
    /// safe terminal fallback here (marking it done would drop the retry
    /// without telling anyone), so a persistent failure is logged loudly and
    /// the sweep's re-run — at-least-once, the documented trade — is named.
    async fn reschedule(
        &self,
        id: &str,
        lease_token: &str,
        payload: Value,
        delay_seconds: f64,
        attempts: i32,
    ) {
        let row_id = id.to_string();
        let lease_token = lease_token.to_string();
        let payload = payload.to_string();
        let run_after = now_f64() + delay_seconds;
        let mut last_error = None;
        for attempt in 0..TERMINAL_WRITE_ATTEMPTS {
            let id = row_id.clone();
            let lease_token = lease_token.clone();
            let payload = payload.clone();
            let result = self
                .pool
                .with_conn(move |conn| {
                    let affected = conn
                        .prepare_cached(
                            "UPDATE tasks SET payload=?1, run_after=?2, attempts=?3, status='pending', locked_until=0 \
                             WHERE id=?4 AND lease_token=?5 AND status='in_progress'",
                        )?
                        .execute(params![payload, run_after, attempts, id, lease_token])?;
                    Ok(affected == 1)
                })
                .await;
            match result {
                Ok(true) => {
                    // Same permit semantics as enqueue: never lose the wakeup.
                    self.notify.notify_one();
                    return;
                }
                // Re-leased while we worked: the new holder owns the row and
                // its retry, so writing our payload would overwrite progress.
                Ok(false) => {
                    log::warn!(
                        "queue: row {row_id} was re-leased; not rescheduling it (the new holder decides)"
                    );
                    return;
                }
                Err(e) => {
                    log::error!("queue reschedule failed (attempt {}): {e}", attempt + 1);
                    last_error = Some(e.to_string());
                    tokio::time::sleep(terminal_write_backoff(attempt)).await;
                }
            }
        }
        log::error!(
            "queue: row {row_id} could not be rescheduled ({}); the expiry sweep will \
             re-run this attempt from its previous state",
            last_error.unwrap_or_default()
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

    #[test]
    fn scaled_retry_delay_scales_and_caps() {
        assert_eq!(scaled_retry_delay(1.0, 0), 1.0);
        assert_eq!(scaled_retry_delay(1.0, 1), 2.0);
        assert_eq!(scaled_retry_delay(1.0, 2), 4.0);
        assert_eq!(scaled_retry_delay(1.5, 1), 3.0);
        assert_eq!(scaled_retry_delay(1.0, 10), 300.0, "capped at 300s");
        assert_eq!(scaled_retry_delay(300.0, 0), 300.0);
        // A server-asked delay above the cap is honoured, not truncated: a
        // 1800s flood-control wait used to become 300s and earn another 429.
        assert_eq!(scaled_retry_delay(1800.0, 0), 1800.0);
        assert_eq!(scaled_retry_delay(1800.0, 1), 1800.0);
    }

    #[tokio::test]
    async fn idle_lease_probe_skips_write_lock_for_empty_and_future_queue() {
        let (queue, _dir) = new_queue().await;
        let worker = QueueWorker {
            pool: Arc::clone(&queue.pool),
            notify: Arc::new(Notify::new()),
            stop: Arc::new(AtomicBool::new(false)),
            handler: Arc::new(|_| Box::pin(async { Ok(()) })),
            dead_letter: Arc::new(|_, _| Box::pin(async {})),
        };

        // Hold SQLite's global write lock on a separate connection: if
        // `lease_or_next_due` attempted `BEGIN IMMEDIATE` on an empty or
        // future-only queue, it would block for the 5s busy_timeout.
        let mut writer = rusqlite::Connection::open(queue.pool.path()).unwrap();
        let tx = writer
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .unwrap();
        let empty = tokio::time::timeout(Duration::from_millis(500), worker.lease_or_next_due())
            .await
            .expect("empty queue probe must not wait on SQLite write lock")
            .unwrap();
        assert!(matches!(empty, LeaseAttempt::NextDue(None)));
        drop(tx);

        let future_ts = now_f64() + 3600.0;
        queue
            .enqueue(serde_json::json!({"ok": true}), future_ts)
            .await
            .unwrap();

        let tx = writer
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .unwrap();
        let future = tokio::time::timeout(Duration::from_millis(500), worker.lease_or_next_due())
            .await
            .expect("future-only queue probe must not wait on SQLite write lock")
            .unwrap();
        match future {
            LeaseAttempt::NextDue(Some(ts)) => assert!((ts - future_ts).abs() < 1e-3),
            _ => panic!("expected NextDue(Some(future_ts))"),
        }
        drop(tx);
    }

    /// Puts a row into the state a worker holds while running it.
    async fn set_lease(queue: &PersistentTaskQueue, id: &str, token: &str) {
        let (id, token) = (id.to_string(), token.to_string());
        queue
            .pool
            .with_conn(move |conn| {
                conn.execute(
                    "UPDATE tasks SET status='in_progress', lease_token=?1 WHERE id=?2",
                    params![token, id],
                )?;
                Ok(())
            })
            .await
            .unwrap();
    }

    #[test]
    fn failed_heartbeat_is_fatal_only_when_the_next_beat_would_miss_expiry() {
        // Confirmed at t=0, the lease expires at t=120 and beats land every 30s.
        assert!(!heartbeat_failure_is_fatal(0.0));
        assert!(!heartbeat_failure_is_fatal(89.0));
        assert!(heartbeat_failure_is_fatal(90.0));
    }

    async fn wait_notify(notify: &Notify, context: &str) {
        tokio::time::timeout(Duration::from_secs(5), notify.notified())
            .await
            .unwrap_or_else(|_| panic!("timed out waiting for {context}"));
    }

    /// The lease handle a handler sees is a live view of the row: once the row
    /// is re-leased — what a stalled attempt hits — `lease_still_held` says so,
    /// which is what gates the duplicate-able side effects (forward, prompt).
    #[tokio::test]
    async fn lease_still_held_is_false_once_the_row_is_re_leased() {
        let (queue, _dir) = new_queue().await;
        let pool = Arc::clone(&queue.pool);
        let seen = Arc::new(Mutex::new(Vec::new()));
        let done = Arc::new(Notify::new());
        let seen_handler = Arc::clone(&seen);
        let pool_handler = Arc::clone(&pool);
        let done_handler = Arc::clone(&done);
        queue
            .start(
                move |_payload| {
                    let seen = Arc::clone(&seen_handler);
                    let pool = Arc::clone(&pool_handler);
                    let done = Arc::clone(&done_handler);
                    async move {
                        let held_before = lease_still_held().await;
                        seen.lock().push(held_before);
                        // Steal the lease, as the sweep does once a stalled
                        // attempt let it expire.
                        pool.with_conn(|conn| {
                            conn.execute(
                                "UPDATE tasks SET lease_token='other' WHERE status='in_progress'",
                                [],
                            )
                        })
                        .await
                        .unwrap();
                        let held_after = lease_still_held().await;
                        seen.lock().push(held_after);
                        done.notify_one();
                        Ok(())
                    }
                },
                |_payload, _message| async {},
            )
            .await;
        queue
            .enqueue(serde_json::json!({"n": 1}), now_f64())
            .await
            .unwrap();
        wait_notify(&done, "lease_still_held handler").await;
        assert_eq!(&*seen.lock(), &[true, false]);
        queue.stop().await;
    }

    async fn new_queue() -> (PersistentTaskQueue, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("queue.db");
        let pool = crate::db::open_store(path.to_str().unwrap()).unwrap();
        let queue = PersistentTaskQueue::new(pool);
        (queue, dir)
    }

    #[tokio::test]
    async fn enqueue_runs_handler_once() {
        let (queue, _dir) = new_queue().await;
        let calls = Arc::new(AtomicUsize::new(0));
        let done = Arc::new(Notify::new());
        let calls_worker = calls.clone();
        let done_worker = done.clone();
        queue
            .start(
                move |payload| {
                    assert_eq!(payload["n"], 42);
                    calls_worker.fetch_add(1, AtomicOrdering::SeqCst);
                    done_worker.notify_one();
                    async { Ok(()) }
                },
                |_payload, _message| async {},
            )
            .await;
        queue
            .enqueue(serde_json::json!({"n": 42}), now_f64())
            .await
            .unwrap();
        wait_notify(&done, "enqueued task").await;
        assert_eq!(calls.load(AtomicOrdering::SeqCst), 1);
        queue.stop().await;
    }

    #[test]
    fn row_fields_name_the_chat_and_the_post() {
        // The payload shapes the three task variants store.
        assert_eq!(
            row_fields(&serde_json::json!({
                "chat_id": 111,
                "source_url": "https://x.com/u/status/1"
            })),
            "chat=111 [key=twitter:1]"
        );
        // A forward has no source URL; a chat id alone must still name the line.
        assert_eq!(
            row_fields(&serde_json::json!({"from_chat_id": 111, "to_chat_id": 222})),
            "chat=111"
        );
        // Garbage in the payload must not panic a log line.
        assert_eq!(row_fields(&serde_json::json!({"chat_id": "111"})), "");
        assert_eq!(row_fields(&serde_json::Value::Null), "");
    }

    /// The row a leaked deletion would resurrect: `done` is invisible to the
    /// lease query, so a task that already ran cannot be run again.
    #[tokio::test]
    async fn done_rows_are_never_leased() {
        let (queue, _dir) = new_queue().await;
        let runs = Arc::new(AtomicUsize::new(0));
        queue
            .enqueue(serde_json::json!({"chat_id": 1}), now_f64())
            .await
            .unwrap();
        let id: String = queue
            .pool
            .with_conn(|conn| conn.query_row("SELECT id FROM tasks", [], |r| r.get(0)))
            .await
            .unwrap();
        // A token that is not the row's is refused: only the lease holder can
        // write the row back.
        assert!(
            !mark_done(&queue.pool, &id, "someone-elses-token")
                .await
                .unwrap(),
            "a foreign lease must not be able to tombstone the row"
        );
        set_lease(&queue, &id, "ours").await;
        assert!(mark_done(&queue.pool, &id, "ours").await.unwrap());

        assert_eq!(
            queue.pending_backlog().await,
            None,
            "a done row is not pending work"
        );
        let runs_worker = runs.clone();
        let sentinel_done = Arc::new(Notify::new());
        let sentinel_worker = sentinel_done.clone();
        queue
            .start(
                move |payload| {
                    if payload["sentinel"] == true {
                        sentinel_worker.notify_one();
                    } else {
                        runs_worker.fetch_add(1, AtomicOrdering::SeqCst);
                    }
                    async { Ok(()) }
                },
                |_payload, _message| async {},
            )
            .await;
        // Enqueue a sentinel task so we know workers actively polled the table
        // while the `done` row was present and skipped it.
        queue
            .enqueue(serde_json::json!({"sentinel": true}), now_f64())
            .await
            .unwrap();
        wait_notify(&sentinel_done, "sentinel task").await;
        assert_eq!(
            runs.load(AtomicOrdering::SeqCst),
            0,
            "the finished row must not run again"
        );
        queue.stop().await;
    }

    #[tokio::test]
    async fn a_re_leased_row_cannot_dead_letter_the_old_attempt() {
        let (queue, _dir) = new_queue().await;
        queue
            .enqueue(serde_json::json!({"a": 1}), now_f64())
            .await
            .unwrap();
        let id: String = queue
            .pool
            .with_conn(|conn| conn.query_row("SELECT id FROM tasks", [], |r| r.get(0)))
            .await
            .unwrap();
        set_lease(&queue, &id, "old-holder").await;
        let dead_calls = Arc::new(AtomicUsize::new(0));
        let worker = QueueWorker {
            pool: std::sync::Arc::clone(&queue.pool),
            notify: Arc::new(Notify::new()),
            stop: Arc::new(AtomicBool::new(false)),
            handler: Arc::new(|_payload| {
                Box::pin(async {
                    Err(QueueError::Permanent {
                        message: "stale failure".into(),
                        payload: serde_json::json!({"a": 1}),
                    })
                })
            }),
            dead_letter: Arc::new({
                let dead_calls = Arc::clone(&dead_calls);
                move |_payload, _message| {
                    let dead_calls = Arc::clone(&dead_calls);
                    Box::pin(async move {
                        dead_calls.fetch_add(1, AtomicOrdering::SeqCst);
                    })
                }
            }),
        };
        set_lease(&queue, &id, "new-holder").await;
        worker
            .process(LeasedRow {
                id,
                payload: "{\"a\":1}".into(),
                attempts: 0,
                lease_token: "old-holder".into(),
            })
            .await;
        assert_eq!(dead_calls.load(AtomicOrdering::SeqCst), 0);
    }

    #[tokio::test]
    async fn pending_backlog_counts_only_unleased_rows() {
        let (queue, _dir) = new_queue().await;
        assert_eq!(queue.pending_backlog().await, None, "empty queue");

        let due = now_f64();
        queue
            .enqueue(serde_json::json!({"chat_id": 1}), due)
            .await
            .unwrap();
        queue
            .enqueue(serde_json::json!({"chat_id": 2}), due + 600.0)
            .await
            .unwrap();
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let started_worker = started.clone();
        let held = release.clone();
        queue
            .start(
                move |_payload| {
                    let started = started_worker.clone();
                    let held = held.clone();
                    async move {
                        started.notify_one();
                        held.notified().await;
                        Ok(())
                    }
                },
                |_payload, _message| async {},
            )
            .await;
        wait_notify(&started, "worker lease").await;
        assert_eq!(
            queue.pending_backlog().await.map(|(n, _)| n),
            Some(1),
            "the leased row is not pending"
        );
        let (_, oldest) = queue.pending_backlog().await.unwrap();
        assert!(
            (oldest - (due + 600.0)).abs() < 1.0,
            "oldest is earliest: {oldest}"
        );
        release.notify_one();
        queue.stop().await;
    }

    #[tokio::test]
    async fn a_panicking_handler_is_dead_lettered_after_retry_budget() {
        let (queue, _dir) = new_queue().await;
        let calls = Arc::new(AtomicUsize::new(0));
        let dead_calls = Arc::new(AtomicUsize::new(0));
        let done = Arc::new(Notify::new());
        let c = Arc::clone(&calls);
        let d_handler = Arc::clone(&dead_calls);
        let d = Arc::clone(&dead_calls);
        let done_dead = Arc::clone(&done);
        queue
            .start(
                move |_payload| {
                    assert_eq!(
                        d_handler.load(AtomicOrdering::SeqCst),
                        0,
                        "must not dead-letter before retry budget is exhausted"
                    );
                    c.fetch_add(1, AtomicOrdering::SeqCst);
                    Box::pin(async { panic!("handler panic") })
                },
                move |payload, message| {
                    assert_eq!(payload, serde_json::json!({"panic": true}));
                    assert!(message.contains("panicked"), "{message}");
                    d.fetch_add(1, AtomicOrdering::SeqCst);
                    done_dead.notify_one();
                    Box::pin(async {})
                },
            )
            .await;
        queue
            .enqueue(serde_json::json!({"panic": true}), now_f64())
            .await
            .unwrap();

        wait_notify(&done, "panic dead-letter").await;
        assert_eq!(calls.load(AtomicOrdering::SeqCst), MAX_RETRIES as usize + 1);
        assert_eq!(dead_calls.load(AtomicOrdering::SeqCst), 1);
        assert_eq!(queue.pending_backlog().await, None);
        queue.stop().await;
    }

    #[tokio::test]
    async fn retryable_reschedules_then_dead_letters() {
        let (queue, _dir) = new_queue().await;
        let calls = Arc::new(AtomicUsize::new(0));
        let dead_calls = Arc::new(AtomicUsize::new(0));
        let done = Arc::new(Notify::new());
        let c = calls.clone();
        let d = dead_calls.clone();
        let done_dead = done.clone();
        queue
            .start(
                move |payload| {
                    c.fetch_add(1, AtomicOrdering::SeqCst);
                    let payload = payload.clone();
                    async move {
                        Err(QueueError::Retryable {
                            delay_seconds: 0.001,
                            payload,
                        })
                    }
                },
                move |_payload, _message| {
                    d.fetch_add(1, AtomicOrdering::SeqCst);
                    done_dead.notify_one();
                    async {}
                },
            )
            .await;
        queue
            .enqueue(serde_json::json!({"a": 1}), now_f64())
            .await
            .unwrap();
        wait_notify(&done, "retryable dead-letter").await;
        assert_eq!(
            calls.load(AtomicOrdering::SeqCst),
            MAX_RETRIES as usize + 1,
            "handler should run once per attempt"
        );
        assert_eq!(dead_calls.load(AtomicOrdering::SeqCst), 1);
        queue.stop().await;
    }

    #[tokio::test]
    async fn runnable_rows_and_payload_replacement() {
        let (queue, _dir) = new_queue().await;
        queue
            .enqueue(serde_json::json!({"s": 1}), now_f64())
            .await
            .unwrap();
        let rows = queue.runnable_rows().await.unwrap();
        assert_eq!(rows.len(), 1);
        let (id, payload) = rows[0].clone();
        assert_eq!(payload, "{\"s\":1}");

        // A replacement restarts the attempt budget (the new payload is a fresh
        // delivery, not the continuation of the old one).
        {
            let id_owned = id.clone();
            queue
                .pool
                .with_conn(move |conn| {
                    conn.execute("UPDATE tasks SET attempts=2 WHERE id=?1", params![id_owned])?;
                    Ok(())
                })
                .await
                .unwrap();
        }
        assert!(
            queue
                .replace_payload(&id, &serde_json::json!({"s": 2}))
                .await
                .unwrap()
        );
        let rows = queue.runnable_rows().await.unwrap();
        assert_eq!(rows[0].1, "{\"s\":2}");
        let attempts: i32 = {
            let id_owned = id.clone();
            queue
                .pool
                .with_conn(move |conn| {
                    conn.query_row(
                        "SELECT attempts FROM tasks WHERE id=?1",
                        params![id_owned],
                        |r| r.get(0),
                    )
                })
                .await
                .unwrap()
        };
        assert_eq!(attempts, 0, "replace_payload must reset the attempt budget");
        assert_eq!(
            queue.pending_backlog().await.map(|(n, _)| n),
            Some(1),
            "a repaired row is pending work again"
        );
        assert!(
            !queue
                .replace_payload("task_missing", &serde_json::json!({}))
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn permanent_error_dead_letters_immediately() {
        let (queue, _dir) = new_queue().await;
        let calls = Arc::new(AtomicUsize::new(0));
        let dead_calls = Arc::new(AtomicUsize::new(0));
        let done = Arc::new(Notify::new());
        let c = calls.clone();
        let d = dead_calls.clone();
        let done_dead = done.clone();
        queue
            .start(
                move |payload| {
                    c.fetch_add(1, AtomicOrdering::SeqCst);
                    let payload = payload.clone();
                    async move {
                        Err(QueueError::Permanent {
                            message: "nope".into(),
                            payload,
                        })
                    }
                },
                move |_payload, message| {
                    assert_eq!(message, "nope");
                    d.fetch_add(1, AtomicOrdering::SeqCst);
                    done_dead.notify_one();
                    async {}
                },
            )
            .await;
        queue
            .enqueue(serde_json::json!({"a": 1}), now_f64())
            .await
            .unwrap();
        wait_notify(&done, "permanent dead-letter").await;
        assert_eq!(calls.load(AtomicOrdering::SeqCst), 1);
        assert_eq!(dead_calls.load(AtomicOrdering::SeqCst), 1);
        queue.stop().await;
    }

    #[tokio::test]
    async fn stale_in_progress_row_is_recovered_on_start() {
        let (queue, _dir) = new_queue().await;
        // Insert a stale leased row directly (lease expired).
        {
            let conn = rusqlite::Connection::open(queue.pool.path()).unwrap();
            conn.execute(
                "INSERT INTO tasks (id, payload, run_after, attempts, status, locked_until, created_at) \
                 VALUES ('task_stale', '{\"s\":1}', 0, 0, 'in_progress', ?1, 0)",
                params![now_f64() - 10.0],
            )
            .unwrap();
        }
        let calls = Arc::new(AtomicUsize::new(0));
        let done = Arc::new(Notify::new());
        let c = calls.clone();
        let done_worker = done.clone();
        queue
            .start(
                move |payload| {
                    assert_eq!(payload["s"], 1);
                    c.fetch_add(1, AtomicOrdering::SeqCst);
                    done_worker.notify_one();
                    async { Ok(()) }
                },
                |_payload, _message| async {},
            )
            .await;
        wait_notify(&done, "recovered stale row").await;
        assert_eq!(calls.load(AtomicOrdering::SeqCst), 1);
        queue.stop().await;
    }

    /// A row that goes stale *after* startup is picked up by the periodic
    /// sweep — the spawned task, its 30 s interval included — and the worker
    /// that sweeps it gets woken. The paused clock is what makes this the real
    /// test: this used to call the recovery by hand, which proved the SQL but
    /// left the wiring free to be deleted.
    #[tokio::test(start_paused = true)]
    async fn runtime_sweep_recovers_expired_lease() {
        let (queue, _dir) = new_queue().await;
        let calls = Arc::new(AtomicUsize::new(0));
        let c = calls.clone();
        queue
            .start(
                move |payload| {
                    assert_eq!(payload["s"], 1);
                    c.fetch_add(1, AtomicOrdering::SeqCst);
                    async { Ok(()) }
                },
                |_payload, _message| async {},
            )
            .await;
        // Let every worker park and the sweep consume its immediate first tick,
        // so only a later tick can see the row. The clock is paused: yields do
        // not advance it, and the sleep below does.
        for _ in 0..16 {
            tokio::task::yield_now().await;
        }
        {
            let conn = rusqlite::Connection::open(queue.pool.path()).unwrap();
            conn.execute(
                "INSERT INTO tasks (id, payload, run_after, attempts, status, locked_until, created_at) \
                 VALUES ('task_stale_runtime', '{\"s\":1}', 0, 0, 'in_progress', ?1, 0)",
                params![now_f64() - 1000.0],
            )
            .unwrap();
        }
        assert_eq!(
            calls.load(AtomicOrdering::SeqCst),
            0,
            "the row is stale but no sweep has run since it appeared"
        );

        tokio::time::sleep(Duration::from_secs(31)).await;

        assert_eq!(
            calls.load(AtomicOrdering::SeqCst),
            1,
            "the periodic sweep must recover the row and wake a worker"
        );
        queue.stop().await;
    }

    #[tokio::test]
    async fn mark_done_requires_in_progress_and_prune_done_clears_tombstones() {
        let (queue, _dir) = new_queue().await;
        {
            let conn = rusqlite::Connection::open(queue.pool.path()).unwrap();
            conn.execute(
                "INSERT INTO tasks (id, payload, run_after, attempts, status, locked_until, lease_token, created_at) \
                 VALUES ('task_pending', '{\"s\":1}', 0, 0, 'pending', 0, 'tok1', 0)",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO tasks (id, payload, run_after, attempts, status, locked_until, lease_token, created_at) \
                 VALUES ('task_done', '{\"s\":2}', 0, 0, 'done', 0, 'tok2', 0)",
                [],
            )
            .unwrap();
        }

        assert!(
            !mark_done(&queue.pool, "task_pending", "tok1")
                .await
                .unwrap(),
            "mark_done must only transition in_progress rows"
        );
        assert_eq!(queue.prune_done().await, 1);
        let rows = queue.runnable_rows().await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].0, "task_pending");
    }

    #[tokio::test(start_paused = true)]
    async fn run_with_lease_extends_heartbeat_and_aborts_on_lease_loss() {
        let (queue, _dir) = new_queue().await;
        queue
            .enqueue(serde_json::json!({"k": 1}), now_f64())
            .await
            .unwrap();
        let id: String = queue
            .pool
            .with_conn(|conn| conn.query_row("SELECT id FROM tasks", [], |r| r.get(0)))
            .await
            .unwrap();
        // Set an old locked_until so a successful heartbeat visibly advances it.
        {
            let id = id.clone();
            queue
                .pool
                .with_conn(move |conn| {
                    conn.execute(
                        "UPDATE tasks SET status='in_progress', locked_until=1.0, lease_token='tok-a' WHERE id=?1",
                        params![id],
                    )?;
                    Ok(())
                })
                .await
                .unwrap();
        }
        let worker = QueueWorker {
            pool: Arc::clone(&queue.pool),
            notify: Arc::new(Notify::new()),
            stop: Arc::new(AtomicBool::new(false)),
            handler: Arc::new(|_| {
                Box::pin(async {
                    tokio::time::sleep(Duration::from_secs_f64(HEARTBEAT_SECONDS + 2.0)).await;
                    Ok(())
                })
            }),
            dead_letter: Arc::new(|_, _| Box::pin(async {})),
        };
        let res = worker
            .run_with_lease(&id, "tok-a", serde_json::json!({"k": 1}))
            .await;
        assert!(matches!(res, Ok(Ok(()))));
        let locked_until: f64 = {
            let id = id.clone();
            queue
                .pool
                .with_conn(move |conn| {
                    conn.query_row(
                        "SELECT locked_until FROM tasks WHERE id=?1",
                        params![id],
                        |r| r.get(0),
                    )
                })
                .await
                .unwrap()
        };
        assert!(locked_until > 1000.0, "heartbeat must extend locked_until");

        // Now steal the lease before the heartbeat fires: run_with_lease must
        // abort the handler and return Err(LeaseLost).
        let started = Arc::new(Notify::new());
        let started_h = Arc::clone(&started);
        let worker = QueueWorker {
            pool: Arc::clone(&queue.pool),
            notify: Arc::new(Notify::new()),
            stop: Arc::new(AtomicBool::new(false)),
            handler: Arc::new(move |_| {
                let started = Arc::clone(&started_h);
                Box::pin(async move {
                    started.notify_one();
                    std::future::pending::<Result<(), QueueError>>().await
                })
            }),
            dead_letter: Arc::new(|_, _| Box::pin(async {})),
        };
        let steal_pool = Arc::clone(&queue.pool);
        let steal_id = id.clone();
        let stealer = tokio::spawn(async move {
            started.notified().await;
            steal_pool
                .with_conn(move |conn| {
                    conn.execute(
                        "UPDATE tasks SET lease_token='tok-b' WHERE id=?1",
                        params![steal_id],
                    )?;
                    Ok(())
                })
                .await
                .unwrap();
        });
        let outcome = worker
            .run_with_lease(&id, "tok-a", serde_json::json!({"k": 1}))
            .await;
        stealer.await.unwrap();
        assert!(matches!(outcome, Err(LeaseLost)));
    }

    #[tokio::test(start_paused = true)]
    async fn delete_row_falls_back_to_done_tombstone_and_reschedule_guards_token() {
        let (queue, _dir) = new_queue().await;
        queue
            .enqueue(serde_json::json!({"k": 1}), now_f64())
            .await
            .unwrap();
        let id: String = queue
            .pool
            .with_conn(|conn| conn.query_row("SELECT id FROM tasks", [], |r| r.get(0)))
            .await
            .unwrap();
        set_lease(&queue, &id, "tok-1").await;

        let worker = QueueWorker {
            pool: Arc::clone(&queue.pool),
            notify: Arc::new(Notify::new()),
            stop: Arc::new(AtomicBool::new(false)),
            handler: Arc::new(|_| Box::pin(async { Ok(()) })),
            dead_letter: Arc::new(|_, _| Box::pin(async {})),
        };

        // 1. Stale token cannot reschedule a row owned by another holder.
        worker
            .reschedule(&id, "wrong-tok", serde_json::json!({"k": 99}), 1.0, 1)
            .await;
        let (status, payload): (String, String) = {
            let id = id.clone();
            queue
                .pool
                .with_conn(move |conn| {
                    conn.query_row(
                        "SELECT status, payload FROM tasks WHERE id=?1",
                        params![id],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                })
                .await
                .unwrap()
        };
        assert_eq!(status, "in_progress");
        assert_eq!(payload, "{\"k\":1}");

        // 2. When DELETE fails persistently, delete_row falls back to a `done`
        //    tombstone so the finished task can never be re-leased.
        queue
            .pool
            .with_conn(|conn| {
                conn.execute_batch(
                    "CREATE TRIGGER block_task_delete BEFORE DELETE ON tasks \
                     BEGIN SELECT RAISE(ABORT, 'delete blocked'); END;",
                )
            })
            .await
            .unwrap();
        assert!(worker.delete_row(&id, "tok-1").await);
        let status: String = {
            let id = id.clone();
            queue
                .pool
                .with_conn(move |conn| {
                    conn.query_row("SELECT status FROM tasks WHERE id=?1", params![id], |r| {
                        r.get(0)
                    })
                })
                .await
                .unwrap()
        };
        assert_eq!(status, "done");
    }

    #[tokio::test]
    async fn malformed_json_row_is_deleted_and_dead_lettered() {
        let (queue, _dir) = new_queue().await;
        queue
            .pool
            .with_conn(|conn| {
                conn.execute(
                    "INSERT INTO tasks (id, payload, run_after, attempts, status, locked_until, lease_token, created_at) \
                     VALUES ('task_bad', '{bad-json', 0, 0, 'in_progress', ?1, 'tok-bad', 0)",
                    params![now_f64() + 60.0],
                )?;
                Ok(())
            })
            .await
            .unwrap();

        let dead_msg = Arc::new(parking_lot::Mutex::new(None::<(Value, String)>));
        let dead_msg_cb = Arc::clone(&dead_msg);
        let worker = QueueWorker {
            pool: Arc::clone(&queue.pool),
            notify: Arc::new(Notify::new()),
            stop: Arc::new(AtomicBool::new(false)),
            handler: Arc::new(|_| panic!("handler must not run for malformed JSON")),
            dead_letter: Arc::new(move |payload, message| {
                *dead_msg_cb.lock() = Some((payload, message));
                Box::pin(async {})
            }),
        };
        worker
            .process(LeasedRow {
                id: "task_bad".into(),
                payload: "{bad-json".into(),
                attempts: 0,
                lease_token: "tok-bad".into(),
            })
            .await;

        let (payload, message) = dead_msg
            .lock()
            .take()
            .expect("dead_letter must fire for invalid stored payload");
        assert_eq!(payload, Value::Null);
        assert!(message.contains("invalid stored payload"), "{message}");
        assert!(queue.runnable_rows().await.unwrap().is_empty());
    }
}
