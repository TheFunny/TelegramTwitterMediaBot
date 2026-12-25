//! Per-user keystroke debounce state for inline queries.
//!
//! Telegram fires an inline query on every keystroke, and prefixes of a pasted
//! URL already match site patterns. Only a query that stays stable for
//! [`INLINE_DEBOUNCE`] triggers a fetch; a newer keystroke, cache hit, or idle
//! prune immediately aborts any superseded sleep task.

use std::collections::HashMap;
use std::time::{Duration, Instant};

/// Debounce window for inline queries.
pub(super) const INLINE_DEBOUNCE: Duration = Duration::from_millis(800);

/// Cache window Telegram holds non-empty inline results for.
pub(super) const INLINE_CACHE_SECS: u32 = 300;

/// How long a debounce entry is worth keeping (matches Telegram's inline cache
/// window). Past it a repeat is sent to the bot again and must be answered fresh.
pub(super) const INLINE_STATE_TTL: Duration = Duration::from_secs(INLINE_CACHE_SECS as u64);

struct InlineDebounceState {
    query: String,
    generation: u64,
    in_flight: bool,
    answered: bool,
    last_seen: Instant,
    pending_task: Option<tokio::task::AbortHandle>,
}

impl Drop for InlineDebounceState {
    fn drop(&mut self) {
        if let Some(handle) = self.pending_task.take() {
            handle.abort();
        }
    }
}

#[derive(Default)]
pub(super) struct DebounceStates {
    entries: HashMap<u64, InlineDebounceState>,
    generation: u64,
}

impl DebounceStates {
    /// Records `query` as the user's newest query. Returns false when it is a
    /// live repeat whose non-empty answer already went out (Telegram's inline
    /// cache serves it; re-fetching would only hit the source site again).
    pub(super) fn note(&mut self, user_id: u64, query: &str) -> (bool, u64) {
        self.note_at(user_id, query, Instant::now())
    }

    pub(super) fn note_at(&mut self, user_id: u64, query: &str, now: Instant) -> (bool, u64) {
        if let Some(prev) = self.entries.get(&user_id)
            && prev.query == query
            && prev.answered
            && now.saturating_duration_since(prev.last_seen) < INLINE_STATE_TTL
        {
            return (false, prev.generation);
        }
        self.generation = self.generation.wrapping_add(1);
        let generation = self.generation;
        self.entries.insert(
            user_id,
            InlineDebounceState {
                query: query.to_string(),
                generation,
                in_flight: false,
                answered: false,
                last_seen: now,
                pending_task: None,
            },
        );
        (true, generation)
    }

    /// Associates a spawned debounce sleep task with `(user_id, generation)` so
    /// a newer keystroke, cache hit, or idle prune aborts it immediately. If
    /// the entry was already replaced or cancelled, aborts the handle right away.
    pub(super) fn attach_handle(
        &mut self,
        user_id: u64,
        generation: u64,
        handle: tokio::task::AbortHandle,
    ) {
        let Some(state) = self.entries.get_mut(&user_id) else {
            handle.abort();
            return;
        };
        if state.generation != generation {
            handle.abort();
            return;
        }
        if !state.answered
            && !state.in_flight
            && let Some(prev) = state.pending_task.replace(handle)
        {
            prev.abort();
        }
    }

    /// Cancels any pending or remembered debounce state for `user_id` so an
    /// earlier prefix's sleep task cannot claim and overwrite a direct hit.
    pub(super) fn cancel(&mut self, user_id: u64) {
        self.generation = self.generation.wrapping_add(1);
        self.entries.remove(&user_id);
    }

    /// Drops entries no query has touched for `idle_for`.
    pub(super) fn prune_idle_at(&mut self, now: Instant, idle_for: Duration) -> usize {
        let before = self.entries.len();
        self.entries
            .retain(|_, state| now.saturating_duration_since(state.last_seen) < idle_for);
        before - self.entries.len()
    }

    pub(super) fn claim(&mut self, user_id: u64, query: &str, generation: u64) -> bool {
        let Some(state) = self.entries.get_mut(&user_id) else {
            return false;
        };
        if state.query != query
            || state.generation != generation
            || state.in_flight
            || state.answered
        {
            return false;
        }
        state.in_flight = true;
        state.pending_task = None;
        state.last_seen = Instant::now();
        true
    }

    pub(super) fn mark_answered(&mut self, user_id: u64, query: &str, generation: u64) {
        if let Some(state) = self.entries.get_mut(&user_id)
            && state.query == query
            && state.generation == generation
        {
            state.in_flight = false;
            state.answered = true;
            state.last_seen = Instant::now();
        }
    }

    pub(super) fn release(&mut self, user_id: u64, query: &str, generation: u64) {
        if let Some(state) = self.entries.get_mut(&user_id)
            && state.query == query
            && state.generation == generation
        {
            state.in_flight = false;
            state.answered = false;
            state.last_seen = Instant::now();
        }
    }
}

/// Thread-safe per-user inline-query debounce store injected via [`crate::ctx::AppContext`].
#[derive(Default)]
pub struct InlineDebounce {
    states: parking_lot::Mutex<DebounceStates>,
}

impl InlineDebounce {
    pub fn new() -> Self {
        Self::default()
    }

    pub(super) fn note(&self, user_id: u64, query: &str) -> (bool, u64) {
        self.states.lock().note(user_id, query)
    }

    pub(super) fn attach_handle(
        &self,
        user_id: u64,
        generation: u64,
        handle: tokio::task::AbortHandle,
    ) {
        self.states
            .lock()
            .attach_handle(user_id, generation, handle);
    }

    pub(super) fn cancel(&self, user_id: u64) {
        self.states.lock().cancel(user_id);
    }

    pub(super) fn claim(&self, user_id: u64, query: &str, generation: u64) -> bool {
        self.states.lock().claim(user_id, query, generation)
    }

    pub(super) fn mark_answered(&self, user_id: u64, query: &str, generation: u64) {
        self.states
            .lock()
            .mark_answered(user_id, query, generation);
    }

    pub(super) fn release(&self, user_id: u64, query: &str, generation: u64) {
        self.states.lock().release(user_id, query, generation);
    }

    /// Drops debounce entries idle for [`INLINE_STATE_TTL`]; the 300 s sweep
    /// calls this next to the rate limiter's prune. Returns how many were
    /// dropped.
    pub fn prune_idle(&self) -> usize {
        self.states
            .lock()
            .prune_idle_at(Instant::now(), INLINE_STATE_TTL)
    }

    pub fn state_count(&self) -> usize {
        self.states.lock().entries.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const URL_A: &str = "https://x.com/a/status/1";
    const URL_B: &str = "https://x.com/b/status/2";

    #[test]
    fn debounce_state_is_per_user() {
        let mut states = DebounceStates::default();
        assert!(states.note(1, URL_A).0);
        assert!(states.note(2, URL_B).0);
        let (_, generation_a) = states.note(1, URL_A);
        let (_, generation_b) = states.note(2, URL_B);
        assert!(states.claim(1, URL_A, generation_a));
        assert!(states.claim(2, URL_B, generation_b));
    }

    #[test]
    fn answered_query_is_suppressed_per_user_only() {
        let mut states = DebounceStates::default();
        assert!(states.note(1, URL_A).0);
        let (_, generation) = states.note(1, URL_A);
        assert!(states.claim(1, URL_A, generation));
        assert!(
            !states.claim(1, URL_A, generation),
            "same in-flight generation must not claim twice"
        );
        assert!(
            states.note(1, URL_A).0,
            "an in-flight query has not sent a cached answer yet and must not suppress a repeat"
        );
        let (_, generation) = states.note(1, URL_A);
        assert!(states.claim(1, URL_A, generation));
        states.mark_answered(1, URL_A, generation);
        assert!(!states.note(1, URL_A).0);
        assert!(states.note(2, URL_A).0);
        let (_, generation) = states.note(2, URL_A);
        assert!(states.claim(2, URL_A, generation));
        states.mark_answered(2, URL_A, generation);
    }

    #[test]
    fn idle_states_are_pruned_and_live_ones_kept() {
        let mut states = DebounceStates::default();
        let first = Instant::now();
        assert!(states.note_at(1, URL_A, first).0);
        assert!(states.note_at(2, URL_B, first + Duration::from_secs(1)).0);

        assert_eq!(
            states.prune_idle_at(first + INLINE_STATE_TTL, INLINE_STATE_TTL),
            1
        );
        assert!(!states.entries.contains_key(&1));
        assert!(states.entries.contains_key(&2));
        assert!(states.note_at(1, URL_A, first + INLINE_STATE_TTL).0);
    }

    #[test]
    fn stale_same_query_generation_cannot_claim_after_a_b_a() {
        let mut states = DebounceStates::default();
        assert!(states.note(1, URL_A).0);
        assert!(states.note(1, URL_B).0);
        let (_, stale_generation) = states.note(1, URL_A);
        let (_, current_generation) = states.note(1, URL_A);
        assert_ne!(stale_generation, current_generation);
        assert!(!states.claim(1, URL_A, stale_generation));
        assert!(states.claim(1, URL_A, current_generation));
    }

    #[test]
    fn newer_query_supersedes_and_failed_answer_is_released() {
        let mut states = DebounceStates::default();
        assert!(states.note(1, URL_A).0);
        let (_, generation_a) = states.note(1, URL_B);
        assert!(!states.claim(1, URL_A, generation_a));
        let (_, generation_b) = states.note(1, URL_B);
        assert!(states.claim(1, URL_B, generation_b));
        states.release(1, URL_B, generation_b);
        assert!(states.claim(1, URL_B, generation_b));
    }

    #[test]
    fn debounce_expires_in_note_and_cancel_invalidates_pending_generation() {
        let mut states = DebounceStates::default();
        let (should_answer, generation) = states.note(1, URL_A);
        assert!(should_answer);
        assert!(states.claim(1, URL_A, generation));
        states.mark_answered(1, URL_A, generation);
        let claimed_at = states.entries[&1].last_seen;

        assert!(
            !states
                .note_at(1, URL_A, claimed_at + Duration::from_secs(10))
                .0
        );
        assert!(states.note_at(1, URL_A, claimed_at + INLINE_STATE_TTL).0);

        let (should_answer, pending_gen) = states.note(1, URL_B);
        assert!(should_answer);
        states.cancel(1);
        assert!(!states.claim(1, URL_B, pending_gen));
    }

    #[tokio::test]
    async fn superseded_and_cancelled_debounce_tasks_are_aborted_immediately() {
        let mut states = DebounceStates::default();

        let (_, gen_a) = states.note(1, URL_A);
        let task_a = tokio::spawn(std::future::pending::<()>());
        states.attach_handle(1, gen_a, task_a.abort_handle());

        let (_, gen_b) = states.note(1, URL_B);
        assert!(
            task_a.await.unwrap_err().is_cancelled(),
            "replacing a pending entry must abort the old sleep task"
        );

        let stale_task = tokio::spawn(std::future::pending::<()>());
        states.attach_handle(1, gen_a, stale_task.abort_handle());
        assert!(
            stale_task.await.unwrap_err().is_cancelled(),
            "stale handle arriving after supersession must be aborted"
        );

        let task_b = tokio::spawn(std::future::pending::<()>());
        states.attach_handle(1, gen_b, task_b.abort_handle());
        states.cancel(1);
        assert!(
            task_b.await.unwrap_err().is_cancelled(),
            "cancel must abort the pending sleep task"
        );

        let (_, gen_c) = states.note(1, URL_A);
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let claimed_task = tokio::spawn(async move {
            let _ = rx.await;
        });
        states.attach_handle(1, gen_c, claimed_task.abort_handle());
        assert!(states.claim(1, URL_A, gen_c));
        let _ = states.note(1, URL_B);
        tx.send(()).unwrap();
        claimed_task
            .await
            .expect("a claimed in-flight answer must not be aborted by a newer keystroke");
    }
}
