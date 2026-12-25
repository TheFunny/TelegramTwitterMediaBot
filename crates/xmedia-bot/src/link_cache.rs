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

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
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
    /// Optional smaller variant URL so a degraded cache entry retains oversize
    /// fallback behavior without re-fetching the source site.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_url: Option<String>,
    /// Optional remote poster/thumbnail URL so degraded inline videos and MP4
    /// animations remain servable without re-fetching.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thumbnail_url: Option<String>,
}

impl CachedMedia {
    pub fn new(kind: CachedMediaKind, file_id: impl Into<String>, url: impl Into<String>) -> Self {
        Self {
            kind,
            file_id: file_id.into(),
            url: url.into(),
            fallback_url: None,
            thumbnail_url: None,
        }
    }

    /// True when this item carries a Telegram `file_id` (not degraded).
    pub fn has_file_id(&self) -> bool {
        !self.file_id.is_empty()
    }

    /// True when the `file_id` was cleared and only the source URL remains.
    pub fn is_degraded(&self) -> bool {
        self.file_id.is_empty()
    }

    /// True when this slot can be replayed from cache without re-fetching the
    /// source site: either it carries a Telegram `file_id` or a valid HTTP(S)
    /// source URL. Slots created for unsent local media (empty `file_id` and
    /// empty/non-HTTP `url`) return `false` so callers fall through to a fresh
    /// fetch instead of attempting `MediaRef::Source("")`.
    pub fn is_replayable(&self) -> bool {
        self.has_file_id() || crate::send::is_http_url(&self.url)
    }
}

fn default_pre_escaped() -> bool {
    true
}

/// Everything needed to re-send a post without touching the source site:
/// the canonical URL, caption fields, and the file ids produced by the
/// original successful send.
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
    /// Legacy rows written before the raw `PostMeta` refactor stored
    /// HTML-escaped `author`/`title`/`content`/`tags` and omit this field
    /// (so they deserialize as `true`). Fresh entries store raw text and write
    /// `false`.
    #[serde(default = "default_pre_escaped")]
    pub pre_escaped: bool,
}

impl CachedPost {
    /// True when at least one media item still carries a Telegram `file_id`.
    pub fn has_file_ids(&self) -> bool {
        self.media.iter().any(CachedMedia::has_file_id)
    }

    /// True when file ids can be cleared while keeping replayable HTTP(S) source
    /// URLs for every item.
    pub fn is_degradable(&self) -> bool {
        !self.media.is_empty()
            && self.media.iter().all(|m| crate::send::is_http_url(&m.url))
            && self.has_file_ids()
    }

    fn decode_field<'a>(&'a self, value: &'a str) -> std::borrow::Cow<'a, str> {
        if self.pre_escaped {
            html_escape::decode_html_entities(value)
        } else {
            std::borrow::Cow::Borrowed(value)
        }
    }

    pub fn raw_title(&self) -> std::borrow::Cow<'_, str> {
        self.decode_field(&self.title)
    }

    pub fn raw_content(&self) -> std::borrow::Cow<'_, str> {
        self.decode_field(&self.content)
    }

    /// Raw (unescaped) title + content joined the same way built-in captions
    /// join them.
    pub fn raw_text(&self) -> String {
        x_media::site::compose_text(&self.raw_title(), &self.raw_content())
    }

    /// Renders this cached post with the chat's per-site `format` (empty =
    /// built-in caption), decoding legacy `pre_escaped` entries first so HTML
    /// escaping happens exactly once.
    pub fn render_caption(&self, format: &str) -> String {
        let author = self.decode_field(&self.author);
        let title = self.decode_field(&self.title);
        let content = self.decode_field(&self.content);
        let tags = self.decode_field(&self.tags);
        x_media::site::caption_from_fields(
            format,
            &self.caption,
            &self.url,
            x_media::site::CaptionFields {
                author: &author,
                author_url: &self.author_url,
                title: &title,
                content: &content,
                tags: &tags,
            },
        )
    }
}

/// Collects `primary_key` together with every alias key recorded on `post`,
/// deduplicated while preserving order. When `include_canonical` is true, also
/// includes the canonical key derived from `post.url` (used on delete when the
/// lookup key may itself be an alias).
fn keys_for_post(primary_key: &str, post: &CachedPost, include_canonical: bool) -> Vec<String> {
    let mut keys = Vec::with_capacity(2 + post.alias_keys.len());
    keys.push(primary_key.to_string());
    if include_canonical
        && let Some(canonical) = x_media::site::cache_key(&post.url)
        && !keys.contains(&canonical)
    {
        keys.push(canonical);
    }
    for alias in &post.alias_keys {
        if !keys.contains(alias) {
            keys.push(alias.clone());
        }
    }
    keys
}

/// Deletes `key` together with every canonical/alias key recorded on the stored
/// [`CachedPost`] in one write transaction. Returns total rows removed.
fn delete_key_and_aliases(conn: &mut rusqlite::Connection, key: &str) -> rusqlite::Result<usize> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let payload: Option<String> = tx
        .prepare_cached("SELECT payload FROM link_cache WHERE url = ?1")?
        .query_row(params![key], |row| row.get::<_, String>(0))
        .optional()?;
    let Some(payload) = payload else {
        tx.commit()?;
        return Ok(0);
    };
    let keys = match serde_json::from_str::<CachedPost>(&payload) {
        Ok(post) => keys_for_post(key, &post, true),
        Err(_) => vec![key.to_string()],
    };
    let mut removed = 0;
    {
        let mut stmt = tx.prepare_cached("DELETE FROM link_cache WHERE url = ?1")?;
        for k in &keys {
            removed += stmt.execute(params![k])?;
        }
    }
    tx.commit()?;
    Ok(removed)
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
        self.put_post(key, post).await;
    }

    /// Writes `post` under `primary_key` plus its canonical URL key and every
    /// alias key in a single transaction, serializing the JSON payload once.
    pub async fn put_post(&self, primary_key: &str, post: &CachedPost) {
        let keys = keys_for_post(primary_key, post, false);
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

    /// Drops an entry together with any canonical/alias keys recorded on it
    /// (e.g. a cached file id that turned out invalid).
    pub async fn remove(&self, key: &str) {
        let key = key.to_string();
        self.pool
            .with_conn_or(
                log::Level::Warn,
                "link cache delete failed",
                (),
                move |conn| {
                    delete_key_and_aliases(conn, &key)?;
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

    /// Deletes one entry (and its alias keys, by normalized cache key) or the
    /// whole cache when `key` is `None`. Returns how many rows were removed.
    pub async fn clear(&self, key: Option<&str>) -> usize {
        let key = key.map(str::to_string);
        self.pool
            .with_conn_or(
                log::Level::Warn,
                "link cache clear failed",
                0,
                move |conn| match &key {
                    Some(key) => delete_key_and_aliases(conn, key),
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
        assert!(
            got.pre_escaped,
            "legacy entries without pre_escaped must default to true"
        );
        assert_eq!(
            got.caption,
            "https://x.com/u/status/1\n<a href=\"au\">a</a>: old text"
        );
        // Legacy pre-escaped entry with HTML entities must not double-escape.
        let mut legacy_escaped = got;
        legacy_escaped.title = "A &amp; B".into();
        assert_eq!(legacy_escaped.render_caption("{title}"), "A &amp; B");
        assert_eq!(legacy_escaped.raw_text(), "A & B");
    }

    fn new_cache() -> (LinkCache, std::path::PathBuf, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cache.db");
        let pool = crate::db::open_store(path.to_str().unwrap()).unwrap();
        (LinkCache::new(pool), path, dir)
    }

    #[tokio::test]
    async fn put_get_roundtrip() {
        let (cache, _path, _dir) = new_cache();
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
        let (cache, db_path, _dir) = new_cache();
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
    async fn put_post_remove_and_clear_cascade_alias_keys() {
        let (cache, _path, _dir) = new_cache();
        let mut post = cached_photo();
        post.url = "https://bsky.app/profile/alice.bsky.social/post/1".into();
        post.alias_keys = vec!["bsky:did:plc:123/1".to_string()];

        // put_post writes both the canonical key and every alias key.
        cache.put_post("bsky:alice.bsky.social/1", &post).await;
        assert!(
            cache
                .get("bsky:alice.bsky.social/1", Duration::from_secs(3600))
                .await
                .is_some()
        );
        assert!(
            cache
                .get("bsky:did:plc:123/1", Duration::from_secs(3600))
                .await
                .is_some()
        );

        // Clearing by canonical key removes the alias row too.
        assert_eq!(cache.clear(Some("bsky:alice.bsky.social/1")).await, 2);
        assert!(
            cache
                .get("bsky:alice.bsky.social/1", Duration::from_secs(3600))
                .await
                .is_none()
        );
        assert!(
            cache
                .get("bsky:did:plc:123/1", Duration::from_secs(3600))
                .await
                .is_none()
        );

        // Clearing by alias key also removes the canonical row.
        cache.put_post("bsky:alice.bsky.social/1", &post).await;
        assert_eq!(cache.clear(Some("bsky:did:plc:123/1")).await, 2);
        assert!(
            cache
                .get("bsky:alice.bsky.social/1", Duration::from_secs(3600))
                .await
                .is_none()
        );

        // remove() cascades aliases identically.
        cache.put_post("bsky:alice.bsky.social/1", &post).await;
        cache.remove("bsky:alice.bsky.social/1").await;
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
        let (cache, db_path, _dir) = new_cache();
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
    async fn clear_one_entry_or_all() {
        let (cache, _path, _dir) = new_cache();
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

    #[test]
    fn is_degradable_and_raw_caption_escaping() {
        let mut post = cached_photo();
        assert!(post.is_degradable(), "has file_id and non-empty url");

        post.media[0].url.clear();
        assert!(!post.is_degradable(), "missing source url cannot degrade");

        post.media[0].url = "https://pbs.twimg.com/media/photo.jpg".into();
        post.media[0].file_id.clear();
        assert!(
            !post.is_degradable(),
            "already degraded entry is not degradable"
        );

        post.media.clear();
        assert!(!post.is_degradable(), "empty media is not degradable");

        let mut raw_post = cached_photo();
        raw_post.pre_escaped = false;
        raw_post.author = "A & B <C>".into();
        raw_post.title = "T <1>".into();
        let rendered = raw_post.render_caption("{author}: {title}");
        assert_eq!(rendered, "A &amp; B &lt;C&gt;: T &lt;1&gt;");
    }

    #[test]
    fn is_replayable_requires_file_id_or_http_url() {
        assert!(CachedMedia::new(CachedMediaKind::Photo, "fid", "").is_replayable());
        assert!(
            CachedMedia::new(CachedMediaKind::Photo, "", "https://cdn.example/1.jpg")
                .is_replayable()
        );
        assert!(
            CachedMedia::new(CachedMediaKind::Video, "", "http://cdn.example/1.mp4")
                .is_replayable()
        );
        assert!(
            !CachedMedia::new(CachedMediaKind::Video, "", "").is_replayable(),
            "empty file_id and empty url must not be replayable"
        );
        assert!(
            !CachedMedia::new(CachedMediaKind::Video, "", "/tmp/tgxmb-1/video.mp4").is_replayable(),
            "local filesystem path without file_id must not be replayable"
        );

        let mut local_only = cached_photo();
        local_only.media[0].url = "/tmp/tgxmb-1/video.mp4".into();
        assert!(
            !local_only.is_degradable(),
            "non-HTTP url must not be treated as degradable"
        );
    }
}
