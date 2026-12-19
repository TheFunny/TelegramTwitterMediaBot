//! Persistent cache of successfully sent posts.
//!
//! After a media send succeeds, the raw render data plus the Telegram
//! `file_id`s of the sent items are stored keyed by [`crate::site` cache
//! key]. A repeated link is then answered entirely from local state — no
//! re-fetch of the source site, no re-upload — and no media file is stored
//! on disk (the file ids point at Telegram's servers). Entries expire after
//! `Config::link_cache_ttl`; a stale entry is dropped lazily on read and
//! by the periodic prune in `main`.

use crate::db::now_f64;
use rusqlite::{OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::time::Duration;

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum CachedMediaKind {
    Photo,
    Video,
    Animation,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct CachedMedia {
    pub kind: CachedMediaKind,
    pub file_id: String,
    /// The media URL the send used, kept so an entry whose file ids stopped
    /// working can still be re-sent without touching the source site (see the
    /// bot's `invalidate_cache`). Empty for entries written before this field
    /// existed — those can only be dropped and re-fetched.
    #[serde(default)]
    pub url: String,
}

/// Everything needed to re-send a post without touching the source site:
/// the canonical URL, pre-escaped caption fields, and the file ids produced
/// by the original successful send.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct CachedPost {
    pub url: String,
    /// The site's built-in caption (used when the chat has no format
    /// override).
    pub caption: String,
    pub title: String,
    /// The post's body text. Defaulted on read: entries written before the
    /// title/content split carry it inside `title`.
    #[serde(default)]
    pub content: String,
    pub author: String,
    pub author_url: String,
    pub tags: String,
    pub sensitive: bool,
    pub media: Vec<CachedMedia>,
    /// Additional normalized cache keys (for example `bsky:<did>/<rkey>`)
    /// pointing at the same cached entry.
    #[serde(default)]
    pub alias_keys: Vec<String>,
}

/// SQLite-backed cache sharing `data/task_queue.db` with the queue and chat
/// state (same shared pool, see [`crate::db::open_store`]).
pub struct LinkCache {
    pool: Arc<crate::db::DbPool>,
}

impl LinkCache {
    /// Wraps the shared DB pool (the `link_cache` table lives in the merged
    /// schema alongside `tasks` and `chat_state`).
    pub fn new(pool: Arc<crate::db::DbPool>) -> Self {
        LinkCache { pool }
    }

    /// Returns the cached post if present and not expired. Expired rows are
    /// treated as a miss without issuing a `DELETE` on the read path (avoiding
    /// write-lock contention on reads; the periodic `prune` removes them).
    /// Unreadable/corrupted payloads are still dropped so they do not re-fail
    /// JSON parsing on every subsequent lookup.
    pub async fn get(&self, key: &str, ttl: Duration) -> Option<CachedPost> {
        let key = key.to_string();
        let ttl = ttl.as_secs_f64();
        self.pool
            .with_conn_or(
                log::Level::Warn,
                "link cache read failed",
                None,
                move |conn| {
                    let Some((payload, created_at)) = conn
                        .prepare_cached(
                            "SELECT payload, created_at FROM link_cache WHERE url = ?1",
                        )?
                        .query_row(params![key], |row| {
                            Ok((row.get::<_, String>(0)?, row.get::<_, f64>(1)?))
                        })
                        .optional()?
                    else {
                        return Ok(None);
                    };
                    if now_f64() - created_at > ttl {
                        return Ok(None);
                    }
                    match serde_json::from_str::<CachedPost>(&payload) {
                        Ok(post) => Ok(Some(post)),
                        Err(e) => {
                            // Unreadable payload (e.g. an older schema): drop it
                            // instead of re-failing the parse on every later hit.
                            conn.prepare_cached("DELETE FROM link_cache WHERE url = ?1")?
                                .execute(params![key])?;
                            Err(rusqlite::Error::ToSqlConversionFailure(Box::new(e)))
                        }
                    }
                },
            )
            .await
    }

    #[cfg(test)]
    pub async fn put(&self, key: &str, post: &CachedPost) {
        self.put_many(&[key.to_string()], post).await;
    }

    /// Writes the same cached post under one or more keys (canonical + alias
    /// keys) in a single transaction, serializing the JSON payload once.
    pub async fn put_many(&self, keys: &[String], post: &CachedPost) {
        if keys.is_empty() {
            return;
        }
        let keys = keys.to_vec();
        let payload = serde_json::to_string(post).expect("cached post serializes");
        self.pool
            .with_conn_or(
                log::Level::Warn,
                "link cache write failed",
                (),
                move |conn| {
                    let ts = now_f64();
                    if keys.len() == 1 {
                        conn.prepare_cached(
                            "INSERT OR REPLACE INTO link_cache (url, payload, created_at) \
                             VALUES (?1, ?2, ?3)",
                        )?
                        .execute(params![&keys[0], &payload, ts])?;
                    } else {
                        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                        {
                            let mut stmt = tx.prepare_cached(
                                "INSERT OR REPLACE INTO link_cache (url, payload, created_at) \
                                 VALUES (?1, ?2, ?3)",
                            )?;
                            for key in &keys {
                                stmt.execute(params![key, &payload, ts])?;
                            }
                        }
                        tx.commit()?;
                    }
                    Ok(())
                },
            )
            .await;
    }

    /// Drops an entry (e.g. a cached file id that turned out invalid).
    pub async fn remove(&self, key: &str) {
        self.remove_many(&[key.to_string()]).await;
    }

    /// Drops one or more entries (canonical + alias keys) in a single
    /// transaction.
    pub async fn remove_many(&self, keys: &[String]) {
        if keys.is_empty() {
            return;
        }
        let keys = keys.to_vec();
        self.pool
            .with_conn_or(
                log::Level::Warn,
                "link cache delete failed",
                (),
                move |conn| {
                    if keys.len() == 1 {
                        conn.prepare_cached("DELETE FROM link_cache WHERE url = ?1")?
                            .execute(params![&keys[0]])?;
                    } else {
                        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                        {
                            let mut stmt =
                                tx.prepare_cached("DELETE FROM link_cache WHERE url = ?1")?;
                            for key in &keys {
                                stmt.execute(params![key])?;
                            }
                        }
                        tx.commit()?;
                    }
                    Ok(())
                },
            )
            .await;
    }

    /// Removes expired entries; returns how many were deleted.
    pub async fn prune(&self, ttl: Duration) -> usize {
        let cutoff = now_f64() - ttl.as_secs_f64();
        self.pool
            .with_conn_or(
                log::Level::Warn,
                "link cache prune failed",
                0,
                move |conn| {
                    conn.prepare_cached("DELETE FROM link_cache WHERE created_at < ?1")?
                        .execute(params![cutoff])
                },
            )
            .await
    }

    /// Deletes one entry (by normalized cache key) or the whole cache when
    /// `key` is `None`. Returns how many rows were removed.
    pub async fn clear(&self, key: Option<&str>) -> usize {
        let key = key.map(str::to_string);
        self.pool
            .with_conn_or(
                log::Level::Warn,
                "link cache clear failed",
                0,
                move |conn| match &key {
                    Some(key) => conn
                        .prepare_cached("DELETE FROM link_cache WHERE url = ?1")?
                        .execute(params![key]),
                    None => conn.prepare_cached("DELETE FROM link_cache")?.execute([]),
                },
            )
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ctx::test_support::cached_photo;

    /// A payload written before the title/content split has no `content`
    /// field. It must still read back — the cache deletes what it cannot
    /// parse — with its text left where it was stored (`title`) and the
    /// caption it replays untouched. No migration: a self-hosted cache entry
    /// lives one TTL, and moving the text would only reshuffle `/set_format`
    /// placeholders until it expires.
    #[tokio::test]
    async fn pre_split_entry_still_parses() {
        let dir = tempfile::tempdir().unwrap();
        let cache = LinkCache::new(
            crate::db::open_store(dir.path().join("c.db").to_str().unwrap()).unwrap(),
        );
        let legacy = serde_json::json!({
            "url": "https://x.com/u/status/1",
            "caption": "https://x.com/u/status/1\n<a href=\"au\">a</a>: old text",
            "title": "old text",
            "author": "a",
            "author_url": "au",
            "tags": "",
            "sensitive": false,
            "media": [{"kind": "photo", "file_id": "AgAC..."}]
        });
        {
            let conn = rusqlite::Connection::open(dir.path().join("c.db")).unwrap();
            conn.execute(
                "INSERT INTO link_cache (url, payload, created_at) VALUES (?1, ?2, ?3)",
                params!["twitter:1", legacy.to_string(), now_f64()],
            )
            .unwrap();
        }

        let got = cache
            .get("twitter:1", Duration::from_secs(3600))
            .await
            .expect("a pre-split payload must not be dropped");
        assert_eq!(got.title, "old text");
        assert_eq!(got.content, "");
        assert_eq!(
            got.caption,
            "https://x.com/u/status/1\n<a href=\"au\">a</a>: old text"
        );
    }

    #[tokio::test]
    async fn put_get_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let cache = LinkCache::new(
            crate::db::open_store(dir.path().join("c.db").to_str().unwrap()).unwrap(),
        );
        cache.put("twitter:1", &cached_photo()).await;
        let got = cache.get("twitter:1", Duration::from_secs(3600)).await;
        assert!(got.is_some());
        let got = got.unwrap();
        assert_eq!(got.url, "https://x.com/u/status/1");
        assert_eq!(got.media[0].file_id, "AgAC-file-id");
        // The source URL rides along: it is what a degraded entry falls back to.
        assert_eq!(got.media[0].url, "https://pbs.twimg.com/media/photo.jpg");
    }

    #[tokio::test]
    async fn expired_entry_returns_none_without_deleting_on_read() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("c.db");
        let cache = LinkCache::new(crate::db::open_store(db_path.to_str().unwrap()).unwrap());
        cache.put("twitter:1", &cached_photo()).await;
        // Force the row into the past so a 1s TTL expires it, and forbid
        // DELETEs to prove reads do not contend on SQLite's write lock.
        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.execute("UPDATE link_cache SET created_at = created_at - 100", [])
                .unwrap();
            conn.execute_batch(
                "CREATE TRIGGER forbid_cache_delete BEFORE DELETE ON link_cache \
                 BEGIN SELECT RAISE(ABORT, 'read path must not delete expired rows'); END;",
            )
            .unwrap();
        }
        assert!(
            cache
                .get("twitter:1", Duration::from_secs(1))
                .await
                .is_none()
        );
        // Periodic prune (not read) removes the expired row.
        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.execute_batch("DROP TRIGGER forbid_cache_delete")
                .unwrap();
        }
        assert_eq!(cache.prune(Duration::from_secs(1)).await, 1);
        assert!(
            cache
                .get("twitter:1", Duration::from_secs(3600))
                .await
                .is_none()
        );
    }

    #[tokio::test]
    async fn put_many_and_remove_many_batch_alias_keys() {
        let dir = tempfile::tempdir().unwrap();
        let cache = LinkCache::new(
            crate::db::open_store(dir.path().join("m.db").to_str().unwrap()).unwrap(),
        );
        let keys = vec!["bsky:alice/1".to_string(), "bsky:did:plc:123/1".to_string()];
        cache.put_many(&keys, &cached_photo()).await;
        assert!(
            cache
                .get("bsky:alice/1", Duration::from_secs(3600))
                .await
                .is_some()
        );
        assert!(
            cache
                .get("bsky:did:plc:123/1", Duration::from_secs(3600))
                .await
                .is_some()
        );
        cache.remove_many(&keys).await;
        assert!(
            cache
                .get("bsky:alice/1", Duration::from_secs(3600))
                .await
                .is_none()
        );
        assert!(
            cache
                .get("bsky:did:plc:123/1", Duration::from_secs(3600))
                .await
                .is_none()
        );
    }

    #[tokio::test]
    async fn unreadable_entry_is_dropped_on_read() {
        // A payload from an older schema must not be re-parsed on every hit:
        // the row is removed and the read reports a miss.
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("c.db");
        let cache = LinkCache::new(crate::db::open_store(db_path.to_str().unwrap()).unwrap());
        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.execute(
                "INSERT INTO link_cache (url, payload, created_at) VALUES (?1, ?2, ?3)",
                params!["twitter:1", "{not json", now_f64()],
            )
            .unwrap();
        }

        assert!(
            cache
                .get("twitter:1", Duration::from_secs(3600))
                .await
                .is_none()
        );
        // Dropped, not left behind for the next hit.
        assert_eq!(cache.clear(None).await, 0, "corrupted row still present");
    }

    #[tokio::test]
    async fn remove_and_prune() {
        let dir = tempfile::tempdir().unwrap();
        let cache = LinkCache::new(
            crate::db::open_store(dir.path().join("c.db").to_str().unwrap()).unwrap(),
        );
        cache.put("twitter:1", &cached_photo()).await;
        cache.put("pixiv:2", &cached_photo()).await;
        cache.remove("twitter:1").await;
        assert!(
            cache
                .get("twitter:1", Duration::from_secs(3600))
                .await
                .is_none()
        );
        assert!(
            cache
                .get("pixiv:2", Duration::from_secs(3600))
                .await
                .is_some()
        );
        {
            let conn = rusqlite::Connection::open(dir.path().join("c.db")).unwrap();
            conn.execute("UPDATE link_cache SET created_at = created_at - 100", [])
                .unwrap();
        }
        assert_eq!(cache.prune(Duration::from_secs(1)).await, 1);
        assert!(
            cache
                .get("pixiv:2", Duration::from_secs(3600))
                .await
                .is_none()
        );
    }

    #[tokio::test]
    async fn clear_one_entry_or_all() {
        let dir = tempfile::tempdir().unwrap();
        let cache = LinkCache::new(
            crate::db::open_store(dir.path().join("c.db").to_str().unwrap()).unwrap(),
        );
        cache.put("twitter:1", &cached_photo()).await;
        cache.put("pixiv:2", &cached_photo()).await;
        // By key: only the matching row is removed.
        assert_eq!(cache.clear(Some("twitter:1")).await, 1);
        assert!(
            cache
                .get("twitter:1", Duration::from_secs(3600))
                .await
                .is_none()
        );
        assert!(
            cache
                .get("pixiv:2", Duration::from_secs(3600))
                .await
                .is_some()
        );
        // Whole cache: nothing left; removing an absent key deletes 0 rows.
        assert_eq!(cache.clear(None).await, 1);
        assert!(
            cache
                .get("pixiv:2", Duration::from_secs(3600))
                .await
                .is_none()
        );
        assert_eq!(cache.clear(None).await, 0);
    }
}
