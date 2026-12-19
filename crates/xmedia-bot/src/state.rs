//! Per-chat state with SQLite persistence (table `chat_state` in
//! `data/task_queue.db`, shared with the task queue).

use crate::db::unix_now;
use crate::i18n::Locale;
use parking_lot::Mutex;
use rusqlite::{OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

#[derive(Serialize, Deserialize, Default, Clone, Debug, PartialEq, Eq)]
pub struct ChatData {
    pub forward_channel_id: Option<i64>,
    pub edit_before_forward: bool,
    /// Key: prompt message id (stored in the `edit_messages` table).
    #[serde(default)]
    pub edit_message: HashMap<i64, EditMessage>,
    /// name -> HTML template containing "[]"
    pub template: HashMap<String, String>,
    /// site name (twitter/bsky/misskey/pixiv/bilibili) -> user-supplied caption format
    /// with {url} {author} {author_url} {title} {content} {tags} placeholders.
    pub message_format: HashMap<String, String>,
    /// Explicit chat language override set via `/language`; `None` auto-detects
    /// from the sender's Telegram `language_code` and falls back to
    /// `DEFAULT_LANGUAGE`.
    #[serde(default)]
    pub language: Option<Locale>,
}

/// Borrowed serialization view of [`ChatData`]'s settings columns (everything
/// except `edit_message`, which lives in the `edit_messages` table). Avoids
/// cloning the full `ChatData` just to strip `edit_message` before serializing.
#[derive(Serialize)]
struct ChatSettingsPayload<'a> {
    forward_channel_id: Option<i64>,
    edit_before_forward: bool,
    template: &'a HashMap<String, String>,
    message_format: &'a HashMap<String, String>,
    language: Option<Locale>,
}

impl ChatData {
    /// The chat's caption format for `site`, empty when it has none — the
    /// built-in caption then applies (`caption_from_fields`).
    pub fn format_for(&self, site: &str) -> String {
        self.message_format.get(site).cloned().unwrap_or_default()
    }

    fn settings_eq(&self, other: &Self) -> bool {
        self.forward_channel_id == other.forward_channel_id
            && self.edit_before_forward == other.edit_before_forward
            && self.template == other.template
            && self.message_format == other.message_format
            && self.language == other.language
    }

    fn serialize_settings(&self) -> String {
        serde_json::to_string(&ChatSettingsPayload {
            forward_channel_id: self.forward_channel_id,
            edit_before_forward: self.edit_before_forward,
            template: &self.template,
            message_format: &self.message_format,
            language: self.language,
        })
        .expect("chat state serializes")
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct EditMessage {
    pub url: String,
    pub chat_id: i64,
    pub forward_message_ids: Vec<i64>,
    pub template: String,
    /// Unix seconds at registration; expiry = created_at + ttl.
    pub created_at: i64,
    /// Locale active when the prompt was created, used by the periodic sweep
    /// when rewriting the expired prompt text.
    #[serde(default)]
    pub locale: Option<Locale>,
}

impl EditMessage {
    /// True when this prompt has passed its TTL at `now` (unix seconds).
    pub fn is_expired(&self, now: i64, ttl: Duration) -> bool {
        self.created_at + ttl.as_secs() as i64 <= now
    }
}

pub struct ChatStore {
    /// In-memory cache; the DB is the source of truth on first access.
    cache: Mutex<HashMap<i64, ChatData>>,
    /// Per-chat async locks serializing get→mutate→set so concurrent handler
    /// tasks (batch-forwards, callbacks) cannot clobber each other's writes.
    locks: Mutex<HashMap<i64, Arc<tokio::sync::Mutex<()>>>>,
    pool: Arc<crate::db::DbPool>,
}

impl ChatStore {
    /// Wraps the shared DB pool (schema initialized once by
    /// [`crate::db::open_store`]; the `chat_state` table lives in the merged
    /// schema alongside `tasks` and `link_cache`).
    pub fn new(pool: Arc<crate::db::DbPool>) -> Self {
        ChatStore {
            cache: Mutex::new(HashMap::new()),
            locks: Mutex::new(HashMap::new()),
            pool,
        }
    }

    /// Loads persisted state while the caller already holds `lock_for(chat_id)`,
    /// distinguishing a missing row and a failed read from valid default
    /// settings. Only the ordinary read-only `get` path is allowed to degrade
    /// to defaults; mutations must not write those defaults back over a real
    /// row.
    async fn load_locked(&self, chat_id: i64) -> Result<ChatData, ()> {
        if let Some(data) = self.cache.lock().get(&chat_id) {
            return Ok(data.clone());
        }
        let chat_key = chat_id.to_string();
        let (payload, edit_rows) = self
            .pool
            .with_conn(move |conn| {
                // Concurrent handler tasks (batch-forwards) may write
                // chat_state while this read runs; the shared busy timeout
                // handles the write-lock collision instead of failing the
                // query.
                let payload = conn
                    .prepare_cached("SELECT payload FROM chat_state WHERE chat_id = ?1")?
                    .query_row(params![chat_key], |row| row.get::<_, String>(0))
                    .optional()?;
                let mut stmt = conn.prepare_cached(
                    "SELECT prompt_message_id, payload FROM edit_messages WHERE chat_id = ?1",
                )?;
                let rows = stmt.query_map(params![chat_id], |row| {
                    Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
                })?;
                let edit_rows = rows.collect::<rusqlite::Result<Vec<_>>>()?;
                Ok((payload, edit_rows))
            })
            .await
            .map_err(|e| {
                log::warn!("chat_state read failed chat={chat_id}: {e}");
            })?;
        let payload = payload.unwrap_or_default();
        let mut data = if payload.is_empty() {
            ChatData::default()
        } else {
            serde_json::from_str(&payload).map_err(|e| {
                log::warn!("chat_state payload is invalid chat={chat_id}: {e}");
            })?
        };
        for (prompt_id, entry_json) in edit_rows {
            match serde_json::from_str::<EditMessage>(&entry_json) {
                Ok(entry) => {
                    data.edit_message.insert(prompt_id, entry);
                }
                Err(e) => {
                    log::warn!("edit_messages row invalid chat={chat_id} prompt={prompt_id}: {e}")
                }
            }
        }
        // Safe to insert unconditionally: the caller holds `lock_for(chat_id)`,
        // serializing cache fills against concurrent `update` and `prune_expired`.
        self.cache.lock().insert(chat_id, data.clone());
        Ok(data)
    }

    /// Reads from the in-memory cache on hit, or serializes a cache-miss fill
    /// behind the per-chat lock so a stale DB read can never repopulate an
    /// entry after a concurrent `update` + `prune_expired` eviction.
    async fn load(&self, chat_id: i64) -> Result<ChatData, ()> {
        if let Some(data) = self.cache.lock().get(&chat_id) {
            return Ok(data.clone());
        }
        let lock = self.lock_for(chat_id);
        let _guard = lock.lock().await;
        self.load_locked(chat_id).await
    }

    /// Read-only access may degrade to defaults for display and control flow.
    /// Mutating callers use [`Self::update`], which refuses a failed load.
    pub async fn get(&self, chat_id: i64) -> ChatData {
        self.load(chat_id).await.unwrap_or_default()
    }

    /// Strict read for callers whose *behavior* depends on the settings. A
    /// send that reads them via [`Self::get`] would silently use the defaults
    /// on a failed read — no channel forward, no edit prompt — and persist
    /// those defaults into the retry payload it builds.
    pub async fn try_get(&self, chat_id: i64) -> Result<ChatData, ()> {
        self.load(chat_id).await
    }

    /// Persists only the diff between a prior and updated [`ChatData`] snapshot:
    /// `chat_state` is written only when settings changed, and `edit_messages`
    /// only touches the individual prompt rows that were inserted, modified, or
    /// removed (avoiding O(N²) full-table rewrites during batch forwards).
    async fn persist_diff(
        &self,
        chat_id: i64,
        settings_payload: Option<String>,
        upserts: Vec<(i64, String, i64)>,
        removes: Vec<i64>,
    ) -> bool {
        let total_ops = usize::from(settings_payload.is_some()) + upserts.len() + removes.len();
        if total_ops == 0 {
            return true;
        }
        let chat_key = settings_payload.as_ref().map(|_| chat_id.to_string());
        self.pool
            .with_conn_or(
                log::Level::Warn,
                "chat_state write failed",
                false,
                move |conn| {
                    let apply = |conn: &rusqlite::Connection| -> rusqlite::Result<()> {
                        if let (Some(chat_key), Some(payload)) =
                            (chat_key.as_deref(), settings_payload.as_deref())
                        {
                            conn.prepare_cached(
                                "INSERT OR REPLACE INTO chat_state (chat_id, payload) VALUES (?1, ?2)",
                            )?
                            .execute(params![chat_key, payload])?;
                        }
                        if !removes.is_empty() {
                            let mut stmt = conn.prepare_cached(
                                "DELETE FROM edit_messages WHERE chat_id = ?1 AND prompt_message_id = ?2",
                            )?;
                            for prompt_id in &removes {
                                stmt.execute(params![chat_id, prompt_id])?;
                            }
                        }
                        if !upserts.is_empty() {
                            let mut stmt = conn.prepare_cached(
                                "INSERT OR REPLACE INTO edit_messages \
                                 (chat_id, prompt_message_id, payload, created_at) \
                                 VALUES (?1, ?2, ?3, ?4)",
                            )?;
                            for (prompt_id, entry_json, created_at) in &upserts {
                                stmt.execute(params![chat_id, prompt_id, entry_json, created_at])?;
                            }
                        }
                        Ok(())
                    };
                    if total_ops == 1 {
                        apply(conn)?;
                    } else {
                        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                        apply(&tx)?;
                        tx.commit()?;
                    }
                    Ok(true)
                },
            )
            .await
    }

    /// The per-chat async lock serializing get→mutate→set cycles.
    fn lock_for(&self, chat_id: i64) -> Arc<tokio::sync::Mutex<()>> {
        self.locks
            .lock()
            .entry(chat_id)
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    /// Serializes a get→mutate→persist cycle per chat: concurrent handler tasks
    /// (the batch-forward design spawns several per chat) each snapshot the
    /// same `ChatData` and last-writer-wins would silently drop mutations,
    /// e.g. a second `edit_message` record. The per-chat lock makes the
    /// cycle atomic. Unchanged snapshots skip SQLite completely, and partial
    /// changes write only the modified settings row or individual
    /// `edit_messages` rows. Returns the closure's result plus whether the DB
    /// write landed; callers that do not care ignore the flag.
    pub async fn update<R>(
        &self,
        chat_id: i64,
        f: impl FnOnce(&mut ChatData) -> R,
    ) -> Result<(R, bool), ()> {
        let lock = self.lock_for(chat_id);
        let _guard = lock.lock().await;
        let before = self.load_locked(chat_id).await?;
        let mut after = before.clone();
        let r = f(&mut after);
        let settings_payload = (!before.settings_eq(&after)).then(|| after.serialize_settings());
        let upserts: Vec<(i64, String, i64)> = after
            .edit_message
            .iter()
            .filter(|(prompt_id, entry)| before.edit_message.get(prompt_id) != Some(*entry))
            .map(|(prompt_id, entry)| {
                (
                    *prompt_id,
                    serde_json::to_string(entry).expect("edit entry serializes"),
                    entry.created_at,
                )
            })
            .collect();
        let removes: Vec<i64> = before
            .edit_message
            .keys()
            .filter(|prompt_id| !after.edit_message.contains_key(prompt_id))
            .copied()
            .collect();
        if settings_payload.is_none() && upserts.is_empty() && removes.is_empty() {
            return Ok((r, true));
        }
        // Persist before updating the in-memory cache so a failed SQLite write
        // never exposes unpersisted mutations to concurrent readers.
        let saved = self
            .persist_diff(chat_id, settings_payload, upserts, removes)
            .await;
        if saved {
            self.cache.lock().insert(chat_id, after);
        }
        Ok((r, saved))
    }

    /// Removes edit-before-forward records whose `created_at + ttl` is in the
    /// past. Returns the removed `(chat_id, prompt_message_id, locale)` tuples
    /// so the caller can clear the prompt's buttons in the right language.
    pub async fn prune_expired(&self, ttl: Duration) -> Vec<(i64, i64, Option<Locale>)> {
        let now = unix_now();
        let ttl_secs = ttl.as_secs() as i64;
        // Chats worth looking at, from a cache snapshot: the ones with an
        // expired record, plus the ones holding no record at all. The latter
        // used to be left alone for the process lifetime — every chat that ever
        // sent a message or ran a command stayed in the cache and in the
        // per-chat lock map — even though a chat with no live prompt is exactly
        // what the eviction below is for. The pruning itself re-reads and
        // writes under the per-chat lock below; taking no lock here means a
        // chat appearing later is simply picked up by the next sweep.
        let mut candidates: Vec<i64> = {
            let cache = self.cache.lock();
            cache
                .iter()
                .filter(|(_, data)| {
                    data.edit_message.is_empty()
                        || data
                            .edit_message
                            .values()
                            .any(|entry| entry.is_expired(now, ttl))
                })
                .map(|(chat_id, _)| *chat_id)
                .collect()
        };
        let cutoff = now - ttl_secs;
        let persisted = self
            .pool
            .with_conn_or(
                log::Level::Warn,
                "expired prompt scan failed",
                Vec::<i64>::new(),
                move |conn| {
                    let mut stmt = conn.prepare_cached(
                        "SELECT DISTINCT chat_id FROM edit_messages WHERE created_at <= ?1",
                    )?;
                    let rows = stmt.query_map(params![cutoff], |row| row.get::<_, i64>(0))?;
                    Ok(rows.filter_map(Result::ok).collect())
                },
            )
            .await;
        candidates.extend(persisted);
        candidates.sort_unstable();
        candidates.dedup();
        let mut removed = Vec::new();
        for chat_id in candidates {
            let lock = self.lock_for(chat_id);
            let _guard = lock.lock().await;
            let Ok(mut data) = self.load_locked(chat_id).await else {
                continue;
            };
            let chat_lang = data.language;
            let mut expired_ids = Vec::new();
            let mut chat_removed = Vec::new();
            data.edit_message.retain(|key, entry| {
                if !entry.is_expired(now, ttl) {
                    return true;
                }
                chat_removed.push((chat_id, *key, entry.locale.or(chat_lang)));
                expired_ids.push(*key);
                false
            });
            let remaining_empty = data.edit_message.is_empty();
            if !expired_ids.is_empty() {
                if !self
                    .persist_diff(chat_id, None, Vec::new(), expired_ids)
                    .await
                {
                    continue;
                }
                removed.extend(chat_removed);
                if !remaining_empty {
                    self.cache.lock().insert(chat_id, data);
                }
            }
            // Chats with no live edit records: evicted from the cache while
            // still holding the per-chat lock so a concurrent update cannot be
            // dropped between releasing the lock and removing from the cache.
            if remaining_empty {
                self.cache.lock().remove(&chat_id);
            }
        }
        // Per-chat locks go only while uncontended (the same rule as
        // rate_limit's prune): pulling a lock out from under an in-flight
        // update — between its `lock_for` clone and its `lock().await` —
        // would let a second writer `lock_for` a fresh one and enter the
        // critical section concurrently. A contended lock stays until a later
        // sweep, and dropping the uncontended ones also catches chats an
        // earlier sweep had to skip, so the map stays bounded.
        self.locks
            .lock()
            .retain(|_, lock| Arc::strong_count(lock) > 1);
        if !removed.is_empty() {
            log::info!(
                "pruned {} expired edit-before-forward record(s)",
                removed.len()
            );
        }
        removed
    }

    pub fn cache_stats(&self) -> (usize, usize) {
        (self.cache.lock().len(), self.locks.lock().len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn concurrent_updates_do_not_lose_edit_records() {
        let dir = tempfile::tempdir().unwrap();
        let pool = crate::db::open_store(dir.path().join("s.db").to_str().unwrap()).unwrap();
        let store = std::sync::Arc::new(ChatStore::new(pool));
        let mut handles = Vec::new();
        for i in 0..4 {
            let store = Arc::clone(&store);
            handles.push(tokio::spawn(async move {
                store
                    .update(1001, |data| {
                        data.edit_message.insert(
                            i,
                            EditMessage {
                                url: format!("https://x.com/u/status/{i}"),
                                chat_id: 1001,
                                forward_message_ids: vec![i],
                                template: String::new(),
                                created_at: 0,
                                locale: None,
                            },
                        );
                    })
                    .await
                    .unwrap();
            }));
        }
        for h in handles {
            h.await.unwrap();
        }
        let data = store.get(1001).await;
        assert_eq!(
            data.edit_message.len(),
            4,
            "concurrent get→mutate→set must not drop records"
        );
    }

    fn edit_entry(chat_id: i64, created_at: i64) -> EditMessage {
        EditMessage {
            url: "https://x.com/u/status/1".into(),
            chat_id,
            forward_message_ids: vec![9],
            template: String::new(),
            created_at,
            locale: None,
        }
    }

    #[tokio::test]
    async fn prune_removes_only_expired_records() {
        let dir = tempfile::tempdir().unwrap();
        let pool = crate::db::open_store(dir.path().join("p.db").to_str().unwrap()).unwrap();
        let store = ChatStore::new(pool);
        let now = unix_now();
        store
            .update(7, |data| {
                data.template.insert("t".into(), "[]".into());
                data.edit_message.insert(1, edit_entry(7, now - 3600));
                data.edit_message.insert(2, edit_entry(7, now));
            })
            .await
            .unwrap();

        let removed = store.prune_expired(Duration::from_secs(60)).await;

        assert_eq!(removed, vec![(7, 1, None)]);
        let data = store.get(7).await;
        assert!(data.edit_message.contains_key(&2), "live record pruned");
        assert_eq!(
            data.template.get("t").map(String::as_str),
            Some("[]"),
            "unrelated state lost by the prune"
        );
    }

    #[tokio::test]
    async fn persisted_expired_prompts_are_pruned_after_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cold.db");
        let pool = crate::db::open_store(path.to_str().unwrap()).unwrap();
        {
            let first = ChatStore::new(Arc::clone(&pool));
            first
                .update(7, |data| {
                    data.edit_message
                        .insert(1, edit_entry(7, unix_now() - 3600));
                })
                .await
                .unwrap();
        }
        let store = ChatStore::new(pool);
        assert!(store.cache.lock().get(&7).is_none());
        assert_eq!(
            store.prune_expired(Duration::from_secs(60)).await,
            vec![(7, 1, None)]
        );
    }

    #[tokio::test]
    async fn an_idle_chat_is_evicted_and_its_state_reloads() {
        let dir = tempfile::tempdir().unwrap();
        let pool = crate::db::open_store(dir.path().join("e.db").to_str().unwrap()).unwrap();
        let store = ChatStore::new(pool);
        // Durable settings and no prompt at all: this chat used to sit in the
        // cache (and in the per-chat lock map) for the process lifetime,
        // because the sweep only ever looked at chats with an *expired* record.
        store
            .update(9, |data| {
                data.forward_channel_id = Some(-100);
                data.message_format.insert("twitter".into(), "{url}".into());
            })
            .await
            .unwrap();
        assert!(store.cache.lock().contains_key(&9));

        let removed = store.prune_expired(Duration::from_secs(60)).await;

        assert!(removed.is_empty(), "nothing had expired");
        assert!(
            !store.cache.lock().contains_key(&9),
            "a chat with no live prompt must leave the cache"
        );
        assert!(!store.locks.lock().contains_key(&9), "…and its lock");
        // The DB kept the row, so the next use reloads everything it held.
        let data = store.get(9).await;
        assert_eq!(data.forward_channel_id, Some(-100));
        assert_eq!(
            data.message_format.get("twitter").map(String::as_str),
            Some("{url}")
        );
    }

    #[tokio::test]
    async fn a_live_prompt_keeps_its_chat_cached() {
        let dir = tempfile::tempdir().unwrap();
        let pool = crate::db::open_store(dir.path().join("k.db").to_str().unwrap()).unwrap();
        let store = ChatStore::new(pool);
        store
            .update(10, |data| {
                data.edit_message.insert(1, edit_entry(10, unix_now()));
            })
            .await
            .unwrap();

        store.prune_expired(Duration::from_secs(3600)).await;

        assert!(
            store.cache.lock().contains_key(&10),
            "a live prompt holds its chat in the cache"
        );
    }

    #[tokio::test]
    async fn prune_eviction_keeps_the_persisted_state() {
        // Every record expires → the chat is evicted from the cache; the
        // pruned state must already be in the DB when that happens.
        let dir = tempfile::tempdir().unwrap();
        let pool = crate::db::open_store(dir.path().join("p.db").to_str().unwrap()).unwrap();
        let store = ChatStore::new(pool);
        store
            .update(8, |data| {
                data.template.insert("keep".into(), "[]".into());
                data.edit_message.insert(1, edit_entry(8, 0));
            })
            .await
            .unwrap();

        let removed = store.prune_expired(Duration::from_secs(60)).await;

        assert_eq!(removed, vec![(8, 1, None)]);
        let data = store.get(8).await;
        assert!(data.edit_message.is_empty());
        assert_eq!(
            data.template.get("keep").map(String::as_str),
            Some("[]"),
            "eviction dropped state the DB never received"
        );
    }

    #[tokio::test]
    async fn a_failed_read_is_not_cached() {
        // A read that errors (busy, IO, a missing table) answers the default;
        // caching that answer would make the next get return it blind and the
        // next update write it back over the chat's real settings.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f.db");
        let pool = crate::db::open_store(path.to_str().unwrap()).unwrap();
        let raw = rusqlite::Connection::open(&path).unwrap();
        raw.execute_batch("DROP TABLE chat_state").unwrap();
        let store = ChatStore::new(pool);

        let first = store.get(7).await;
        assert!(first.forward_channel_id.is_none());
        assert!(
            !store.cache.lock().contains_key(&7),
            "a failed read must not poison the cache"
        );

        // The next get retries the DB and sees the real row.
        raw.execute_batch(
            "CREATE TABLE chat_state (chat_id TEXT PRIMARY KEY, payload TEXT NOT NULL)",
        )
        .unwrap();
        let real = ChatData {
            forward_channel_id: Some(42),
            ..ChatData::default()
        };
        raw.execute(
            "INSERT INTO chat_state (chat_id, payload) VALUES ('7', ?1)",
            rusqlite::params![serde_json::to_string(&real).unwrap()],
        )
        .unwrap();
        assert_eq!(store.get(7).await.forward_channel_id, Some(42));
    }

    #[tokio::test]
    async fn a_failed_read_does_not_overwrite_existing_state() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("update.db");
        let pool = crate::db::open_store(path.to_str().unwrap()).unwrap();
        let raw = rusqlite::Connection::open(&path).unwrap();
        let stored = "{\"forward_channel_id\":";
        raw.execute(
            "INSERT INTO chat_state (chat_id, payload) VALUES ('7', ?1)",
            rusqlite::params![stored],
        )
        .unwrap();
        let store = ChatStore::new(pool);
        let mut called = false;
        let result = store
            .update(7, |data| {
                called = true;
                data.message_format.insert("twitter".into(), "{url}".into());
            })
            .await;

        assert!(result.is_err());
        assert!(!called, "a failed load must not run a destructive mutation");
        assert!(!store.cache.lock().contains_key(&7));
        let payload: String = raw
            .query_row(
                "SELECT payload FROM chat_state WHERE chat_id='7'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(payload, stored, "the original row must remain unchanged");
    }

    #[tokio::test]
    async fn prune_spares_a_lock_someone_still_holds() {
        // The sweep evicts uncontended locks only: removing one an update
        // still holds (its `lock_for` clone alive) would let a second writer
        // create a fresh lock and enter the critical section concurrently.
        let dir = tempfile::tempdir().unwrap();
        let pool = crate::db::open_store(dir.path().join("l.db").to_str().unwrap()).unwrap();
        let store = ChatStore::new(pool);
        store
            .update(1, |data| {
                data.forward_channel_id = Some(-1);
            })
            .await
            .unwrap();

        let held = store.lock_for(1); // an update between lock_for and lock().await
        store.prune_expired(Duration::from_secs(60)).await;
        assert!(
            store.locks.lock().contains_key(&1),
            "a contended lock must survive the sweep"
        );

        drop(held);
        store.prune_expired(Duration::from_secs(60)).await;
        assert!(
            !store.locks.lock().contains_key(&1),
            "the next sweep drops it once uncontended"
        );
    }

    #[tokio::test]
    async fn failed_update_leaves_cache_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("e.db");
        let pool = crate::db::open_store(path.to_str().unwrap()).unwrap();
        let store = ChatStore::new(pool);

        let (_, saved) = store
            .update(1, |data| {
                data.forward_channel_id = Some(42);
            })
            .await
            .unwrap();
        assert!(saved);

        let raw = rusqlite::Connection::open(&path).unwrap();
        raw.execute_batch(
            "CREATE TRIGGER forbid_state_write BEFORE INSERT ON chat_state \
               BEGIN SELECT RAISE(ABORT, 'disk full'); END;
             CREATE TRIGGER forbid_state_update BEFORE UPDATE ON chat_state \
               BEGIN SELECT RAISE(ABORT, 'disk full'); END;",
        )
        .unwrap();

        let (_, saved) = store
            .update(1, |data| {
                data.forward_channel_id = Some(99);
            })
            .await
            .unwrap();
        assert!(!saved, "SQLite trigger must fail persistence");
        assert_eq!(
            store.get(1).await.forward_channel_id,
            Some(42),
            "a failed DB write must not pollute the in-memory cache"
        );
    }

    #[tokio::test]
    async fn failed_prune_does_not_return_removed_or_evict_prompt() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("p.db");
        let pool = crate::db::open_store(path.to_str().unwrap()).unwrap();
        let store = ChatStore::new(pool);
        let stale = unix_now() - 3600;
        store
            .update(1, |data| {
                data.edit_message.insert(10, edit_entry(1, stale));
            })
            .await
            .unwrap();

        let raw = rusqlite::Connection::open(&path).unwrap();
        raw.execute_batch(
            "CREATE TRIGGER forbid_edit_del BEFORE DELETE ON edit_messages \
               BEGIN SELECT RAISE(ABORT, 'disk busy'); END;",
        )
        .unwrap();

        let removed = store.prune_expired(Duration::from_secs(60)).await;
        assert!(
            removed.is_empty(),
            "failed DB delete must not report prompts as removed"
        );
        assert!(
            store.get(1).await.edit_message.contains_key(&10),
            "cache must remain consistent with DB when prune persistence fails"
        );
    }

    #[tokio::test]
    async fn noop_update_skips_database_write() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("noop.db");
        let pool = crate::db::open_store(path.to_str().unwrap()).unwrap();
        let store = ChatStore::new(pool);
        store
            .update(1, |data| {
                data.forward_channel_id = Some(-100);
            })
            .await
            .unwrap();

        let raw = rusqlite::Connection::open(&path).unwrap();
        raw.execute_batch(
            "CREATE TRIGGER forbid_state_ins BEFORE INSERT ON chat_state \
               BEGIN SELECT RAISE(ABORT, 'unexpected chat_state insert'); END;
             CREATE TRIGGER forbid_state_upd BEFORE UPDATE ON chat_state \
               BEGIN SELECT RAISE(ABORT, 'unexpected chat_state update'); END;
             CREATE TRIGGER forbid_edit_ins BEFORE INSERT ON edit_messages \
               BEGIN SELECT RAISE(ABORT, 'unexpected edit_messages insert'); END;
             CREATE TRIGGER forbid_edit_del BEFORE DELETE ON edit_messages \
               BEGIN SELECT RAISE(ABORT, 'unexpected edit_messages delete'); END;",
        )
        .unwrap();

        let (val, saved) = store.update(1, |_data| 7u32).await.unwrap();
        assert_eq!(val, 7);
        assert!(saved, "no-op update must skip SQLite writes cleanly");
    }

    #[tokio::test]
    async fn fine_grained_updates_isolate_chat_state_and_sibling_edit_rows() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("granular.db");
        let pool = crate::db::open_store(path.to_str().unwrap()).unwrap();
        let store = ChatStore::new(Arc::clone(&pool));
        let now = unix_now();
        store
            .update(5, |data| {
                data.forward_channel_id = Some(-200);
                data.edit_message.insert(10, edit_entry(5, now));
                data.edit_message.insert(20, edit_entry(5, now - 3600));
            })
            .await
            .unwrap();

        // Forbid any write to chat_state and any write/delete touching sibling
        // prompt 10 while mutating prompt 30 and pruning expired prompt 20.
        let raw = rusqlite::Connection::open(&path).unwrap();
        raw.execute_batch(
            "CREATE TRIGGER forbid_state_ins BEFORE INSERT ON chat_state \
               BEGIN SELECT RAISE(ABORT, 'chat_state should not be rewritten'); END;
             CREATE TRIGGER forbid_state_upd BEFORE UPDATE ON chat_state \
               BEGIN SELECT RAISE(ABORT, 'chat_state should not be updated'); END;
             CREATE TRIGGER forbid_sibling_del BEFORE DELETE ON edit_messages \
               WHEN OLD.prompt_message_id = 10 \
               BEGIN SELECT RAISE(ABORT, 'sibling edit row must not be deleted'); END;
             CREATE TRIGGER forbid_sibling_ins BEFORE INSERT ON edit_messages \
               WHEN NEW.prompt_message_id = 10 \
               BEGIN SELECT RAISE(ABORT, 'sibling edit row must not be reinserted'); END;",
        )
        .unwrap();

        let (_, saved) = store
            .update(5, |data| {
                data.edit_message.insert(30, edit_entry(5, now));
            })
            .await
            .unwrap();
        assert!(saved);

        let (_, saved) = store
            .update(5, |data| {
                data.edit_message.get_mut(&30).unwrap().template = "tpl".into();
            })
            .await
            .unwrap();
        assert!(saved);

        let pruned = store.prune_expired(Duration::from_secs(60)).await;
        assert_eq!(pruned, vec![(5, 20, None)]);

        // Now test the reverse: settings-only mutation must not touch edit_messages.
        raw.execute_batch(
            "DROP TRIGGER forbid_state_ins;
             DROP TRIGGER forbid_state_upd;
             CREATE TRIGGER forbid_any_edit_ins BEFORE INSERT ON edit_messages \
               BEGIN SELECT RAISE(ABORT, 'edit_messages should not be inserted'); END;
             CREATE TRIGGER forbid_any_edit_del BEFORE DELETE ON edit_messages \
               BEGIN SELECT RAISE(ABORT, 'edit_messages should not be deleted'); END;",
        )
        .unwrap();

        let (_, saved) = store
            .update(5, |data| {
                data.message_format.insert("twitter".into(), "{url}".into());
            })
            .await
            .unwrap();
        assert!(saved);

        // Fresh store reloads the exact persisted state from SQLite.
        let reloaded = ChatStore::new(pool).get(5).await;
        assert_eq!(reloaded.forward_channel_id, Some(-200));
        assert_eq!(reloaded.format_for("twitter"), "{url}");
        assert!(reloaded.edit_message.contains_key(&10));
        assert!(!reloaded.edit_message.contains_key(&20));
        assert_eq!(reloaded.edit_message[&30].template, "tpl");
    }
}
