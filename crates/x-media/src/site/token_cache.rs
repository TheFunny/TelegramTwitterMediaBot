//! Generic single-flight cache for expiring auth tokens/tickets.
//!
//! Uses a short-lived `RwLock` for the read fast path (never held across
//! `.await`) and a `tokio::sync::Mutex` to serialize refreshes so concurrent
//! callers on cold start or expiry share a single network round trip.

use std::future::Future;
use std::sync::RwLock;
use std::time::{Duration, Instant};

struct CachedEntry<T> {
    value: T,
    expires_at: Instant,
}

/// Process-local or client-local cache for a single expiring token.
pub(crate) struct ExpiringToken<T> {
    cached: RwLock<Option<CachedEntry<T>>>,
    refresh_lock: tokio::sync::Mutex<()>,
}

impl<T> ExpiringToken<T> {
    pub(crate) const fn new() -> Self {
        Self {
            cached: RwLock::new(None),
            refresh_lock: tokio::sync::Mutex::const_new(()),
        }
    }
}

impl<T: Clone> ExpiringToken<T> {
    /// Returns the cached value if it is still valid at `now`.
    pub(crate) fn read_at(&self, now: Instant) -> Option<T> {
        let guard = self.cached.read().unwrap_or_else(|e| e.into_inner());
        guard
            .as_ref()
            .filter(|entry| now < entry.expires_at)
            .map(|entry| entry.value.clone())
    }

    /// Stores `value` with `expires_at` unless a strictly fresher entry is
    /// already cached, and returns the active cached value.
    pub(crate) fn store_at(&self, value: T, expires_at: Instant) -> T {
        let mut guard = self.cached.write().unwrap_or_else(|e| e.into_inner());
        let replace = match guard.as_ref() {
            None => true,
            Some(existing) => existing.expires_at < expires_at,
        };
        if replace {
            *guard = Some(CachedEntry { value, expires_at });
        }
        guard
            .as_ref()
            .expect("entry was either present or just inserted")
            .value
            .clone()
    }

    /// Returns a live cached token, or refreshes it under a single-flight lock.
    pub(crate) async fn get_or_refresh<F, Fut, E>(&self, fetch: F) -> Result<T, E>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<(T, Duration), E>>,
    {
        if let Some(value) = self.read_at(Instant::now()) {
            return Ok(value);
        }
        let _refresh_guard = self.refresh_lock.lock().await;
        if let Some(value) = self.read_at(Instant::now()) {
            return Ok(value);
        }
        let (value, ttl) = fetch().await?;
        let expires_at = Instant::now() + ttl;
        Ok(self.store_at(value, expires_at))
    }

    /// Best-effort variant of [`Self::get_or_refresh`] for optional tokens
    /// (e.g. anti-bot tickets that degrade gracefully to `None`).
    pub(crate) async fn get_or_refresh_opt<F, Fut>(&self, fetch: F) -> Option<T>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Option<(T, Duration)>>,
    {
        if let Some(value) = self.read_at(Instant::now()) {
            return Some(value);
        }
        let _refresh_guard = self.refresh_lock.lock().await;
        if let Some(value) = self.read_at(Instant::now()) {
            return Some(value);
        }
        let (value, ttl) = fetch().await?;
        let expires_at = Instant::now() + ttl;
        Some(self.store_at(value, expires_at))
    }

    /// Unconditionally clears any cached token (e.g. admin `/recheck_pixiv`).
    pub(crate) fn clear(&self) {
        *self.cached.write().unwrap_or_else(|e| e.into_inner()) = None;
    }

    /// Drops the cached entry only if it matches `stale`, so a caller observing
    /// an auth error on an older token never evicts a newer refresh.
    pub(crate) fn invalidate_if_eq<Q>(&self, stale: &Q)
    where
        T: PartialEq<Q>,
        Q: ?Sized,
    {
        let mut guard = self.cached.write().unwrap_or_else(|e| e.into_inner());
        if guard.as_ref().is_some_and(|entry| entry.value == *stale) {
            *guard = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn read_and_store_respect_expiry_and_freshness() {
        let cache: ExpiringToken<Arc<str>> = ExpiringToken::new();
        let now = Instant::now();
        assert!(cache.read_at(now).is_none());

        let first = cache.store_at(Arc::from("tok-1"), now + Duration::from_secs(60));
        assert_eq!(first.as_ref(), "tok-1");

        // Live hit shares the same Arc<str> allocation.
        let hit = cache.read_at(now + Duration::from_secs(59)).expect("hit");
        assert!(Arc::ptr_eq(&first, &hit));

        // At/past expires_at is treated as expired.
        assert!(cache.read_at(now + Duration::from_secs(60)).is_none());

        // An older expiry must not overwrite a fresher cached token.
        let kept = cache.store_at(Arc::from("tok-old"), now + Duration::from_secs(30));
        assert_eq!(kept.as_ref(), "tok-1");

        // A strictly fresher expiry replaces the old token.
        let newer = cache.store_at(Arc::from("tok-2"), now + Duration::from_secs(120));
        assert_eq!(newer.as_ref(), "tok-2");
    }

    #[test]
    fn invalidate_if_eq_only_clears_matching_token() {
        let cache: ExpiringToken<String> = ExpiringToken::new();
        let now = Instant::now();
        cache.store_at("tok-1".into(), now + Duration::from_secs(60));

        cache.invalidate_if_eq("tok-other");
        assert_eq!(cache.read_at(now).as_deref(), Some("tok-1"));

        cache.invalidate_if_eq("tok-1");
        assert!(cache.read_at(now).is_none());

        cache.store_at("tok-2".into(), now + Duration::from_secs(60));
        cache.clear();
        assert!(cache.read_at(now).is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn concurrent_callers_share_single_flight_refresh() {
        let cache = Arc::new(ExpiringToken::<String>::new());
        let calls = Arc::new(AtomicUsize::new(0));
        let barrier = Arc::new(tokio::sync::Barrier::new(4));

        let mut handles = Vec::new();
        for _ in 0..4 {
            let cache = Arc::clone(&cache);
            let calls = Arc::clone(&calls);
            let barrier = Arc::clone(&barrier);
            handles.push(tokio::spawn(async move {
                barrier.wait().await;
                cache
                    .get_or_refresh(|| async {
                        calls.fetch_add(1, Ordering::SeqCst);
                        tokio::time::sleep(Duration::from_secs(1)).await;
                        Ok::<_, ()>(("fresh-token".to_string(), Duration::from_secs(60)))
                    })
                    .await
                    .unwrap()
            }));
        }

        for h in handles {
            assert_eq!(h.await.unwrap(), "fresh-token");
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn failed_refresh_does_not_poison_subsequent_attempts() {
        let cache: ExpiringToken<String> = ExpiringToken::new();
        let err = cache
            .get_or_refresh(|| async { Err::<(String, Duration), _>("boom") })
            .await;
        assert_eq!(err, Err("boom"));

        let ok = cache
            .get_or_refresh(|| async {
                Ok::<_, &str>(("recovered".into(), Duration::from_secs(60)))
            })
            .await
            .unwrap();
        assert_eq!(ok, "recovered");
    }

    #[tokio::test]
    async fn opt_refresh_returns_none_without_caching_none() {
        let cache: ExpiringToken<Arc<str>> = ExpiringToken::new();
        assert!(cache.get_or_refresh_opt(|| async { None }).await.is_none());
        let tok = cache
            .get_or_refresh_opt(|| async { Some((Arc::from("ok"), Duration::from_secs(60))) })
            .await
            .unwrap();
        assert_eq!(tok.as_ref(), "ok");
    }
}
