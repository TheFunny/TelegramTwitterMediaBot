//! Per-chat token-bucket rate limiting.
//!
//! Telegram throttles bots on two budgets: one per chat (roughly 20
//! messages/min for channels/groups) and a bot-wide one (~30 messages per
//! second). Both are smoothed here *before* the burst reaches the API — the
//! per-chat bucket charges one token per message, and [`acquire_global`]
//! charges the same spend against the bot-wide budget, which no per-chat
//! bucket can see (a forward fanned out over many chats spends one token in
//! each and nothing anywhere). The queue retry stays as the safety net for
//! whatever neither bucket models.

use parking_lot::Mutex;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

/// Burst capacity: how many messages may be sent at once without waiting.
const CAPACITY: f64 = 20.0;
/// Sustained refill: ~20 messages per minute.
const REFILL_PER_SEC: f64 = 20.0 / 60.0;

/// The bot-wide budget: Telegram allows roughly 30 messages per second for a
/// bot in total, independently of the per-chat limits. Set to the documented
/// ceiling, so it only ever binds on a cross-chat burst.
const GLOBAL_CAPACITY: f64 = 30.0;
const GLOBAL_REFILL_PER_SEC: f64 = 30.0;

/// Per-user fetch budget: prevents a single user from starving `FETCH_SLOTS`
/// with rapid bursts of uncached links, `/test`, `/debug`, or inline fetches.
const USER_FETCH_CAPACITY: f64 = 10.0;
const USER_FETCH_REFILL_PER_SEC: f64 = 10.0 / 60.0;

struct State {
    /// Current token balance; may go negative (debt from an acquire larger
    /// than the capacity, repaid by subsequent refills).
    tokens: f64,
    last_refill: tokio::time::Instant,
}

/// A token bucket: at most `CAPACITY` tokens accumulate, refilled at
/// `REFILL_PER_SEC`. [`TokenBucket::acquire`] consumes `n` tokens, waiting
/// for the deficit (a single acquire may exceed the capacity and goes into
/// debt, which the refill repays).
pub struct TokenBucket {
    capacity: f64,
    refill_per_sec: f64,
    state: Mutex<State>,
}

impl TokenBucket {
    fn new(capacity: f64, refill_per_sec: f64) -> Self {
        TokenBucket {
            capacity,
            refill_per_sec,
            state: Mutex::new(State {
                tokens: capacity,
                last_refill: tokio::time::Instant::now(),
            }),
        }
    }

    /// Applies the elapsed refill to `state`. Shared by [`Self::acquire`] and
    /// the idle check so the two cannot drift apart.
    fn refill(&self, state: &mut State) {
        let now = tokio::time::Instant::now();
        let elapsed = now
            .saturating_duration_since(state.last_refill)
            .as_secs_f64();
        // Refill up to the capacity; a debt (negative balance) is repaid
        // before any surplus accumulates.
        state.tokens = (state.tokens + elapsed * self.refill_per_sec).min(self.capacity);
        state.last_refill = now;
    }

    /// Waits until `n` tokens are available, consuming them. The wait is
    /// bounded: the deficit is committed as debt and repaid over time, so a
    /// large acquire returns once its share of the refill budget has passed.
    pub async fn acquire(&self, n: f64) {
        // The parking_lot guard is confined to this block: only the plain
        // `wait` duration crosses the await (a guard across an await point
        // would make the future !Send).
        let wait = {
            let mut state = self.state.lock();
            self.refill(&mut state);
            if state.tokens >= n {
                state.tokens -= n;
                return;
            }
            // Commit the whole consumption now; the caller proceeds once the
            // deficit's worth of refill time has passed.
            let debt = n - state.tokens;
            state.tokens = -debt;
            debt / self.refill_per_sec
        };
        tokio::time::sleep(Duration::from_secs_f64(wait)).await;
    }

    /// Non-blocking check-and-consume: consumes `n` tokens and returns `None`
    /// when available; otherwise leaves the balance untouched and returns how
    /// long until `n` tokens are refilled.
    pub fn try_acquire(&self, n: f64) -> Option<Duration> {
        let mut state = self.state.lock();
        self.refill(&mut state);
        if state.tokens >= n {
            state.tokens -= n;
            None
        } else {
            Some(Duration::from_secs_f64(
                (n - state.tokens) / self.refill_per_sec,
            ))
        }
    }

    /// Current balance, refilled to now.
    fn balance(&self) -> f64 {
        let mut state = self.state.lock();
        self.refill(&mut state);
        state.tokens
    }

    /// Current balance, for the tests that assert a call site charged the
    /// bucket (a charge is otherwise only observable as a delay).
    #[cfg(test)]
    pub(crate) fn tokens(&self) -> f64 {
        self.balance()
    }

    /// True when the bucket has refilled to capacity: no debt outstanding, so
    /// the chat has not sent anything recently.
    fn is_idle(&self) -> bool {
        self.balance() >= self.capacity
    }
}

/// Process (or test-scoped) rate-limiter collection: per-chat Telegram send
/// buckets, the bot-wide Telegram send bucket, and per-user uncached fetch
/// buckets.
pub struct RateLimiters {
    chat: Mutex<HashMap<i64, Arc<TokenBucket>>>,
    global: TokenBucket,
    user_fetch: Mutex<HashMap<i64, Arc<TokenBucket>>>,
}

impl Default for RateLimiters {
    fn default() -> Self {
        Self::new()
    }
}

impl RateLimiters {
    pub fn new() -> Self {
        RateLimiters {
            chat: Mutex::new(HashMap::new()),
            global: TokenBucket::new(GLOBAL_CAPACITY, GLOBAL_REFILL_PER_SEC),
            user_fetch: Mutex::new(HashMap::new()),
        }
    }

    /// Returns the shared limiter for a chat, creating it on first use.
    pub fn limiter_for(&self, chat_id: i64) -> Arc<TokenBucket> {
        self.chat
            .lock()
            .entry(chat_id)
            .or_insert_with(|| Arc::new(TokenBucket::new(CAPACITY, REFILL_PER_SEC)))
            .clone()
    }

    /// Waits for `n` messages' worth of the bot-wide budget.
    pub async fn acquire_global(&self, n: f64) {
        self.global.acquire(n).await;
    }

    /// Waits for `n` messages' worth of both the per-chat bucket and the
    /// bot-wide budget.
    pub async fn acquire_chat_and_global(&self, chat_id: i64, n: f64) {
        self.limiter_for(chat_id).acquire(n).await;
        self.acquire_global(n).await;
    }

    /// Checks and consumes one fetch permit for `user_id`. Returns `None` when
    /// allowed, or `Some(wait)` when the user has exhausted their fetch burst.
    pub fn try_acquire_user_fetch(&self, user_id: i64) -> Option<Duration> {
        let bucket = self
            .user_fetch
            .lock()
            .entry(user_id)
            .or_insert_with(|| {
                Arc::new(TokenBucket::new(
                    USER_FETCH_CAPACITY,
                    USER_FETCH_REFILL_PER_SEC,
                ))
            })
            .clone();
        bucket.try_acquire(1.0)
    }

    /// Drops limiters that are idle (refilled to capacity, so the chat/user has
    /// not sent recently) and are not still held by an in-flight sender.
    /// Returns how many were dropped.
    pub fn prune_idle(&self) -> usize {
        prune_map(&self.chat) + prune_map(&self.user_fetch)
    }

    /// Active `(per_chat, per_user_fetch)` rate-limit bucket counts.
    pub fn bucket_counts(&self) -> (usize, usize) {
        (self.chat.lock().len(), self.user_fetch.lock().len())
    }
}

fn prune_map(map: &Mutex<HashMap<i64, Arc<TokenBucket>>>) -> usize {
    let mut limiters = map.lock();
    let before = limiters.len();
    // Lock order map → bucket, the only order taken anywhere.
    limiters.retain(|_, bucket| Arc::strong_count(bucket) > 1 || !bucket.is_idle());
    before - limiters.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limiter_for_reuses_the_per_chat_bucket() {
        let limiters = RateLimiters::new();
        let a = limiters.limiter_for(1);
        let b = limiters.limiter_for(1);
        let c = limiters.limiter_for(2);
        assert!(Arc::ptr_eq(&a, &b), "same chat → same bucket");
        assert!(!Arc::ptr_eq(&a, &c), "different chat → different bucket");
    }

    #[tokio::test(start_paused = true)]
    async fn burst_is_consumed_instantly_then_refill_waits() {
        let bucket = TokenBucket::new(3.0, 1.0);
        // A burst within capacity passes without waiting.
        bucket.acquire(3.0).await;
        // The bucket is empty now; one token needs 1s of refill.
        let start = tokio::time::Instant::now();
        bucket.acquire(1.0).await;
        assert!(
            start.elapsed() >= Duration::from_secs(1),
            "elapsed {:?}",
            start.elapsed()
        );
    }

    #[tokio::test(start_paused = true)]
    async fn acquire_larger_than_capacity_waits_for_the_deficit() {
        let bucket = TokenBucket::new(2.0, 1.0);
        // 5 tokens with a capacity of 2: the 3-token deficit takes 3s.
        let start = tokio::time::Instant::now();
        bucket.acquire(5.0).await;
        assert!(
            start.elapsed() >= Duration::from_secs(3),
            "elapsed {:?}",
            start.elapsed()
        );
    }

    #[tokio::test(start_paused = true)]
    async fn the_global_budget_is_paced_and_shared() {
        let limiters = RateLimiters::new();
        limiters.acquire_global(GLOBAL_CAPACITY).await;
        let start = tokio::time::Instant::now();
        limiters.acquire_global(2.0).await;
        assert!(
            start.elapsed() >= Duration::from_secs_f64(1.0 / GLOBAL_REFILL_PER_SEC),
            "a fanned-out burst must be paced: elapsed {:?}",
            start.elapsed()
        );
    }

    #[tokio::test(start_paused = true)]
    async fn prune_idle_drops_full_unheld_buckets_only() {
        let limiters = RateLimiters::new();
        // Held by this task: kept even at full capacity, a sender has it.
        let held = limiters.limiter_for(9_001);
        assert!(held.is_idle(), "a fresh bucket is full");
        // Only the map holds this one and it is full → dropped.
        limiters.limiter_for(9_002);
        // Mid-debt (an acquire larger than the capacity): kept.
        {
            let bucket = Arc::new(TokenBucket::new(CAPACITY, REFILL_PER_SEC));
            bucket.state.lock().tokens = -1.0;
            limiters.chat.lock().insert(9_003, bucket);
        }

        assert_eq!(limiters.prune_idle(), 1);

        let map = limiters.chat.lock();
        assert!(map.contains_key(&9_001), "held bucket pruned");
        assert!(!map.contains_key(&9_002), "idle unheld bucket kept");
        assert!(map.contains_key(&9_003), "indebted bucket pruned");
    }

    #[tokio::test(start_paused = true)]
    async fn try_acquire_throttles_without_debt_and_recovers_after_refill() {
        let bucket = TokenBucket::new(2.0, 1.0);
        assert!(bucket.try_acquire(1.0).is_none());
        assert!(bucket.try_acquire(1.0).is_none());
        let wait = bucket.try_acquire(1.0).expect("burst exhausted");
        assert!(wait >= Duration::from_millis(999), "wait={wait:?}");
        // Must stay non-negative (does not borrow into debt).
        assert!(bucket.tokens() >= 0.0);

        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(bucket.try_acquire(1.0).is_none());

        // Per-user helper enforces burst and is pruned once refilled & idle.
        let limiters = RateLimiters::new();
        for _ in 0..10 {
            assert!(limiters.try_acquire_user_fetch(99_001).is_none());
        }
        assert!(limiters.try_acquire_user_fetch(99_001).is_some());
        tokio::time::sleep(Duration::from_secs(60)).await;
        assert_eq!(limiters.prune_idle(), 1);
        assert!(!limiters.user_fetch.lock().contains_key(&99_001));
    }

    #[tokio::test(start_paused = true)]
    async fn acquire_chat_and_global_tracks_bucket_counts() {
        let limiters = RateLimiters::new();
        assert_eq!(limiters.bucket_counts(), (0, 0));
        limiters.acquire_chat_and_global(42, 1.0).await;
        assert!(limiters.try_acquire_user_fetch(7).is_none());
        assert_eq!(limiters.bucket_counts(), (1, 1));
    }
}
