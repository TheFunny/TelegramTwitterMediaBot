//! Single-flight coalescing for concurrent upstream post fetches.
//!
//! Keyed by the normalized cache key so two chats posting the same link at the
//! same moment (or a batch forward and a startup repair) share one upstream
//! fetch / ffmpeg encode instead of running duplicates. Entries are dropped the
//! moment the fetch settles: this deduplicates concurrent in-flight work only
//! and never caches past results or errors.

use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;

/// A fetched post (or the error that stopped it), shared as-is: the error side
/// is not `Clone`, so callers read it through the `Arc`.
pub(super) type FetchOutcome = Result<Option<x_media::site::Fetched>, x_media::site::FetchError>;

/// Single-flight coordinator for concurrent upstream post fetches, injected via
/// [`crate::ctx::AppContext`].
#[derive(Default)]
pub struct SingleFlight {
    in_flight: parking_lot::Mutex<HashMap<String, SharedFetch<FetchOutcome>>>,
}

impl SingleFlight {
    pub fn new() -> Self {
        Self::default()
    }

    /// Runs `x_media::site::fetch(url)` coalesced with any concurrent in-flight
    /// fetch for the same normalized `cache_key` (used by the URL pipeline,
    /// `/debug`, and startup repair).
    pub(super) async fn fetch(&self, url: &str, cache_key: Option<&str>) -> Arc<FetchOutcome> {
        match cache_key {
            Some(key) => shared_fetch(&self.in_flight, key, || x_media::site::fetch(url)).await,
            // A URL no site claims (reached via `/test` or `/debug`): nothing to
            // key the sharing on, and the dispatcher answers without a request.
            None => Arc::new(x_media::site::fetch(url).await),
        }
    }
}

/// The channel a sharer publishes its result on, and waiters subscribe to.
type SharedFetch<T> = tokio::sync::broadcast::Sender<Arc<T>>;

/// The sharing core, over the caller's own map so the sharing rules can be
/// tested without a network fetch.
///
/// A caller that finds a live entry subscribes *inside* the map lock and waits;
/// the caller that created the entry runs `fetch`, removes the map entry before
/// publishing so no late caller can subscribe to a post-send channel, and then
/// broadcasts the result. A drop guard clears the map entry on cancel/panic
/// before the sender drops, and surviving waiters loop back to elect one single
/// replacement leader (no thundering herd).
async fn shared_fetch<T, F, Fut>(
    map: &parking_lot::Mutex<HashMap<String, SharedFetch<T>>>,
    key: &str,
    fetch: F,
) -> Arc<T>
where
    T: Send + Sync + 'static,
    F: FnOnce() -> Fut,
    Fut: Future<Output = T>,
{
    enum Role<T> {
        Leader(tokio::sync::broadcast::Sender<Arc<T>>),
        Waiter(tokio::sync::broadcast::Receiver<Arc<T>>),
    }

    loop {
        let role = {
            let mut map = map.lock();
            match map.get(key) {
                Some(sender) => Role::Waiter(sender.subscribe()),
                None => {
                    let (sender, _) = tokio::sync::broadcast::channel(1);
                    map.insert(key.to_string(), sender.clone());
                    Role::Leader(sender)
                }
            }
        };
        match role {
            Role::Waiter(mut receiver) => {
                if let Ok(shared) = receiver.recv().await {
                    return shared;
                }
                // The leader exited without publishing (cancelled or panicked).
                // Loop back so the surviving waiters elect a single new leader
                // instead of every waiter running `fetch` concurrently.
            }
            Role::Leader(sender) => {
                // Declared *after* `sender` so on cancellation/unwind `guard`
                // drops first, removing `key` from `map` before `sender` drops
                // and wakes waiters — ensuring waiters see an empty slot.
                let guard = InFlightFetch { map, key };
                let outcome = Arc::new(fetch().await);
                // Remove from `map` *before* `sender.send`: every waiter that
                // saw this entry already subscribed inside `map.lock()`, so it
                // is guaranteed to receive `outcome`; any caller arriving after
                // sees an empty slot instead of a post-send channel.
                drop(guard);
                let _ = sender.send(Arc::clone(&outcome));
                return outcome;
            }
        }
    }
}

/// Drops the in-flight entry it was created for, however the fetch ends.
struct InFlightFetch<'a, T> {
    map: &'a parking_lot::Mutex<HashMap<String, SharedFetch<T>>>,
    key: &'a str,
}

impl<T> Drop for InFlightFetch<'_, T> {
    fn drop(&mut self) {
        self.map.lock().remove(self.key);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    #[tokio::test(start_paused = true)]
    async fn concurrent_callers_share_one_fetch() {
        let map = parking_lot::Mutex::new(HashMap::new());
        let calls = AtomicUsize::new(0);
        let fetch = || async {
            calls.fetch_add(1, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(50)).await;
            7u32
        };

        let (first, second) = tokio::join!(
            shared_fetch(&map, "twitter:1", fetch),
            shared_fetch(&map, "twitter:1", fetch)
        );

        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(*first, 7);
        assert!(Arc::ptr_eq(&first, &second), "one shared result");
        assert!(
            map.lock().is_empty(),
            "the entry must not outlive the fetch"
        );
    }

    #[tokio::test]
    async fn a_later_call_fetches_again() {
        let map = parking_lot::Mutex::new(HashMap::new());
        let calls = AtomicUsize::new(0);
        let counting = |value: u32| {
            let calls = &calls;
            async move {
                calls.fetch_add(1, Ordering::SeqCst);
                value
            }
        };

        let first = shared_fetch(&map, "twitter:1", || counting(1)).await;
        let second = shared_fetch(&map, "twitter:1", || counting(2)).await;

        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!((*first, *second), (1, 2));
        assert!(!Arc::ptr_eq(&first, &second));
    }

    #[tokio::test(start_paused = true)]
    async fn a_cancelled_fetch_does_not_strand_waiters() {
        let map = parking_lot::Mutex::new(HashMap::new());
        let calls = AtomicUsize::new(0);

        let slow = shared_fetch(&map, "twitter:1", || async {
            calls.fetch_add(1, Ordering::SeqCst);
            std::future::pending::<()>().await;
            0u32
        });
        assert!(
            tokio::time::timeout(Duration::from_millis(50), slow)
                .await
                .is_err(),
            "the sharer must still be waiting when it is cancelled"
        );

        let value = shared_fetch(&map, "twitter:1", || async {
            calls.fetch_add(1, Ordering::SeqCst);
            5u32
        })
        .await;
        assert_eq!(*value, 5);
        assert!(map.lock().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn cancelled_leader_elects_single_replacement_without_thundering_herd() {
        let map: Arc<parking_lot::Mutex<HashMap<String, SharedFetch<u32>>>> =
            Arc::new(parking_lot::Mutex::new(HashMap::new()));
        let calls = Arc::new(AtomicUsize::new(0));
        let leader_started = Arc::new(tokio::sync::Notify::new());

        let leader = {
            let map = Arc::clone(&map);
            let calls = Arc::clone(&calls);
            let leader_started = Arc::clone(&leader_started);
            tokio::spawn(async move {
                shared_fetch(&map, "twitter:1", || async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    leader_started.notify_one();
                    std::future::pending::<()>().await;
                    0u32
                })
                .await
            })
        };
        leader_started.notified().await;

        let mut waiters = Vec::new();
        for _ in 0..3 {
            let map = Arc::clone(&map);
            let calls = Arc::clone(&calls);
            waiters.push(tokio::spawn(async move {
                shared_fetch(&map, "twitter:1", || async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(40)).await;
                    42u32
                })
                .await
            }));
        }

        loop {
            let count = map
                .lock()
                .get("twitter:1")
                .map(|sender| sender.receiver_count())
                .unwrap_or(0);
            if count == 3 {
                break;
            }
            tokio::task::yield_now().await;
        }

        leader.abort();
        let _ = leader.await;

        let mut results = Vec::new();
        for waiter in waiters {
            results.push(waiter.await.unwrap());
        }
        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "1 cancelled leader + 1 newly elected leader (not 1 + 3)"
        );
        assert!(results.iter().all(|v| **v == 42));
        assert!(Arc::ptr_eq(&results[0], &results[1]));
        assert!(Arc::ptr_eq(&results[0], &results[2]));
        assert!(map.lock().is_empty());
    }
}
