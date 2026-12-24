//! Short-lived in-memory tokens bridging inline empty-result buttons
//! (`InlineQueryResultsButton` `start_parameter = "cache_<token>"`) to private
//! `/start cache_<token>` caching.
//!
//! Telegram caps `start_parameter` at 64 ASCII `[A-Za-z0-9_-]` characters, so
//! arbitrary post URLs cannot be carried directly. Tokens stay bound to the
//! requesting `user_id`, expire after [`INLINE_CACHE_TOKEN_TTL`], and are
//! consumed once on `/start`.

use super::page_select::PageSelection;
use parking_lot::Mutex;
use std::collections::HashMap;
use std::time::{Duration, Instant};

/// Prefix shared by `InlineQueryResultsButton` start parameters and `/start`
/// deep-link parsing.
pub(crate) const INLINE_CACHE_PREFIX: &str = "cache_";

/// How long an issued inline cache button remains valid.
pub(crate) const INLINE_CACHE_TOKEN_TTL: Duration = Duration::from_secs(600);

/// Hard cap on simultaneously tracked pending tokens to bound memory.
const MAX_PENDING_TOKENS: usize = 1000;

/// Payload returned when a valid `cache_<token>` parameter is consumed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PendingInlineCache {
    pub url: String,
    pub cache_key: String,
    pub pages: Option<PageSelection>,
}

#[derive(Clone, Debug)]
struct StoredToken {
    user_id: u64,
    url: String,
    cache_key: String,
    pages: Option<PageSelection>,
    created_at: Instant,
}

#[derive(Default)]
struct TokenMap {
    entries: HashMap<String, StoredToken>,
}

impl TokenMap {
    fn issue_at(
        &mut self,
        user_id: u64,
        url: &str,
        cache_key: &str,
        pages: Option<PageSelection>,
        now: Instant,
    ) -> String {
        self.prune_expired_at(now, INLINE_CACHE_TOKEN_TTL);
        // Reuse an existing live token for the same user + post + page slice so
        // repeated inline queries do not accumulate duplicate entries.
        if let Some((token, entry)) = self
            .entries
            .iter_mut()
            .find(|(_, e)| e.user_id == user_id && e.cache_key == cache_key && e.pages == pages)
        {
            entry.url = url.to_string();
            entry.created_at = now;
            return format!("{INLINE_CACHE_PREFIX}{token}");
        }
        while self.entries.len() >= MAX_PENDING_TOKENS {
            let Some(oldest_key) = self
                .entries
                .iter()
                .min_by_key(|(_, e)| e.created_at)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            self.entries.remove(&oldest_key);
        }
        let token = loop {
            let candidate = format!("{:016x}", rand::random::<u64>());
            if !self.entries.contains_key(&candidate) {
                break candidate;
            }
        };
        self.entries.insert(
            token.clone(),
            StoredToken {
                user_id,
                url: url.to_string(),
                cache_key: cache_key.to_string(),
                pages,
                created_at: now,
            },
        );
        format!("{INLINE_CACHE_PREFIX}{token}")
    }

    fn consume_at(
        &mut self,
        user_id: u64,
        start_param: &str,
        now: Instant,
    ) -> Option<PendingInlineCache> {
        let token = start_param.strip_prefix(INLINE_CACHE_PREFIX)?;
        let entry = self.entries.get(token)?;
        if now.saturating_duration_since(entry.created_at) >= INLINE_CACHE_TOKEN_TTL {
            self.entries.remove(token);
            return None;
        }
        if entry.user_id != user_id {
            return None;
        }
        let entry = self.entries.remove(token)?;
        Some(PendingInlineCache {
            url: entry.url,
            cache_key: entry.cache_key,
            pages: entry.pages,
        })
    }

    fn prune_expired_at(&mut self, now: Instant, ttl: Duration) -> usize {
        let before = self.entries.len();
        self.entries
            .retain(|_, entry| now.saturating_duration_since(entry.created_at) < ttl);
        before - self.entries.len()
    }
}

/// Thread-safe store of short-lived inline-to-PM cache tokens, injected via
/// [`crate::ctx::AppContext`].
#[derive(Default)]
pub struct InlineCacheTokens {
    inner: Mutex<TokenMap>,
}

impl InlineCacheTokens {
    pub fn new() -> Self {
        Self::default()
    }

    /// Issues (or refreshes) a `cache_<hex>` Telegram `start_parameter` for
    /// `(user_id, cache_key, pages)`.
    pub(crate) fn issue(
        &self,
        user_id: u64,
        url: &str,
        cache_key: &str,
        pages: Option<PageSelection>,
    ) -> String {
        self.inner
            .lock()
            .issue_at(user_id, url, cache_key, pages, Instant::now())
    }

    /// Consumes a `cache_<hex>` parameter if it exists, has not expired, and
    /// belongs to `user_id`.
    pub(crate) fn consume(&self, user_id: u64, start_param: &str) -> Option<PendingInlineCache> {
        self.inner
            .lock()
            .consume_at(user_id, start_param, Instant::now())
    }

    /// Removes expired tokens; called by the periodic sweep in `main.rs`.
    pub fn prune_expired(&self) -> usize {
        self.inner
            .lock()
            .prune_expired_at(Instant::now(), INLINE_CACHE_TOKEN_TTL)
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.inner.lock().entries.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn issue_reuse_consume_user_isolation_and_expiry() {
        let mut map = TokenMap::default();
        let t0 = Instant::now();

        let param = map.issue_at(5, "https://www.pixiv.net/artworks/1", "pixiv:1", None, t0);
        assert!(param.starts_with(INLINE_CACHE_PREFIX));
        assert!(param.len() <= 64);
        assert!(
            param
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        );

        // Same user + same cache_key reuses the existing token and updates URL.
        let param2 = map.issue_at(
            5,
            "https://www.pixiv.net/en/artworks/1",
            "pixiv:1",
            None,
            t0 + Duration::from_secs(5),
        );
        assert_eq!(param2, param);
        assert_eq!(map.entries.len(), 1);

        // Another user cannot consume user 5's token (and does not delete it).
        assert_eq!(
            map.consume_at(99, &param, t0 + Duration::from_secs(10)),
            None
        );
        assert_eq!(map.entries.len(), 1);

        // Invalid prefix is ignored.
        assert_eq!(
            map.consume_at(5, "other_1234", t0 + Duration::from_secs(10)),
            None
        );

        // Owner consumes once; second consume fails.
        let consumed = map
            .consume_at(5, &param, t0 + Duration::from_secs(10))
            .expect("valid token");
        assert_eq!(consumed.url, "https://www.pixiv.net/en/artworks/1");
        assert_eq!(consumed.cache_key, "pixiv:1");
        assert_eq!(
            map.consume_at(5, &param, t0 + Duration::from_secs(11)),
            None
        );

        // Expired token cannot be consumed and is evicted.
        let expiring = map.issue_at(5, "https://www.pixiv.net/artworks/2", "pixiv:2", None, t0);
        assert_eq!(
            map.consume_at(5, &expiring, t0 + INLINE_CACHE_TOKEN_TTL),
            None
        );
        assert!(map.entries.is_empty());
    }

    #[test]
    fn capacity_cap_evicts_oldest_and_prune_removes_expired_only() {
        let mut map = TokenMap::default();
        let t0 = Instant::now();
        for i in 0..=MAX_PENDING_TOKENS {
            map.issue_at(
                i as u64,
                &format!("https://www.pixiv.net/artworks/{i}"),
                &format!("pixiv:{i}"),
                None,
                t0 + Duration::from_millis(i as u64),
            );
        }
        assert_eq!(map.entries.len(), MAX_PENDING_TOKENS);
        assert!(
            !map.entries.values().any(|e| e.cache_key == "pixiv:0"),
            "oldest entry must be evicted when cap is exceeded"
        );

        let pruned = map.prune_expired_at(
            t0 + INLINE_CACHE_TOKEN_TTL + Duration::from_millis(10),
            INLINE_CACHE_TOKEN_TTL,
        );
        assert_eq!(pruned, 10);
        assert_eq!(map.entries.len(), MAX_PENDING_TOKENS - 10);
    }
}
