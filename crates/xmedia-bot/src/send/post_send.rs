//! Everything around a send: the link-cache write that follows one, the
//! keep-alive registry for locally produced media, task settlement, the
//! post-send actions (edit prompt / channel forward) and the queue entry
//! points.

use super::{SendError, Task, forward_messages, send_animation, send_media_sequence};
use crate::ctx::AppContext;
use crate::db::{now_f64, unix_now};
use crate::handlers::log_key;
use crate::i18n::{Locale, resolve_background_locale};
use crate::link_cache::{CachedMedia, CachedMediaKind};
use crate::media_sender::MediaSender;
use crate::queue::QueueError;
use crate::state::EditMessage;
use std::collections::HashMap;
use std::sync::Arc;
use teloxide::types::{
    ChatId, InlineKeyboardButton, InlineKeyboardButtonKind, InlineKeyboardMarkup, Message,
    MessageId,
};

/// Persists a successful send under the post's cache key. Skips a send that was
/// served from the cache — its entry already holds the file ids the next repeat
/// wants — *unless* the entry was degraded (no file ids left, see
/// `invalidate_cache`): then the ids this send just produced are written back,
/// which is what returns a degraded entry to the fast path instead of leaving
/// it to re-upload the media on every repeat.
pub(super) async fn cache_sent_task(ctx: &AppContext<'_>, task: &Task, media: Vec<CachedMedia>) {
    let Some(cache_data) = task.cache_data() else {
        return;
    };
    if cache_data.has_file_ids() || media.is_empty() {
        return;
    }
    let mut post = cache_data.clone();
    post.media = media;
    if let Some(key) = x_media::site::cache_key(&post.url) {
        ctx.link_cache.put_post(&key, &post).await;
        log::debug!("cached send for [key={key}]");
    }
}

/// Persists a lone animation send under the post's cache key.
pub(super) async fn cache_animation_send(
    ctx: &AppContext<'_>,
    task: &Task,
    message: &Message,
    source_url: &str,
) {
    if let Some(file_id) = message.animation().map(|a| a.file.id.to_string()) {
        cache_sent_task(
            ctx,
            task,
            vec![CachedMedia::new(
                CachedMediaKind::Animation,
                file_id,
                super::replayable_cache_url(source_url),
            )],
        )
        .await;
    }
}

/// How a task ended. The two states differ only in whether a link-cache entry
/// may still be holding the (now unusable) media.
pub(crate) enum Settled {
    Sent,
    Failed,
}

/// Every path that ends a task's life — sent, permanently failed, or
/// dead-lettered after the last retry — funnels through here, so the cleanup a
/// settled task owes cannot be forgotten by a new path: release the keep-alive
/// temp media (retryable tasks keep it, they will be resent) and deal with the
/// link-cache entry a failed send's stale file ids would keep poisoning
/// (degraded to its source URLs, dropped once those fail too).
pub(crate) async fn settle_task(ctx: &AppContext<'_>, task: &Task, outcome: Settled) {
    if matches!(outcome, Settled::Failed) {
        invalidate_cache(ctx, task).await;
    }
    ctx.keep_alive.release(task).await;
}

/// A cached Telegram file id failed permanently (stale/expired). The media
/// itself is usually fine, so the entry is *degraded* rather than dropped: its
/// file ids go away and the source URLs stay, and the next request re-sends the
/// post from those — no source request, no ugoira encode, no HLS remux — with
/// the media fetched by Telegram (or by the upload fallback). An entry that is
/// already degraded, or whose older rows carry no URLs, is removed instead: its
/// URLs did not work either, and the next request should fetch the post again
/// and report what the source says.
async fn invalidate_cache(ctx: &AppContext<'_>, task: &Task) {
    if !task.is_cached_send() {
        return;
    }
    let Some(url) = task.source_url() else {
        return;
    };
    let Some(key) = x_media::site::cache_key(url) else {
        return;
    };
    let Some(mut entry) = ctx.link_cache.get(&key, ctx.config.link_cache_ttl).await else {
        return;
    };
    if !entry.is_degradable() {
        log::debug!("removing stale link cache entry for [key={key}]");
        ctx.link_cache.remove(&key).await;
        return;
    }
    log::debug!("degrading stale link cache entry to its source URLs for [key={key}]");
    for media in &mut entry.media {
        media.file_id.clear();
    }
    ctx.link_cache.put_post(&key, &entry).await;
}

/// Registry of locally produced media temp dirs (ugoira MP4, bsky remux MP4,
/// misskey transcode) that must stay alive while their task may be retried by
/// the queue. The fetch pipeline hands references here before dropping
/// `x_media::site::Fetched`, and settlement drops exactly one matching holder
/// via [`KeepAliveRegistry::release`].
#[derive(Default)]
pub struct KeepAliveRegistry {
    dirs: parking_lot::Mutex<Vec<Arc<tempfile::TempDir>>>,
}

impl KeepAliveRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn extend(&self, dirs: impl IntoIterator<Item = Arc<tempfile::TempDir>>) {
        self.dirs.lock().extend(dirs);
    }

    #[cfg(test)]
    pub(crate) fn push(&self, dir: Arc<tempfile::TempDir>) {
        self.dirs.lock().push(dir);
    }

    #[cfg(test)]
    pub(crate) fn count_path(&self, path: &std::path::Path) -> usize {
        self.dirs.lock().iter().filter(|d| d.path() == path).count()
    }

    /// Drops the keep-alive reference this task's pipeline pushed (one entry,
    /// matched by path prefix). Called once a task settles — sent or permanently
    /// failed — so retry-only temp files do not leak; retryable tasks keep theirs.
    /// Exactly one entry goes per call: a shared fetch pushes one per pipeline, so
    /// clearing every holder would delete the directory out from under a
    /// concurrent duplicate's queued retry.
    ///
    /// The removed `Arc<TempDir>` is dropped outside the lock on the blocking
    /// thread pool so a final `remove_dir_all` never blocks either the mutex or
    /// a Tokio worker thread.
    pub(crate) async fn release(&self, task: &Task) {
        let paths = task.local_media_paths();
        if paths.is_empty() {
            return;
        }
        let removed = {
            let mut alive = self.dirs.lock();
            alive
                .iter()
                .position(|dir| paths.iter().any(|p| p.starts_with(dir.path())))
                .map(|index| alive.swap_remove(index))
        };
        if let Some(dir) = removed {
            let _ = tokio::task::spawn_blocking(move || drop(dir)).await;
        }
    }
}

/// The edit-before-forward prompt's text. It names both controls and the TTL,
/// because the buttons alone left users waiting for a forward that never came
/// (nothing is forwarded until Confirm).
pub(super) fn edit_prompt_text(locale: Locale, ttl: std::time::Duration) -> String {
    crate::tr!(
        locale,
        "edit_before_forward.prompt",
        ttl = coarsest_unit(locale, ttl)
    )
}

/// Text the prompt is rewritten to once its record expires. The sweep edits
/// the prompt in place (see `main`): announcing the expiry with a new message
/// would wake the chat up to a full TTL later about a prompt nobody is
/// waiting on.
pub(crate) fn edit_prompt_expired_text(locale: Locale) -> String {
    crate::tr!(locale, "edit_before_forward.expired")
}

/// `24h` / `90m` / `45s` (localized): the coarsest whole unit, so the prompt
/// stays short.
fn coarsest_unit(locale: Locale, ttl: std::time::Duration) -> String {
    let secs = ttl.as_secs();
    if secs >= 3600 {
        crate::tr!(locale, "duration.hours", n = secs / 3600)
    } else if secs >= 60 {
        crate::tr!(locale, "duration.minutes", n = secs / 60)
    } else {
        crate::tr!(locale, "duration.seconds", n = secs)
    }
}

/// Templates per keyboard row. Telegram rejects a keyboard with more than 100
/// buttons *outright*, which would silently drop the whole prompt, so the
/// names are folded and capped rather than listed one per row.
pub(super) const TEMPLATE_BUTTONS_PER_ROW: usize = 3;
/// Hard cap on template buttons; the prompt text names the ones not shown.
pub(super) const MAX_TEMPLATE_BUTTONS: usize = 60;
/// Telegram's callback data payload limit (bytes).
pub(crate) const MAX_CALLBACK_DATA_BYTES: usize = 64;
/// Callback data for the edit-before-forward prompt's Confirm button.
pub(crate) const CALLBACK_FORWARD: &str = "forward";
/// Callback data for the edit-before-forward prompt's Skip button.
pub(crate) const CALLBACK_SKIP: &str = "skip";
/// Callback data prefix for template buttons (`"template|<name>"`).
pub(crate) const CALLBACK_TEMPLATE_PREFIX: &str = "template|";

/// Template buttons ([`TEMPLATE_BUTTONS_PER_ROW`] per row, at most
/// [`MAX_TEMPLATE_BUTTONS`]), then the confirm/skip pair. Sorted by name: the
/// templates live in a `HashMap`, so an unsorted walk would reshuffle the
/// buttons between prompts. A name that cannot fit Telegram's callback-data
/// limit is omitted; legacy/imported state cannot poison the whole prompt.
pub(super) fn build_edit_markup(
    locale: Locale,
    templates: &HashMap<String, String>,
) -> InlineKeyboardMarkup {
    let mut names: Vec<&String> = templates
        .keys()
        .filter(|name| CALLBACK_TEMPLATE_PREFIX.len() + name.len() <= MAX_CALLBACK_DATA_BYTES)
        .collect();
    names.sort();
    let shown = names.len().min(MAX_TEMPLATE_BUTTONS);
    let mut rows = Vec::with_capacity(shown / TEMPLATE_BUTTONS_PER_ROW + 2);
    for chunk in names[..shown].chunks(TEMPLATE_BUTTONS_PER_ROW) {
        rows.push(
            chunk
                .iter()
                .map(|name| {
                    InlineKeyboardButton::callback(
                        name.as_str(),
                        format!("{CALLBACK_TEMPLATE_PREFIX}{name}"),
                    )
                })
                .collect(),
        );
    }
    rows.push(vec![
        InlineKeyboardButton::callback(
            crate::tr!(locale, "edit_before_forward.button_confirm"),
            CALLBACK_FORWARD,
        ),
        InlineKeyboardButton::callback(
            crate::tr!(locale, "edit_before_forward.button_skip"),
            CALLBACK_SKIP,
        ),
    ]);
    InlineKeyboardMarkup::new(rows)
}

/// Notifies a chat about a dead-lettered task (skips when `notify_chat_id` is
/// absent).
pub(crate) async fn notify_failure(
    sender: &dyn MediaSender,
    chat_id: Option<i64>,
    message_id: Option<i64>,
    message: &str,
) {
    let Some(chat_id) = chat_id else { return };
    let reply_to = message_id.map(|id| MessageId(id as i32));
    if let Err(e) = sender
        .send_message(ChatId(chat_id), message.to_string(), reply_to, None)
        .await
    {
        log::error!(
            "failed to notify about failed task chat={chat_id}: {}",
            crate::handlers::log_escape(&e.to_string())
        );
    }
}

/// After a successful send: either open the edit-before-forward prompt or
/// forward to the configured channel (with retry/queue handling).
pub(crate) async fn post_send_actions(ctx: &AppContext<'_>, task: &Task, message_ids: Vec<i64>) {
    let Some(meta) = task.send_meta() else {
        return;
    };
    let chat_id = meta.chat_id;
    let reply_to = meta.reply_to_message_id;
    let source_url = &meta.source_url;
    let edit_before_forward = meta.edit_before_forward;
    let forward_channel_id = meta.forward_channel_id;
    let notify_chat_id = meta.notify_chat_id;
    let notify_message_id = meta.notify_message_id;
    let locale = resolve_background_locale(ctx, Some(chat_id), meta.locale).await;

    if edit_before_forward {
        let templates = ctx.chat_store.get(chat_id).await.template;
        let keyboard = build_edit_markup(locale, &templates);
        let mut text = edit_prompt_text(locale, ctx.config.edit_message_ttl);
        let shown = keyboard
            .inline_keyboard
            .iter()
            .flatten()
            .filter(|button| {
                matches!(&button.kind, InlineKeyboardButtonKind::CallbackData(data) if data.starts_with(CALLBACK_TEMPLATE_PREFIX))
            })
            .count();
        let hidden = templates.len().saturating_sub(shown);
        if hidden > 0 {
            // The keyboard is capped; say so instead of silently hiding them.
            text.push('\n');
            text.push_str(&crate::tr!(
                locale,
                "edit_before_forward.hidden_templates",
                count = hidden
            ));
        }
        // Reply to this post's own first media message rather than the user's
        // link message: one message carrying several links opens several
        // prompts, and replying them all to that one message made each
        // indistinguishable from the others. The media message is the thing
        // the prompt actually edits and forwards.
        let prompt_reply_to = message_ids.first().copied().unwrap_or(reply_to);
        let prompt = ctx
            .sender
            .send_message(
                ChatId(chat_id),
                text,
                Some(MessageId(prompt_reply_to as i32)),
                Some(keyboard),
            )
            .await;
        match prompt {
            Ok(prompt_id) => {
                let key = log_key(source_url);
                log::info!(
                    "edit-before-forward prompt {prompt_id} opened for {} message(s) [key={key}] chat={chat_id}",
                    message_ids.len()
                );
                let saved = ctx
                    .chat_store
                    .insert_edit_message(
                        chat_id,
                        prompt_id,
                        EditMessage {
                            url: source_url.clone(),
                            chat_id,
                            forward_message_ids: message_ids,
                            template: String::new(),
                            created_at: unix_now(),
                            locale: Some(locale),
                        },
                    )
                    .await
                    .unwrap_or(false);
                if !saved {
                    log::error!(
                        "edit prompt {prompt_id} could not be persisted chat={chat_id} [key={key}]; removing it"
                    );
                    let _ = ctx
                        .sender
                        .delete_message(ChatId(chat_id), MessageId(prompt_id as i32))
                        .await;
                    notify_failure(
                        ctx.sender,
                        notify_chat_id,
                        notify_message_id,
                        &crate::tr!(locale, "edit_before_forward.persist_failed"),
                    )
                    .await;
                }
            }
            Err(e) => {
                log::error!(
                    "failed to send edit prompt chat={chat_id} [key={}]: {}",
                    log_key(source_url),
                    crate::handlers::log_escape(&e.to_string())
                );
                // Nothing is forwarded until the prompt is confirmed, so a
                // prompt that never arrived means this post is never forwarded.
                // Tell the chat instead of letting it wait for a prompt that
                // will not come.
                notify_failure(
                    ctx.sender,
                    notify_chat_id,
                    notify_message_id,
                    &crate::tr!(locale, "edit_before_forward.open_failed"),
                )
                .await;
            }
        }
        return;
    }

    if let Some(channel_id) = forward_channel_id {
        let count = message_ids.len();
        let key = log_key(source_url);
        let forward_task = Task::ForwardMessages {
            from_chat_id: chat_id,
            to_chat_id: channel_id,
            message_ids,
            forward_offset: 0,
            notify_chat_id,
            notify_message_id,
            locale: Some(locale),
        };
        match forward_messages(ctx, &forward_task).await {
            Ok(()) => {
                log::info!(
                    "forwarded {count} message(s) chat={chat_id} channel={channel_id} [key={key}]"
                );
            }
            Err(SendError::Retryable {
                delay_seconds,
                task,
            }) => {
                // The forward is already committed from the user's side; if it
                // cannot be queued, say so rather than going quiet.
                if enqueue_retry(ctx, &task, delay_seconds).await {
                    log::warn!(
                        "auto-forward queued for retry in {delay_seconds:.1}s chat={chat_id} channel={channel_id} [key={key}]"
                    );
                } else {
                    let reason = crate::tr!(locale, "send.retry_not_queued_reason");
                    notify_failure(
                        ctx.sender,
                        notify_chat_id,
                        notify_message_id,
                        &failure_text(locale, task.source_url(), &reason),
                    )
                    .await;
                }
            }
            Err(SendError::Permanent { message, .. }) => {
                log::error!(
                    "auto-forward failed permanently chat={chat_id} channel={channel_id} [key={key}]: {}",
                    crate::handlers::log_escape(&message)
                );
                notify_failure(
                    ctx.sender,
                    notify_chat_id,
                    notify_message_id,
                    &failure_text(locale, None, &message),
                )
                .await;
            }
        }
    }
}

/// Enqueues a task for a later attempt (retry / forward resume). Returns
/// whether the retry is actually persisted: when the enqueue itself fails the
/// task can never run again, so its keep-alive temp media is released instead
/// of leaking until process exit — and the caller must not tell the user a
/// retry is coming (nothing would ever deliver it).
pub(crate) async fn enqueue_retry(ctx: &AppContext<'_>, task: &Task, delay_seconds: f64) -> bool {
    let payload = serde_json::to_value(task).expect("task serializes");
    let run_after = now_f64() + delay_seconds;
    if let Err(e) = ctx.task_queue.enqueue(payload, run_after).await {
        let chat = task
            .chat_id()
            .map(|id| format!(" chat={id}"))
            .unwrap_or_default();
        let key = task
            .source_url()
            .map(|u| format!(" [key={}]", log_key(u)))
            .unwrap_or_default();
        log::error!("failed to enqueue retry{chat}{key}: {e}");
        ctx.keep_alive.release(task).await;
        return false;
    }
    true
}

impl From<SendError> for QueueError {
    fn from(err: SendError) -> Self {
        match err {
            SendError::Retryable {
                delay_seconds,
                task,
            } => QueueError::Retryable {
                delay_seconds,
                payload: serde_json::to_value(task).expect("task serializes"),
            },
            // The queue dead-letters this payload into `dead_letter_notify`,
            // which settles the task — settling inside `handle_task` too would
            // release a shared keep-alive directory twice.
            SendError::Permanent { message, task } => QueueError::Permanent {
                message,
                payload: serde_json::to_value(task).expect("task serializes"),
            },
        }
    }
}

/// Queue entry point: parses the stored task and dispatches.
pub(crate) async fn handle_task(
    ctx: &AppContext<'_>,
    payload: serde_json::Value,
) -> Result<(), QueueError> {
    use serde::Deserialize;
    let task: Task = match Task::deserialize(&payload) {
        Ok(task) => task,
        Err(e) => {
            return Err(QueueError::Permanent {
                message: format!("invalid task payload: {e}"),
                payload,
            });
        }
    };
    match task {
        Task::SendMediaSequence { .. } | Task::SendAnimation { .. } => {
            let message_ids = send_media_or_animation(ctx, &task).await?;
            // A task only reaches the queue after a failed send, so this
            // successful run is the first time post_send_actions can fire —
            // the fresh attempt failed before it ever got here. Run it
            // unconditionally: `post_send_actions` executes once, after the
            // whole sequence (every batch) completed, so the channel forward
            // and the edit-before-forward prompt must not be lost just
            // because the send needed a retry.
            //
            // Unless the row was re-leased while this attempt sat between
            // heartbeats (a ≥120 s stall): the new holder runs the same
            // effects, so running them here too would copy to the channel a
            // second time and open a second prompt. The keep-alive release is
            // skipped with them — the payload (and so its temp media) is the
            // same one the new holder is using.
            if !crate::queue::lease_still_held().await {
                let chat = task
                    .chat_id()
                    .map(|id| format!(" chat={id}"))
                    .unwrap_or_default();
                let key = task
                    .source_url()
                    .map(|u| format!(" [key={}]", log_key(u)))
                    .unwrap_or_default();
                log::warn!(
                    "queue: row re-leased before post-send actions{chat}{key}; leaving the forward and the edit prompt to the new holder"
                );
                return Ok(());
            }
            post_send_actions(ctx, &task, message_ids).await;
            settle_task(ctx, &task, Settled::Sent).await;
            Ok(())
        }
        Task::ForwardMessages {
            from_chat_id,
            to_chat_id,
            ref message_ids,
            ..
        } => {
            // The copy *is* the side effect here, so it is the thing to gate:
            // a re-leased row is already being copied by its new holder.
            if !crate::queue::lease_still_held().await {
                log::warn!(
                    "queue: row re-leased before the forward chat={from_chat_id} channel={to_chat_id}; leaving it to the new holder"
                );
                return Ok(());
            }
            let count = message_ids.len();
            forward_messages(ctx, &task)
                .await
                .map_err(QueueError::from)?;
            log::info!(
                "forwarded {count} message(s) via retry chat={from_chat_id} channel={to_chat_id}"
            );
            Ok(())
        }
    }
}

async fn send_media_or_animation(ctx: &AppContext<'_>, task: &Task) -> Result<Vec<i64>, SendError> {
    match task {
        Task::SendMediaSequence { .. } => send_media_sequence(ctx, task).await,
        Task::SendAnimation { .. } => send_animation(ctx, task).await,
        Task::ForwardMessages { .. } => unreachable!(),
    }
}

/// User-facing text for a task that will never run again: which link died and
/// why. The raw error alone left the user guessing which post it was about.
pub(super) fn failure_text(locale: Locale, source_url: Option<&str>, message: &str) -> String {
    match source_url.map(log_key) {
        Some(key) => crate::tr!(locale, "send.dead_letter_post", key = key, reason = message),
        // `ForwardMessages` carries no source URL (and neither does an
        // unparsable payload): that failure is about the channel copy, not
        // about a post.
        None => crate::tr!(locale, "send.dead_letter_forward", reason = message),
    }
}

/// The post a stored payload is about, without parsing it into a [`Task`]:
/// used when the payload no longer deserializes (written by an older version,
/// or corrupted) but its identity fields are still readable.
fn payload_source_url(payload: &serde_json::Value) -> Option<&str> {
    payload.get("source_url").and_then(|v| v.as_str())
}

/// Whether a stored payload was a *cached* send (see `Task::is_cached_send`),
/// read straight off the JSON — the unparsable case still has to know whether
/// a link-cache entry may be holding the media that failed.
fn payload_is_cached_send(payload: &serde_json::Value) -> bool {
    payload
        .get("cache_data")
        .and_then(|data| data.get("media"))
        .and_then(|media| media.as_array())
        .is_some_and(|media| !media.is_empty())
}

/// Dead-letter callback wired to the queue in main: settles the task and
/// notifies its chat.
pub(crate) async fn dead_letter_notify(
    ctx: &AppContext<'_>,
    payload: serde_json::Value,
    message: String,
) {
    ctx.telemetry.record_send_error(&message);
    // A dead-lettered task never runs again, and the queue dead-letters retry
    // exhaustion itself (the handler is not called again), so this is the only
    // place that sees the final payload.
    use serde::Deserialize;
    let task = Task::deserialize(&payload).ok();
    if let Some(task) = &task {
        settle_task(ctx, task, Settled::Failed).await;
    } else {
        // A payload that no longer parses (an older version's row shape, a
        // corrupted one) still says which post it was about: drop the stale
        // cache entry the same way, instead of leaving a bad file id to be
        // re-sent forever — and name the post in the notification rather than
        // reporting a *forward* failure for a send task.
        if payload_is_cached_send(&payload)
            && let Some(key) = payload_source_url(&payload).and_then(x_media::site::cache_key)
        {
            log::debug!("removing stale link cache entry for [key={key}]");
            ctx.link_cache.remove(&key).await;
        }
    }
    let notify_chat_id = payload.get("notify_chat_id").and_then(|v| v.as_i64());
    let notify_message_id = payload.get("notify_message_id").and_then(|v| v.as_i64());
    let captured_locale = task.as_ref().and_then(Task::locale).or_else(|| {
        payload
            .get("locale")
            .and_then(|v| Locale::deserialize(v).ok())
    });
    let locale = resolve_background_locale(ctx, notify_chat_id, captured_locale).await;
    notify_failure(
        ctx.sender,
        notify_chat_id,
        notify_message_id,
        &failure_text(
            locale,
            task.as_ref()
                .and_then(|task| task.source_url())
                .or_else(|| payload_source_url(&payload)),
            &message,
        ),
    )
    .await;
}

#[cfg(test)]
mod tests {
    use super::super::fixtures::{
        cached_sequence_task, default_meta, forward_task, media_fetch_error, sequence_task,
    };
    use super::*;
    use crate::ctx::test_support::{TestStores, cached_photo, photo_item};
    use crate::media_sender::test_support::{MockSender, Outcome};
    use std::time::Duration;
    use teloxide::types::Seconds;
    use teloxide::{ApiError, RequestError};

    fn sent_task(forward_channel_id: Option<i64>, notify: bool) -> Task {
        let mut meta = default_meta("cap");
        meta.forward_channel_id = forward_channel_id;
        meta.notify_chat_id = notify.then_some(1);
        meta.notify_message_id = notify.then_some(2);
        Task::SendMediaSequence {
            meta,
            media_batches: vec![vec![photo_item("https://p/1.jpg", false, false)]],
            batch_index: 0,
            sent_message_ids: vec![],
        }
    }

    #[test]
    fn edit_markup_lists_templates_sorted_then_confirm() {
        let templates: HashMap<String, String> = ["z", "a", "m", "q", "b", "y"]
            .into_iter()
            .map(|name| (name.to_string(), "[]".to_string()))
            .collect();
        let labels: Vec<String> = build_edit_markup(Locale::En, &templates)
            .inline_keyboard
            .iter()
            .flatten()
            .map(|button| button.text.clone())
            .collect();
        assert_eq!(
            labels,
            ["a", "b", "m", "q", "y", "z", "↩️ Confirm", "🛑 Skip"]
        );
    }

    #[test]
    fn edit_markup_folds_and_caps_the_template_buttons() {
        let templates: HashMap<String, String> = (0..200)
            .map(|i| (format!("t{i:03}"), "[]".to_string()))
            .collect();
        let keyboard = build_edit_markup(Locale::En, &templates);
        let buttons: usize = keyboard.inline_keyboard.iter().map(Vec::len).sum();
        assert!(
            buttons <= 100,
            "a keyboard Telegram rejects would lose the prompt: {buttons}"
        );
        assert_eq!(
            buttons,
            MAX_TEMPLATE_BUTTONS + 2,
            "the cap plus the confirm/skip pair"
        );
        assert_eq!(keyboard.inline_keyboard[0].len(), 3);
        assert_eq!(keyboard.inline_keyboard.last().unwrap().len(), 2);
        assert_eq!(templates.len().saturating_sub(MAX_TEMPLATE_BUTTONS), 140);
        let few: HashMap<String, String> = (0..4)
            .map(|i| (format!("t{i}"), "[]".to_string()))
            .collect();
        assert_eq!(few.len().saturating_sub(MAX_TEMPLATE_BUTTONS), 0);
        assert_eq!(
            build_edit_markup(Locale::En, &few)
                .inline_keyboard
                .iter()
                .map(Vec::len)
                .sum::<usize>(),
            6
        );
    }

    #[test]
    fn edit_markup_omits_names_that_exceed_callback_data() {
        let allowed: HashMap<String, String> =
            [("x".repeat(55), "[]".to_string())].into_iter().collect();
        let allowed_markup = build_edit_markup(Locale::En, &allowed);
        assert_eq!(allowed_markup.inline_keyboard.len(), 2);
        assert_eq!(allowed_markup.inline_keyboard[0].len(), 1);

        let too_long: HashMap<String, String> =
            [("x".repeat(56), "[]".to_string())].into_iter().collect();
        let rejected_markup = build_edit_markup(Locale::En, &too_long);
        assert_eq!(rejected_markup.inline_keyboard.len(), 1);
        assert_eq!(rejected_markup.inline_keyboard[0].len(), 2);
    }

    #[test]
    fn failure_text_names_the_post_and_the_cause() {
        let task = sequence_task("https://x.com/u/status/1");
        let text = failure_text(Locale::En, task.source_url(), "retries exhausted");
        assert!(text.contains("twitter:1"), "{text}");
        assert!(text.contains("retries exhausted"), "{text}");

        let forward = forward_task(vec![1]);
        let text = failure_text(Locale::En, forward.source_url(), "chat not found");
        assert!(text.starts_with("Forward failed permanently"), "{text}");
        assert!(text.contains("chat not found"), "{text}");
    }

    #[test]
    fn edit_prompt_text_states_the_ttl_and_the_confirm_requirement() {
        let text = edit_prompt_text(Locale::En, Duration::from_secs(24 * 3600));
        assert!(text.contains("Expires in 24h"), "{text}");
        assert!(text.contains("Confirm"), "{text}");
        assert!(text.contains("Nothing is forwarded"), "{text}");
        assert!(edit_prompt_text(Locale::En, Duration::from_secs(90)).contains("Expires in 1m"));
        assert!(edit_prompt_text(Locale::En, Duration::from_secs(30)).contains("Expires in 30s"));
    }

    #[tokio::test]
    async fn dead_letter_releases_keep_alive_temp_media() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ugoira.mp4");
        std::fs::write(&file, b"not-a-real-mp4").unwrap();
        let mut task = sequence_task(file.to_str().unwrap());
        if let Task::SendMediaSequence { meta, .. } = &mut task {
            meta.notify_chat_id = None;
            meta.notify_message_id = None;
        }
        let sender = MockSender::scripted(vec![Outcome::MessageErr], media_fetch_error);
        let stores = TestStores::new();
        let ctx = stores.ctx(&sender);
        let dir_path = dir.path().to_path_buf();
        ctx.keep_alive.push(Arc::new(dir));

        let payload = serde_json::to_value(&task).unwrap();
        dead_letter_notify(&ctx, payload, "task failed after 2 retries".into()).await;

        assert_eq!(
            ctx.keep_alive.count_path(&dir_path),
            0,
            "dead-lettered task kept its temp media alive"
        );
        assert!(
            !dir_path.exists(),
            "last keep-alive drop must remove the temp directory on disk"
        );
    }

    #[tokio::test]
    async fn one_settle_drops_only_one_shared_keep_alive_holder() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ugoira.mp4");
        std::fs::write(&file, b"not-a-real-mp4").unwrap();
        let task = sequence_task(file.to_str().unwrap());
        let dir_path = dir.path().to_path_buf();
        let dir = Arc::new(dir);

        let sender = MockSender::empty();
        let stores = TestStores::new();
        let ctx = stores.ctx(&sender);
        ctx.keep_alive.push(Arc::clone(&dir));
        ctx.keep_alive.push(Arc::clone(&dir));

        settle_task(&ctx, &task, Settled::Sent).await;

        assert_eq!(
            ctx.keep_alive.count_path(&dir_path),
            1,
            "one settle must drop exactly one shared holder"
        );
    }

    #[tokio::test]
    async fn post_send_opens_and_records_the_edit_prompt() {
        let sender = MockSender::ok(vec![Outcome::MessageOk]);
        let stores = TestStores::new();
        let ctx = stores.ctx(&sender);
        let mut task = sent_task(None, false);
        if let Task::SendMediaSequence { meta, .. } = &mut task {
            meta.edit_before_forward = true;
        }

        post_send_actions(&ctx, &task, vec![10, 11]).await;

        assert_eq!(sender.calls(), vec!["send_message"]);
        let prompt_text = sender.messages().first().cloned().unwrap_or_default();
        assert!(prompt_text.contains("Expires in"), "{prompt_text}");
        assert!(prompt_text.contains("Confirm"), "{prompt_text}");
        let record = stores
            .chat_store()
            .get_edit_message(1, MockSender::SENT_ID)
            .await
            .expect("the prompt record must be stored");
        assert_eq!(record.url, "https://x.com/u/status/1");
        assert_eq!(record.forward_message_ids, vec![10, 11]);
        assert_eq!(sender.message_replies(), vec![Some(10)]);
    }

    #[tokio::test]
    async fn post_send_forwards_immediately_when_configured() {
        let sender = MockSender::ok(vec![Outcome::CopyOk]);
        let stores = TestStores::new();
        let ctx = stores.ctx(&sender);
        let task = sent_task(Some(2), false);

        post_send_actions(&ctx, &task, vec![10, 11]).await;

        assert_eq!(sender.calls(), vec!["copy_messages"]);
        assert_eq!(stores.queued_tasks().await, 0);
    }

    #[tokio::test]
    async fn post_send_queues_a_retryable_forward() {
        let sender = MockSender::scripted(vec![Outcome::CopyErr], || {
            RequestError::RetryAfter(Seconds::from_seconds(7))
        });
        let stores = TestStores::new();
        let ctx = stores.ctx(&sender);
        let task = sent_task(Some(2), false);

        post_send_actions(&ctx, &task, vec![10, 11]).await;

        assert_eq!(sender.calls(), vec!["copy_messages"]);
        assert_eq!(stores.queued_tasks().await, 1, "forward retry not queued");
        let payload = stores.queued_payload().await;
        assert_eq!(payload["type"], "forward_messages");
        assert_eq!(payload["to_chat_id"], 2);
        assert_eq!(payload["message_ids"], serde_json::json!([10, 11]));
    }

    #[tokio::test]
    async fn a_forward_skips_the_copy_once_the_lease_is_gone() {
        let sender = MockSender::empty();
        let stores = TestStores::new();
        let ctx = stores.ctx(&sender);
        let task = forward_task(vec![10, 11]);
        let payload = serde_json::to_value(&task).unwrap();
        let pool = crate::db::open_store(stores.db_path()).unwrap();
        let outcome =
            crate::queue::scope_lease_for_test(pool, "gone", "tok", handle_task(&ctx, payload))
                .await;

        assert!(outcome.is_ok());
        assert!(sender.calls().is_empty(), "no copy may run");
    }

    #[tokio::test]
    async fn a_media_send_skips_post_send_actions_once_the_lease_is_gone() {
        let sender = MockSender::ok(vec![Outcome::GroupOk, Outcome::MessageOk]);
        let stores = TestStores::new();
        let ctx = stores.ctx(&sender);
        let mut task = sent_task(Some(2), false);
        if let Task::SendMediaSequence {
            meta,
            media_batches,
            ..
        } = &mut task
        {
            *media_batches = vec![vec![
                photo_item("https://p/1.jpg", false, false),
                photo_item("https://p/2.jpg", false, false),
            ]];
            meta.edit_before_forward = true;
        }
        let payload = serde_json::to_value(&task).unwrap();
        let pool = crate::db::open_store(stores.db_path()).unwrap();
        let outcome =
            crate::queue::scope_lease_for_test(pool, "gone", "tok", handle_task(&ctx, payload))
                .await;

        assert!(outcome.is_ok());
        assert_eq!(
            sender.calls(),
            vec!["send_media_group"],
            "the edit prompt must not open"
        );

        let live = MockSender::ok(vec![Outcome::GroupOk, Outcome::MessageOk]);
        let live_ctx = stores.ctx(&live);
        let outcome = handle_task(&live_ctx, serde_json::to_value(&task).unwrap()).await;
        assert!(outcome.is_ok());
        assert_eq!(live.calls(), vec!["send_media_group", "send_message"]);
    }

    #[tokio::test]
    async fn post_send_notifies_a_permanent_forward_failure() {
        let sender = MockSender::scripted(vec![Outcome::CopyErr, Outcome::MessageErr], || {
            RequestError::Api(ApiError::Unknown("Bad Request: chat not found".into()))
        });
        let stores = TestStores::new();
        let ctx = stores.ctx(&sender);
        let task = sent_task(Some(2), true);

        post_send_actions(&ctx, &task, vec![10, 11]).await;

        assert_eq!(sender.calls(), vec!["copy_messages", "send_message"]);
        assert_eq!(stores.queued_tasks().await, 0);
    }

    #[tokio::test]
    async fn a_degraded_entry_regains_the_file_ids_a_send_produced() {
        let sender = MockSender::empty();
        let stores = TestStores::new();
        let ctx = stores.ctx(&sender);
        let mut degraded = cached_photo();
        degraded.media[0].file_id.clear();
        stores.link_cache().put("twitter:1", &degraded).await;
        let mut task = cached_sequence_task();
        if let Task::SendMediaSequence { meta, .. } = &mut task {
            meta.cache_data = Some(degraded.clone());
        }

        cache_sent_task(
            &ctx,
            &task,
            vec![CachedMedia::new(
                CachedMediaKind::Photo,
                "fresh-id",
                "https://pbs.twimg.com/media/photo.jpg",
            )],
        )
        .await;

        let entry = stores
            .link_cache()
            .get("twitter:1", Duration::from_secs(3600))
            .await
            .expect("the entry must still be there");
        assert_eq!(
            entry.media[0].file_id, "fresh-id",
            "a degraded entry must take the ids its send produced"
        );

        cache_sent_task(
            &ctx,
            &cached_sequence_task(),
            vec![CachedMedia::new(CachedMediaKind::Photo, "other-id", "")],
        )
        .await;
        let entry = stores
            .link_cache()
            .get("twitter:1", Duration::from_secs(3600))
            .await
            .unwrap();
        assert_eq!(
            entry.media[0].file_id, "fresh-id",
            "a healthy entry is left alone"
        );
    }

    #[tokio::test]
    async fn cache_writes_and_invalidates_alias_keys() {
        let sender = MockSender::empty();
        let stores = TestStores::new();
        let ctx = stores.ctx(&sender);

        let mut post = cached_photo();
        post.url = "https://bsky.app/profile/alice.bsky.social/post/3abc".into();
        post.media[0].file_id.clear();
        post.alias_keys = vec!["bsky:did:plc:abc123/3abc".into()];
        let mut meta = default_meta("cap");
        meta.source_url = post.url.clone();
        meta.notify_chat_id = None;
        meta.notify_message_id = None;
        meta.cache_data = Some(post);
        let task = Task::SendMediaSequence {
            meta,
            media_batches: vec![vec![photo_item("https://cdn/1.jpg", false, false)]],
            batch_index: 0,
            sent_message_ids: vec![],
        };
        let sent_media = vec![CachedMedia::new(
            CachedMediaKind::Photo,
            "bsky-file-id",
            "https://cdn/1.jpg",
        )];
        cache_sent_task(&ctx, &task, sent_media).await;

        let alias_hit = stores
            .link_cache()
            .get("bsky:did:plc:abc123/3abc", Duration::from_secs(3600))
            .await
            .expect("alias key must resolve cached entry");
        assert_eq!(alias_hit.media[0].file_id, "bsky-file-id");

        let mut cached_task = task.clone();
        if let Task::SendMediaSequence { meta, .. } = &mut cached_task {
            meta.cache_data = Some(alias_hit);
        }
        settle_task(&ctx, &cached_task, Settled::Failed).await;
        let degraded = stores
            .link_cache()
            .get("bsky:did:plc:abc123/3abc", Duration::from_secs(3600))
            .await
            .unwrap();
        assert!(degraded.media[0].file_id.is_empty());

        settle_task(&ctx, &cached_task, Settled::Failed).await;
        assert!(
            stores
                .link_cache()
                .get("bsky:did:plc:abc123/3abc", Duration::from_secs(3600))
                .await
                .is_none()
        );
        assert!(
            stores
                .link_cache()
                .get("bsky:alice.bsky.social/3abc", Duration::from_secs(3600))
                .await
                .is_none()
        );
    }

    #[tokio::test]
    async fn settled_sent_keeps_the_cache_entry() {
        let sender = MockSender::empty();
        let stores = TestStores::new();
        let ctx = stores.ctx(&sender);
        let task = cached_sequence_task();
        stores.link_cache().put("twitter:1", &cached_photo()).await;

        settle_task(&ctx, &task, Settled::Sent).await;

        assert!(
            stores
                .link_cache()
                .get("twitter:1", Duration::from_secs(3600))
                .await
                .is_some(),
            "a successful send must not drop its own cache entry"
        );
    }

    #[tokio::test]
    async fn settled_failed_degrades_the_cache_entry_then_drops_it() {
        let sender = MockSender::empty();
        let stores = TestStores::new();
        let ctx = stores.ctx(&sender);
        let task = cached_sequence_task();
        stores.link_cache().put("twitter:1", &cached_photo()).await;

        settle_task(&ctx, &task, Settled::Failed).await;

        let entry = stores
            .link_cache()
            .get("twitter:1", Duration::from_secs(3600))
            .await
            .expect("a failed cached send must not drop the entry outright");
        assert_eq!(entry.media.len(), 1);
        assert!(entry.media[0].file_id.is_empty(), "the stale id must go");
        assert_eq!(entry.media[0].url, "https://pbs.twimg.com/media/photo.jpg");
        assert_eq!(entry.caption, "cap", "the text is still good");

        settle_task(&ctx, &task, Settled::Failed).await;
        assert!(
            stores
                .link_cache()
                .get("twitter:1", Duration::from_secs(3600))
                .await
                .is_none(),
            "a degraded entry that fails again must be dropped"
        );
    }

    #[tokio::test]
    async fn post_send_edit_prompt_reports_hidden_templates_persist_rollback_and_open_failure() {
        // 1. Over MAX_TEMPLATE_BUTTONS adds the hidden-templates notice line.
        let sender = MockSender::ok(vec![Outcome::MessageOk]);
        let stores = TestStores::new();
        stores
            .chat_store()
            .update(1, |data| {
                for i in 0..(MAX_TEMPLATE_BUTTONS + 3) {
                    data.template.insert(format!("t{i:03}"), "[]".into());
                }
            })
            .await
            .unwrap();
        let ctx = stores.ctx(&sender);
        let mut task = sent_task(None, true);
        if let Task::SendMediaSequence { meta, .. } = &mut task {
            meta.edit_before_forward = true;
        }
        post_send_actions(&ctx, &task, vec![10]).await;
        assert!(
            sender.messages()[0].contains("3 more template"),
            "{:?}",
            sender.messages()
        );

        // 2. When persisting the prompt record fails, the bot deletes the sent
        //    prompt and notifies the chat. Use a fresh chat_id so the insert is
        //    not elided as a no-op duplicate of step 1.
        let mut rollback_task = task.clone();
        if let Task::SendMediaSequence { meta, .. } = &mut rollback_task {
            meta.chat_id = 2;
            meta.notify_chat_id = Some(2);
        }
        ctx.db
            .with_conn(|conn| {
                conn.execute_batch(
                    "CREATE TRIGGER block_edit_insert BEFORE INSERT ON edit_messages \
                     BEGIN SELECT RAISE(ABORT, 'read only'); END;",
                )
            })
            .await
            .unwrap();
        let rollback_sender = MockSender::ok(vec![Outcome::MessageOk, Outcome::MessageOk]);
        let rollback_ctx = stores.ctx(&rollback_sender);
        post_send_actions(&rollback_ctx, &rollback_task, vec![10]).await;
        assert_eq!(
            rollback_sender.calls(),
            vec!["send_message", "delete_message", "send_message"]
        );
        assert!(
            rollback_sender.messages()[1].contains("Could not save"),
            "{:?}",
            rollback_sender.messages()
        );

        // 3. When opening the prompt fails on Telegram, notify_failure tells the chat.
        let open_fail = MockSender::scripted(vec![Outcome::MessageErr, Outcome::MessageOk], || {
            RequestError::Api(ApiError::Unknown("Bad Request: message not found".into()))
        });
        let open_ctx = stores.ctx(&open_fail);
        post_send_actions(&open_ctx, &task, vec![10]).await;
        assert_eq!(open_fail.calls(), vec!["send_message", "send_message"]);
        assert!(
            open_fail.messages()[1].contains("Could not open"),
            "{:?}",
            open_fail.messages()
        );
    }

    #[tokio::test]
    async fn enqueue_retry_failure_releases_keep_alive_and_returns_false() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("video.mp4");
        std::fs::write(&file, b"mp4").unwrap();
        let dir_path = dir.path().to_path_buf();

        let sender = MockSender::empty();
        let stores = TestStores::new();
        let ctx = stores.ctx(&sender);
        ctx.db
            .with_conn(|conn| {
                conn.execute_batch(
                    "CREATE TRIGGER block_task_insert BEFORE INSERT ON tasks \
                     BEGIN SELECT RAISE(ABORT, 'disk full'); END;",
                )
            })
            .await
            .unwrap();
        ctx.keep_alive.push(Arc::new(dir));
        let task = sequence_task(file.to_str().unwrap());

        assert!(!enqueue_retry(&ctx, &task, 5.0).await);
        assert_eq!(ctx.keep_alive.count_path(&dir_path), 0);
        assert!(!dir_path.exists());
    }

    #[tokio::test]
    async fn handle_task_and_dead_letter_handle_unparseable_legacy_payloads() {
        let sender = MockSender::ok(vec![Outcome::MessageOk]);
        let stores = TestStores::new();
        stores.link_cache().put("twitter:1", &cached_photo()).await;
        let ctx = stores.ctx(&sender);

        // handle_task classifies an unparseable payload as Permanent.
        let legacy_payload = serde_json::json!({
            "type": "legacy_send",
            "source_url": "https://x.com/u/status/1",
            "notify_chat_id": 1,
            "notify_message_id": 2,
            "cache_data": { "media": [{ "file_id": "old" }] }
        });
        assert!(matches!(
            handle_task(&ctx, legacy_payload.clone()).await,
            Err(QueueError::Permanent { message, .. }) if message.contains("invalid task payload")
        ));

        // dead_letter_notify still clears the stale cache entry and names the post.
        dead_letter_notify(&ctx, legacy_payload, "unsupported schema".into()).await;
        assert!(
            stores
                .link_cache()
                .get("twitter:1", Duration::from_secs(3600))
                .await
                .is_none()
        );
        assert_eq!(sender.calls(), vec!["send_message"]);
        assert!(
            sender.messages()[0].contains("twitter:1")
                && sender.messages()[0].contains("unsupported schema"),
            "{:?}",
            sender.messages()
        );
    }
}
