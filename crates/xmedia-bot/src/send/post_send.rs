//! Everything around a send: the link-cache write that follows one, the
//! keep-alive registry for locally produced media, task settlement, the
//! post-send actions (edit prompt / channel forward) and the queue entry
//! points.

use super::{
    MediaItemPayload, MediaRef, OriginalDocItem, SendError, SendOutcome, Task, chunk_media_items,
    execute_forward_task, is_http_url, photos_first, send_animation, send_media_sequence,
};
use crate::ctx::AppContext;
use crate::db::{now_f64, unix_now};
use crate::handlers::log_key;
use crate::i18n::{Locale, resolve_background_locale};
use crate::link_cache::{CachedMedia, CachedMediaKind};
use crate::media_sender::MediaSender;
use crate::queue::QueueError;
use crate::state::{
    ChatData, DEFAULT_TARGET_NAME, EditMessage, ForwardTarget, OriginalFileMode, SentMediaItem,
};
use std::sync::Arc;
use teloxide::types::{ChatId, InlineKeyboardButton, InlineKeyboardMarkup, Message, MessageId};

/// Merges `incoming` into an existing [`CachedMedia`] slot without ever
/// overwriting a valid `file_id` or HTTP(S) URL with an empty or non-HTTP one.
/// Returns `true` when `slot` was improved.
fn merge_cached_slot(slot: &mut CachedMedia, incoming: CachedMedia) -> bool {
    let mut changed = false;
    if slot.is_degraded() && incoming.has_file_id() {
        slot.kind = incoming.kind;
        slot.file_id = incoming.file_id;
        changed = true;
    }
    if !is_http_url(&slot.url) && is_http_url(&incoming.url) {
        slot.url = incoming.url;
        changed = true;
    }
    if slot.fallback_url.is_none()
        && let Some(fallback) = incoming.fallback_url.filter(|u| is_http_url(u))
    {
        slot.fallback_url = Some(fallback);
        changed = true;
    }
    if slot.thumbnail_url.is_none()
        && let Some(thumb) = incoming.thumbnail_url.filter(|u| is_http_url(u))
    {
        slot.thumbnail_url = Some(thumb);
        changed = true;
    }
    changed
}

/// Restores `media` from `photos_first` delivery order back into the post's
/// original source order using `source_order` (where `source_order[pos]` is
/// the original 0-based index of `media[pos]`). Returns `media` unchanged when
/// `source_order` is absent or not a valid permutation of `0..media.len()`.
fn restore_source_order(
    media: Vec<CachedMedia>,
    source_order: Option<&[usize]>,
) -> Vec<CachedMedia> {
    let Some(order) = source_order else {
        return media;
    };
    let len = media.len();
    if order.len() != len {
        return media;
    }
    let mut seen = vec![false; len];
    for &orig_idx in order {
        if orig_idx >= len || seen[orig_idx] {
            return media;
        }
        seen[orig_idx] = true;
    }
    let mut slots: Vec<Option<CachedMedia>> = vec![None; len];
    for (&orig_idx, item) in order.iter().zip(media) {
        slots[orig_idx] = Some(item);
    }
    slots.into_iter().map(Option::unwrap).collect()
}

/// Persists a successful send under the post's cache key.
///
/// - For **partial sends** (`meta.selected_indices = Some(indices)`), merges
///   each newly obtained `file_id` into the full page list at its original
///   index (reloading the latest cached entry first so concurrent partial
///   sends do not clobber each other and never overwriting valid `file_id`s or
///   HTTP(S) URLs with empty slots).
/// - For **full sends**, writes when the entry was fresh or had any degraded
///   slot missing a `file_id`, leaving fully healthy cached entries untouched.
pub(super) async fn cache_sent_task(ctx: &AppContext<'_>, task: &Task, media: Vec<CachedMedia>) {
    let Some(cache_data) = task.cache_data() else {
        return;
    };
    if media.is_empty() {
        return;
    }
    let Some(key) = x_media::site::cache_key(&cache_data.url) else {
        return;
    };
    if let Some(indices) = task.send_meta().and_then(|m| m.selected_indices.as_deref()) {
        let existing = ctx.link_cache.get(&key, ctx.config.link_cache_ttl).await;
        let mut changed = false;
        let mut post = match existing {
            Some(mut current)
                if !current.media.is_empty()
                    && (cache_data.media.is_empty()
                        || current.media.len() == cache_data.media.len()) =>
            {
                for (slot, snap) in current.media.iter_mut().zip(cache_data.media.iter()) {
                    if merge_cached_slot(slot, snap.clone()) {
                        changed = true;
                    }
                }
                current
            }
            _ => {
                changed = !cache_data.media.is_empty();
                cache_data.clone()
            }
        };
        if indices.len() == media.len() {
            for (&orig_idx, item) in indices.iter().zip(media) {
                if let Some(slot) = post.media.get_mut(orig_idx)
                    && merge_cached_slot(slot, item)
                {
                    changed = true;
                }
            }
        } else {
            for item in media {
                if !item.has_file_id() || !is_http_url(&item.url) {
                    continue;
                }
                if let Some(&orig_idx) = indices.iter().find(|&&i| {
                    post.media
                        .get(i)
                        .is_some_and(|slot| slot.is_degraded() && slot.url == item.url)
                }) && merge_cached_slot(&mut post.media[orig_idx], item)
                {
                    changed = true;
                }
            }
        }
        if changed && !post.media.is_empty() && post.media.iter().any(CachedMedia::is_replayable) {
            ctx.link_cache.put_post(&key, &post).await;
            log::debug!("merged partial cache send for [key={key}]");
        }
        return;
    }

    let already_complete =
        !cache_data.media.is_empty() && cache_data.media.iter().all(CachedMedia::has_file_id);
    if already_complete {
        return;
    }
    let mut post = cache_data.clone();
    post.media = restore_source_order(
        media,
        task.send_meta().and_then(|m| m.source_order.as_deref()),
    );
    ctx.link_cache.put_post(&key, &post).await;
    log::debug!("cached send for [key={key}]");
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
pub(crate) enum Settled<'a> {
    Sent,
    Failed { reason: &'a str },
}

/// Every path that ends a task's life — sent, permanently failed, or
/// dead-lettered after the last retry — funnels through here, so the cleanup a
/// settled task owes cannot be forgotten by a new path: release the keep-alive
/// temp media (retryable tasks keep it, they will be resent) and deal with the
/// link-cache entry a failed send's stale file ids would keep poisoning
/// (degraded to its source URLs, dropped once those fail too — only when the
/// failure actually indicates bad media/`file_id`, not chat/user/timeout
/// errors).
pub(crate) async fn settle_task(ctx: &AppContext<'_>, task: &Task, outcome: Settled<'_>) {
    if let Settled::Failed { reason } = outcome
        && super::error::is_cache_invalidating_error(reason)
    {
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
    if let Some(indices) = task.send_meta().and_then(|m| m.selected_indices.as_deref()) {
        let selected_has_ids = indices
            .iter()
            .any(|&i| entry.media.get(i).is_some_and(CachedMedia::has_file_id));
        let selected_degradable = selected_has_ids
            && indices
                .iter()
                .all(|&i| entry.media.get(i).is_some_and(|m| is_http_url(&m.url)));
        if !selected_degradable {
            log::debug!("removing stale link cache entry for [key={key}]");
            ctx.link_cache.remove(&key).await;
            return;
        }
        log::debug!("degrading failed page slice in link cache for [key={key}]");
        for &i in indices {
            if let Some(media) = entry.media.get_mut(i) {
                media.file_id.clear();
            }
        }
        ctx.link_cache.put_post(&key, &entry).await;
        return;
    }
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

    /// Drops the keep-alive references this task's pipeline pushed (one entry
    /// per distinct directory matched by path prefix). Called once a task
    /// settles — sent or permanently failed — so retry-only temp files do not
    /// leak; retryable tasks keep theirs. Only one entry per distinct directory
    /// goes per call: a shared fetch pushes one per pipeline, so clearing every
    /// duplicate holder would delete the directory out from under a concurrent
    /// duplicate's queued retry.
    ///
    /// The removed `Arc<TempDir>`s are dropped outside the lock on the blocking
    /// thread pool so a final `remove_dir_all` never blocks either the mutex or
    /// a Tokio worker thread.
    pub(crate) async fn release(&self, task: &Task) {
        let paths = task.local_media_paths();
        if paths.is_empty() {
            return;
        }
        let removed = {
            let mut alive = self.dirs.lock();
            let mut removed: Vec<Arc<tempfile::TempDir>> = Vec::new();
            let mut idx = 0;
            while idx < alive.len() {
                let dir_path = alive[idx].path();
                let matches_task = paths.iter().any(|p| p.starts_with(dir_path));
                let already_removed = removed.iter().any(|d| d.path() == dir_path);
                if matches_task && !already_removed {
                    removed.push(alive.swap_remove(idx));
                } else {
                    idx += 1;
                }
            }
            removed
        };
        if !removed.is_empty() {
            let _ = tokio::task::spawn_blocking(move || drop(removed)).await;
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

/// Templates per keyboard row.
pub(super) const TEMPLATE_BUTTONS_PER_ROW: usize = 3;
/// Templates per page before pagination kicks in (3 rows × 3 columns).
pub(super) const TEMPLATES_PER_PAGE: usize = 9;
/// Targets per keyboard row in the edit-before-forward panel.
pub(super) const TARGET_BUTTONS_PER_ROW: usize = 3;
/// Telegram's callback data payload limit (bytes).
pub(crate) const MAX_CALLBACK_DATA_BYTES: usize = 64;
/// Callback data for the edit-before-forward prompt's Confirm button.
pub(crate) const CALLBACK_FORWARD: &str = "forward";
/// Callback data for the edit-before-forward prompt's Skip button.
pub(crate) const CALLBACK_SKIP: &str = "skip";
/// Callback data prefix for template buttons (`"template|<name>"`).
pub(crate) const CALLBACK_TEMPLATE_PREFIX: &str = "template|";
/// Callback data prefix for forward target buttons (`"ch|<name>"`).
pub(crate) const CALLBACK_TARGET_PREFIX: &str = "ch|";
/// Callback data prefix for template pagination (`"tp|<page>"`).
pub(crate) const CALLBACK_TEMPLATE_PAGE_PREFIX: &str = "tp|";
/// Callback data for restoring the original caption.
pub(crate) const CALLBACK_ACTION_RESTORE: &str = "act|restore";
/// Callback data for toggling the spoiler override.
pub(crate) const CALLBACK_ACTION_SPOILER: &str = "act|spoiler";
/// Callback data for toggling silent forwarding (`disable_notification`).
pub(crate) const CALLBACK_ACTION_SILENT: &str = "act|silent";
/// Callback data for cycling the 3-state original file mode.
pub(crate) const CALLBACK_ACTION_ORIGINAL: &str = "act|orig";

fn original_mode_short_label(locale: Locale, mode: OriginalFileMode) -> String {
    match mode {
        OriginalFileMode::Off => crate::tr!(locale, "original_file.mode_off"),
        OriginalFileMode::Attach => crate::tr!(locale, "original_file.mode_attach"),
        OriginalFileMode::Replace => crate::tr!(locale, "original_file.mode_replace"),
    }
}

fn route_reason_label(locale: Locale, reason: &str) -> String {
    if reason == "nsfw" {
        crate::tr!(locale, "edit_before_forward.route_nsfw")
    } else if let Some(site) = reason.strip_prefix("site:") {
        crate::tr!(locale, "edit_before_forward.route_site", site = site)
    } else {
        crate::tr!(locale, "edit_before_forward.route_default")
    }
}

/// Renders the interactive edit-before-forward status card text and layered
/// inline keyboard for `(chat_data, edit)`.
pub(crate) fn render_edit_card(
    locale: Locale,
    ttl: std::time::Duration,
    chat_data: &ChatData,
    edit: &EditMessage,
) -> (String, InlineKeyboardMarkup) {
    let targets = chat_data.resolved_targets();
    let selected_name = match edit.target_name.as_deref() {
        Some(name) => targets
            .iter()
            .any(|(n, _)| n == name)
            .then(|| name.to_string()),
        None => chat_data.default_target_name(),
    };
    let selected_target = selected_name
        .as_deref()
        .and_then(|name| chat_data.get_target(name));

    let mut lines = Vec::new();
    lines.push(edit_prompt_text(locale, ttl));

    if let (Some(name), Some(target)) = (&selected_name, &selected_target) {
        let target_label = if name == DEFAULT_TARGET_NAME && target.title.is_none() {
            target.display_label()
        } else {
            format!("{name} ({})", target.display_label())
        };
        let target_line = match &edit.route_reason {
            Some(reason) if targets.len() > 1 || reason != "default" => crate::tr!(
                locale,
                "edit_before_forward.status_target_routed",
                target = target_label,
                route = route_reason_label(locale, reason)
            ),
            _ => crate::tr!(
                locale,
                "edit_before_forward.status_target",
                target = target_label
            ),
        };
        lines.push(target_line);
    }

    let caption_status = if !edit.template.is_empty() {
        crate::tr!(
            locale,
            "edit_before_forward.status_caption_template",
            name = edit.template
        )
    } else if !edit.original_caption.is_empty() && edit.current_caption != edit.original_caption {
        crate::tr!(locale, "edit_before_forward.status_caption_custom")
    } else {
        crate::tr!(locale, "edit_before_forward.status_caption_default")
    };
    lines.push(caption_status);

    let on_label = crate::tr!(locale, "settings.state_on");
    let off_label = crate::tr!(locale, "settings.state_off");
    let mut opts_parts = Vec::new();
    if edit.has_spoilerable_media() {
        opts_parts.push(crate::tr!(
            locale,
            "edit_before_forward.opt_spoiler",
            state = if edit.effective_spoiler() {
                &on_label
            } else {
                &off_label
            }
        ));
    }
    opts_parts.push(crate::tr!(
        locale,
        "edit_before_forward.opt_silent",
        state = if edit.silent { &on_label } else { &off_label }
    ));
    if edit.has_original_photos() {
        opts_parts.push(crate::tr!(
            locale,
            "edit_before_forward.opt_original",
            mode = original_mode_short_label(locale, edit.original_file_mode)
        ));
    }
    lines.push(crate::tr!(
        locale,
        "edit_before_forward.status_options",
        options = opts_parts.join(" · ")
    ));

    let mut rows: Vec<Vec<InlineKeyboardButton>> = Vec::new();

    // 1. Target selector rows (only when 2+ targets are configured).
    if targets.len() >= 2 {
        let usable_targets: Vec<&(String, ForwardTarget)> = targets
            .iter()
            .filter(|(name, _)| {
                CALLBACK_TARGET_PREFIX.len() + name.len() <= MAX_CALLBACK_DATA_BYTES
            })
            .collect();
        for chunk in usable_targets.chunks(TARGET_BUTTONS_PER_ROW) {
            rows.push(
                chunk
                    .iter()
                    .map(|(name, _)| {
                        let is_selected = selected_name.as_deref() == Some(name.as_str());
                        let label = if is_selected {
                            format!("✅ {name}")
                        } else {
                            name.clone()
                        };
                        InlineKeyboardButton::callback(
                            label,
                            format!("{CALLBACK_TARGET_PREFIX}{name}"),
                        )
                    })
                    .collect(),
            );
        }
    }

    // 2. Options & restore control row(s).
    let mut opt_buttons = Vec::new();
    if edit.has_spoilerable_media() {
        opt_buttons.push(InlineKeyboardButton::callback(
            crate::tr!(
                locale,
                "edit_before_forward.button_spoiler",
                state = if edit.effective_spoiler() {
                    &on_label
                } else {
                    &off_label
                }
            ),
            CALLBACK_ACTION_SPOILER,
        ));
    }
    opt_buttons.push(InlineKeyboardButton::callback(
        crate::tr!(
            locale,
            "edit_before_forward.button_silent",
            state = if edit.silent { &on_label } else { &off_label }
        ),
        CALLBACK_ACTION_SILENT,
    ));
    if edit.has_original_photos() {
        opt_buttons.push(InlineKeyboardButton::callback(
            crate::tr!(
                locale,
                "edit_before_forward.button_original",
                mode = original_mode_short_label(locale, edit.original_file_mode)
            ),
            CALLBACK_ACTION_ORIGINAL,
        ));
    }
    if !opt_buttons.is_empty() {
        rows.push(opt_buttons);
    }
    if !edit.original_caption.is_empty() {
        rows.push(vec![InlineKeyboardButton::callback(
            crate::tr!(locale, "edit_before_forward.button_restore"),
            CALLBACK_ACTION_RESTORE,
        )]);
    }

    // 3. Template rows (sorted, paginated at TEMPLATES_PER_PAGE).
    let mut names: Vec<&String> = chat_data
        .template
        .keys()
        .filter(|name| CALLBACK_TEMPLATE_PREFIX.len() + name.len() <= MAX_CALLBACK_DATA_BYTES)
        .collect();
    names.sort();
    if !names.is_empty() {
        let total_pages = names.len().div_ceil(TEMPLATES_PER_PAGE);
        let page = edit.template_page.min(total_pages - 1);
        let start = page * TEMPLATES_PER_PAGE;
        let end = (start + TEMPLATES_PER_PAGE).min(names.len());
        for chunk in names[start..end].chunks(TEMPLATE_BUTTONS_PER_ROW) {
            rows.push(
                chunk
                    .iter()
                    .map(|name| {
                        let label = if edit.template == **name {
                            format!("✓ {name}")
                        } else {
                            (*name).clone()
                        };
                        InlineKeyboardButton::callback(
                            label,
                            format!("{CALLBACK_TEMPLATE_PREFIX}{name}"),
                        )
                    })
                    .collect(),
            );
        }
        if total_pages > 1 {
            let prev_page = if page == 0 { total_pages - 1 } else { page - 1 };
            let next_page = (page + 1) % total_pages;
            rows.push(vec![
                InlineKeyboardButton::callback(
                    "◀️",
                    format!("{CALLBACK_TEMPLATE_PAGE_PREFIX}{prev_page}"),
                ),
                InlineKeyboardButton::callback(
                    format!("{}/{total_pages}", page + 1),
                    format!("{CALLBACK_TEMPLATE_PAGE_PREFIX}{page}"),
                ),
                InlineKeyboardButton::callback(
                    "▶️",
                    format!("{CALLBACK_TEMPLATE_PAGE_PREFIX}{next_page}"),
                ),
            ]);
        }
    }

    // 4. Final confirm / skip action row (always pinned at the bottom).
    let confirm_label = match selected_name.as_deref() {
        Some(name) if targets.len() > 1 || name != DEFAULT_TARGET_NAME => {
            crate::tr!(
                locale,
                "edit_before_forward.button_confirm_target",
                target = name
            )
        }
        _ => crate::tr!(locale, "edit_before_forward.button_confirm"),
    };
    rows.push(vec![
        InlineKeyboardButton::callback(confirm_label, CALLBACK_FORWARD),
        InlineKeyboardButton::callback(
            crate::tr!(locale, "edit_before_forward.button_skip"),
            CALLBACK_SKIP,
        ),
    ]);

    (lines.join("\n"), InlineKeyboardMarkup::new(rows))
}

/// Extracts remote original photo descriptors from delivered media snapshots.
fn collect_original_docs(sent_items: &[SentMediaItem]) -> Vec<OriginalDocItem> {
    sent_items
        .iter()
        .filter(|item| item.kind == CachedMediaKind::Photo && is_http_url(&item.source_url))
        .map(|item| OriginalDocItem {
            url: item.source_url.clone(),
            fallback_url: item.fallback_url.clone(),
        })
        .collect()
}

/// Builds a `Task::ForwardMedia` from `sent_items` using Telegram `file_id`s
/// with the requested spoiler flag (optionally filtering out photos when
/// `Replace` mode sends photos separately as lossless documents).
#[allow(clippy::too_many_arguments)]
fn build_forward_media_task(
    target: &ForwardTarget,
    disable_notification: bool,
    caption: String,
    source_url: String,
    sent_items: &[SentMediaItem],
    spoiler: bool,
    skip_photos: bool,
    originals_after: Option<Vec<OriginalDocItem>>,
    notify_chat_id: Option<i64>,
    notify_message_id: Option<i64>,
    locale: Option<Locale>,
) -> Option<Task> {
    let items: Vec<MediaItemPayload> = sent_items
        .iter()
        .filter(|item| !skip_photos || item.kind != CachedMediaKind::Photo)
        .filter(|item| !item.file_id.is_empty())
        .map(|item| {
            if item.is_document {
                MediaItemPayload::Document {
                    media: MediaRef::FileId(item.file_id.clone()),
                }
            } else {
                match item.kind {
                    CachedMediaKind::Photo => MediaItemPayload::Photo {
                        media: MediaRef::FileId(item.file_id.clone()),
                        has_spoiler: spoiler,
                        fallback_url: None,
                    },
                    CachedMediaKind::Video => MediaItemPayload::Video {
                        media: MediaRef::FileId(item.file_id.clone()),
                        has_spoiler: spoiler,
                        thumbnail: None,
                        fallback_url: None,
                    },
                    CachedMediaKind::Animation => MediaItemPayload::Animation {
                        media: MediaRef::FileId(item.file_id.clone()),
                        has_spoiler: spoiler,
                    },
                }
            }
        })
        .collect();
    if items.is_empty() {
        return None;
    }
    let is_single_animation =
        items.len() == 1 && matches!(items[0], MediaItemPayload::Animation { .. });
    let media_batches = if is_single_animation {
        vec![items]
    } else {
        // Documents cannot be mixed with photos/videos inside one
        // sendMediaGroup, so isolate document items into their own batches.
        let mut standard = Vec::new();
        let mut docs = Vec::new();
        for item in items {
            match item {
                MediaItemPayload::Document { .. } => docs.push(vec![item]),
                MediaItemPayload::Animation { media, has_spoiler } => {
                    standard.push(MediaItemPayload::Video {
                        media,
                        has_spoiler,
                        thumbnail: None,
                        fallback_url: None,
                    });
                }
                other => standard.push(other),
            }
        }
        let mut batches = chunk_media_items(photos_first(standard));
        batches.extend(docs);
        batches
    };
    Some(Task::ForwardMedia {
        to_chat_id: target.chat_id,
        thread_id: target.thread_id,
        disable_notification,
        caption,
        source_url,
        media_batches,
        batch_index: 0,
        is_single_animation,
        originals_after,
        notify_chat_id,
        notify_message_id,
        locale,
    })
}

/// Builds the concrete forwarding [`Task`] for a confirmed edit-before-forward
/// prompt, selecting between fast `copyMessages`, `file_id` spoiler-override
/// `ForwardMedia`, and lossless `ForwardOriginals`.
pub(crate) fn build_forward_task_from_edit(
    target: &ForwardTarget,
    edit: &EditMessage,
    notify_chat_id: Option<i64>,
    notify_message_id: Option<i64>,
    locale: Locale,
) -> Task {
    let originals = collect_original_docs(&edit.sent_items);
    let effective_mode = if originals.is_empty() {
        OriginalFileMode::Off
    } else {
        edit.original_file_mode
    };
    let effective_spoiler = edit.effective_spoiler();
    let caption = if !edit.current_caption.is_empty() {
        edit.current_caption.clone()
    } else {
        edit.original_caption.clone()
    };

    if effective_mode == OriginalFileMode::Replace {
        if let Some(mixed_task) = build_forward_media_task(
            target,
            edit.silent,
            caption.clone(),
            edit.url.clone(),
            &edit.sent_items,
            effective_spoiler,
            true,
            Some(originals.clone()),
            notify_chat_id,
            notify_message_id,
            Some(locale),
        ) {
            return mixed_task;
        }
        return Task::ForwardOriginals {
            to_chat_id: target.chat_id,
            thread_id: target.thread_id,
            disable_notification: edit.silent,
            caption: (!caption.is_empty()).then_some(caption),
            source_url: edit.url.clone(),
            items: originals,
            item_offset: 0,
            notify_chat_id,
            notify_message_id,
            locale: Some(locale),
        };
    }

    let originals_after = (effective_mode == OriginalFileMode::Attach).then_some(originals);
    if edit.spoiler_changed()
        && edit.has_spoilerable_media()
        && let Some(media_task) = build_forward_media_task(
            target,
            edit.silent,
            caption,
            edit.url.clone(),
            &edit.sent_items,
            effective_spoiler,
            false,
            originals_after.clone(),
            notify_chat_id,
            notify_message_id,
            Some(locale),
        )
    {
        return media_task;
    }

    Task::ForwardMessages {
        from_chat_id: edit.chat_id,
        to_chat_id: target.chat_id,
        thread_id: target.thread_id,
        disable_notification: edit.silent,
        message_ids: edit.forward_message_ids.clone(),
        forward_offset: 0,
        originals_after,
        source_url: Some(edit.url.clone()),
        notify_chat_id,
        notify_message_id,
        locale: Some(locale),
    }
}

/// Builds the auto-forward [`Task`] when `edit_before_forward` is disabled.
#[allow(clippy::too_many_arguments)]
fn build_auto_forward_task(
    chat_id: i64,
    target: &ForwardTarget,
    disable_notification: bool,
    original_file_mode: OriginalFileMode,
    sensitive: bool,
    source_url: &str,
    outcome: &SendOutcome,
    notify_chat_id: Option<i64>,
    notify_message_id: Option<i64>,
    locale: Locale,
) -> Task {
    let originals = collect_original_docs(&outcome.sent_items);
    let effective_mode = if originals.is_empty() {
        OriginalFileMode::Off
    } else {
        original_file_mode
    };
    if effective_mode == OriginalFileMode::Replace {
        if let Some(mixed_task) = build_forward_media_task(
            target,
            disable_notification,
            outcome.rendered_caption.clone(),
            source_url.to_string(),
            &outcome.sent_items,
            sensitive,
            true,
            Some(originals.clone()),
            notify_chat_id,
            notify_message_id,
            Some(locale),
        ) {
            return mixed_task;
        }
        return Task::ForwardOriginals {
            to_chat_id: target.chat_id,
            thread_id: target.thread_id,
            disable_notification,
            caption: (!outcome.rendered_caption.is_empty())
                .then_some(outcome.rendered_caption.clone()),
            source_url: source_url.to_string(),
            items: originals,
            item_offset: 0,
            notify_chat_id,
            notify_message_id,
            locale: Some(locale),
        };
    }
    Task::ForwardMessages {
        from_chat_id: chat_id,
        to_chat_id: target.chat_id,
        thread_id: target.thread_id,
        disable_notification,
        message_ids: outcome.message_ids.clone(),
        forward_offset: 0,
        originals_after: (effective_mode == OriginalFileMode::Attach).then_some(originals),
        source_url: Some(source_url.to_string()),
        notify_chat_id,
        notify_message_id,
        locale: Some(locale),
    }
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
/// forward to the configured target (with retry/queue handling).
pub(crate) async fn post_send_actions(ctx: &AppContext<'_>, task: &Task, outcome: SendOutcome) {
    let Some(meta) = task.send_meta() else {
        return;
    };
    let chat_id = meta.chat_id;
    let reply_to = meta.reply_to_message_id;
    let source_url = &meta.source_url;
    let edit_before_forward = meta.edit_before_forward;
    let notify_chat_id = meta.notify_chat_id;
    let notify_message_id = meta.notify_message_id;
    let locale = resolve_background_locale(ctx, Some(chat_id), meta.locale).await;

    if let Some((shown, total)) = meta.page_truncation {
        let hint = crate::handlers::page_select::next_page_hint(shown, total);
        let notice = crate::tr!(
            locale,
            "pages.truncated",
            shown = shown,
            total = total,
            hint = hint
        );
        let _ =
            crate::handlers::reply(ctx.sender, chat_id, MessageId(reply_to as i32), notice).await;
    }

    if edit_before_forward {
        let chat_data = ctx.chat_store.get(chat_id).await;
        let (target_name, route_reason) = match &meta.forward_target_name {
            Some(name) => (Some(name.clone()), meta.forward_route_reason.clone()),
            None => match chat_data.resolve_route(&meta.site_id, meta.sensitive) {
                Some((name, _, matched)) => (Some(name), Some(matched.code())),
                None => (None, None),
            },
        };
        let message_count = outcome.message_ids.len();
        let prompt_reply_to = outcome.message_ids.first().copied().unwrap_or(reply_to);
        let edit_record = EditMessage {
            url: source_url.clone(),
            chat_id,
            forward_message_ids: outcome.message_ids,
            template: String::new(),
            created_at: unix_now(),
            locale: Some(locale),
            site_id: meta.site_id.clone(),
            target_name,
            route_reason,
            original_caption: outcome.rendered_caption.clone(),
            current_caption: outcome.rendered_caption,
            original_sensitive: meta.sensitive,
            spoiler_override: None,
            silent: meta.silent_forward,
            original_file_mode: meta.original_file_mode,
            sent_items: outcome.sent_items,
            template_page: 0,
        };
        let (text, keyboard) = render_edit_card(
            locale,
            ctx.config.edit_message_ttl,
            &chat_data,
            &edit_record,
        );
        // Reply to this post's own first media message rather than the user's
        // link message: one message carrying several links opens several
        // prompts, and replying them all to that one message made each
        // indistinguishable from the others. The media message is the thing
        // the prompt actually edits and forwards.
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
                    "edit-before-forward prompt {prompt_id} opened for {message_count} message(s) [key={key}] chat={chat_id}",
                );
                let saved = ctx
                    .chat_store
                    .insert_edit_message(chat_id, prompt_id, edit_record)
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

    let resolved_target = meta.forward_target.clone().or_else(|| {
        meta.forward_channel_id.map(|chat_id| ForwardTarget {
            chat_id,
            thread_id: None,
            title: None,
        })
    });
    if let Some(target) = resolved_target {
        let count = outcome.message_ids.len();
        let key = log_key(source_url);
        let forward_task = build_auto_forward_task(
            chat_id,
            &target,
            meta.silent_forward,
            meta.original_file_mode,
            meta.sensitive,
            source_url,
            &outcome,
            notify_chat_id,
            notify_message_id,
            locale,
        );
        match execute_forward_task(ctx, &forward_task).await {
            Ok(()) => {
                log::info!(
                    "forwarded {count} message(s) chat={chat_id} channel={} thread={:?} [key={key}]",
                    target.chat_id,
                    target.thread_id
                );
            }
            Err(SendError::Retryable {
                delay_seconds,
                task,
            }) => {
                if enqueue_retry(ctx, &task, delay_seconds).await {
                    log::warn!(
                        "auto-forward queued for retry in {delay_seconds:.1}s chat={chat_id} channel={} [key={key}]",
                        target.chat_id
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
                    "auto-forward failed permanently chat={chat_id} channel={} [key={key}]: {}",
                    target.chat_id,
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
            let outcome = send_media_or_animation(ctx, &task).await?;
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
            post_send_actions(ctx, &task, outcome).await;
            settle_task(ctx, &task, Settled::Sent).await;
            Ok(())
        }
        Task::ForwardMessages { to_chat_id, .. }
        | Task::ForwardMedia { to_chat_id, .. }
        | Task::ForwardOriginals { to_chat_id, .. } => {
            // The forward *is* the side effect here, so gate on lease ownership
            // to prevent duplicate posts on re-lease.
            if !crate::queue::lease_still_held().await {
                log::warn!(
                    "queue: row re-leased before the forward channel={to_chat_id}; leaving it to the new holder"
                );
                return Ok(());
            }
            execute_forward_task(ctx, &task)
                .await
                .map_err(QueueError::from)?;
            log::info!("forwarded task via retry channel={to_chat_id}");
            Ok(())
        }
    }
}

async fn send_media_or_animation(
    ctx: &AppContext<'_>,
    task: &Task,
) -> Result<SendOutcome, SendError> {
    match task {
        Task::SendMediaSequence { .. } => send_media_sequence(ctx, task).await,
        Task::SendAnimation { .. } => send_animation(ctx, task).await,
        Task::ForwardMessages { .. }
        | Task::ForwardMedia { .. }
        | Task::ForwardOriginals { .. } => unreachable!(),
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
    if payload.get("from_cache").and_then(|v| v.as_bool()) == Some(true) {
        return true;
    }
    payload
        .get("cache_data")
        .and_then(|data| data.get("media"))
        .and_then(|media| media.as_array())
        .is_some_and(|media| {
            media.iter().any(|item| {
                item.get("file_id")
                    .and_then(|id| id.as_str())
                    .is_some_and(|id| !id.is_empty())
            })
        })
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
        settle_task(ctx, task, Settled::Failed { reason: &message }).await;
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

    fn outcome_ids(ids: Vec<i64>) -> SendOutcome {
        SendOutcome {
            message_ids: ids,
            sent_items: Vec::new(),
            rendered_caption: String::new(),
        }
    }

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
            sent_items: vec![],
        }
    }

    #[test]
    fn edit_card_lists_templates_sorted_and_paginates_compactly() {
        let mut chat = ChatData {
            template: ["z", "a", "m", "q", "b", "y"]
                .into_iter()
                .map(|name| (name.to_string(), "[]".to_string()))
                .collect(),
            ..ChatData::default()
        };
        let edit = EditMessage::default();
        let (_, kb) = render_edit_card(Locale::En, Duration::from_secs(3600), &chat, &edit);
        let template_labels: Vec<String> = kb
            .inline_keyboard
            .iter()
            .flatten()
            .filter(|b| {
                matches!(&b.kind, teloxide::types::InlineKeyboardButtonKind::CallbackData(d) if d.starts_with(CALLBACK_TEMPLATE_PREFIX))
            })
            .map(|button| button.text.clone())
            .collect();
        assert_eq!(template_labels, ["a", "b", "m", "q", "y", "z"]);

        // 200 templates paginate to TEMPLATES_PER_PAGE per page with pager row, well below 100 buttons.
        chat.template = (0..200)
            .map(|i| (format!("t{i:03}"), "[]".to_string()))
            .collect();
        let (_, keyboard) = render_edit_card(Locale::En, Duration::from_secs(3600), &chat, &edit);
        let buttons: usize = keyboard.inline_keyboard.iter().map(Vec::len).sum();
        assert!(
            buttons <= 100,
            "a keyboard Telegram rejects would lose the prompt: {buttons}"
        );
        let tpl_buttons = keyboard
            .inline_keyboard
            .iter()
            .flatten()
            .filter(|b| {
                matches!(&b.kind, teloxide::types::InlineKeyboardButtonKind::CallbackData(d) if d.starts_with(CALLBACK_TEMPLATE_PREFIX))
            })
            .count();
        assert_eq!(tpl_buttons, TEMPLATES_PER_PAGE);
        assert_eq!(keyboard.inline_keyboard.last().unwrap().len(), 2);
    }

    #[test]
    fn edit_card_omits_template_names_that_exceed_callback_data() {
        let mut chat = ChatData {
            template: [("x".repeat(55), "[]".to_string())].into_iter().collect(),
            ..ChatData::default()
        };
        let edit = EditMessage::default();
        let (_, allowed_markup) =
            render_edit_card(Locale::En, Duration::from_secs(3600), &chat, &edit);
        let allowed_tpls = allowed_markup
            .inline_keyboard
            .iter()
            .flatten()
            .filter(|b| {
                matches!(&b.kind, teloxide::types::InlineKeyboardButtonKind::CallbackData(d) if d.starts_with(CALLBACK_TEMPLATE_PREFIX))
            })
            .count();
        assert_eq!(allowed_tpls, 1);

        chat.template = [("x".repeat(56), "[]".to_string())].into_iter().collect();
        let (_, rejected_markup) =
            render_edit_card(Locale::En, Duration::from_secs(3600), &chat, &edit);
        let rejected_tpls = rejected_markup
            .inline_keyboard
            .iter()
            .flatten()
            .filter(|b| {
                matches!(&b.kind, teloxide::types::InlineKeyboardButtonKind::CallbackData(d) if d.starts_with(CALLBACK_TEMPLATE_PREFIX))
            })
            .count();
        assert_eq!(rejected_tpls, 0);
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
    async fn keep_alive_release_drops_all_distinct_matching_dirs_without_dropping_duplicates() {
        let dir_a = tempfile::tempdir().unwrap();
        let file_a = dir_a.path().join("clip_a.mp4");
        std::fs::write(&file_a, b"a").unwrap();
        let path_a = dir_a.path().to_path_buf();

        let dir_b = tempfile::tempdir().unwrap();
        let file_b = dir_b.path().join("clip_b.mp4");
        std::fs::write(&file_b, b"b").unwrap();
        let path_b = dir_b.path().to_path_buf();

        let dir_c = tempfile::tempdir().unwrap();
        let path_c = dir_c.path().to_path_buf();

        let task = Task::SendMediaSequence {
            meta: default_meta("cap"),
            media_batches: vec![vec![
                MediaItemPayload::Video {
                    media: MediaRef::Source(file_a.to_str().unwrap().into()),
                    has_spoiler: false,
                    thumbnail: None,
                    fallback_url: None,
                },
                MediaItemPayload::Video {
                    media: MediaRef::Source(file_b.to_str().unwrap().into()),
                    has_spoiler: false,
                    thumbnail: None,
                    fallback_url: None,
                },
            ]],
            batch_index: 0,
            sent_message_ids: vec![],
            sent_items: vec![],
        };

        let sender = MockSender::empty();
        let stores = TestStores::new();
        let ctx = stores.ctx(&sender);
        let arc_a = Arc::new(dir_a);
        ctx.keep_alive.push(Arc::clone(&arc_a));
        ctx.keep_alive.push(arc_a);
        ctx.keep_alive.push(Arc::new(dir_b));
        ctx.keep_alive.push(Arc::new(dir_c));

        settle_task(&ctx, &task, Settled::Sent).await;

        assert_eq!(
            ctx.keep_alive.count_path(&path_a),
            1,
            "shared dir_a keeps its second pipeline holder"
        );
        assert_eq!(
            ctx.keep_alive.count_path(&path_b),
            0,
            "distinct matching dir_b must also be released in the same settle"
        );
        assert!(!path_b.exists(), "dir_b must be removed from disk");
        assert_eq!(
            ctx.keep_alive.count_path(&path_c),
            1,
            "unrelated dir_c must stay untouched"
        );

        // Second settle drops the remaining shared holder for dir_a.
        settle_task(&ctx, &task, Settled::Sent).await;
        assert_eq!(ctx.keep_alive.count_path(&path_a), 0);
        assert!(!path_a.exists(), "dir_a must be removed after last holder");
        assert_eq!(ctx.keep_alive.count_path(&path_c), 1);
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

        post_send_actions(&ctx, &task, outcome_ids(vec![10, 11])).await;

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

        post_send_actions(&ctx, &task, outcome_ids(vec![10, 11])).await;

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

        post_send_actions(&ctx, &task, outcome_ids(vec![10, 11])).await;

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

        post_send_actions(&ctx, &task, outcome_ids(vec![10, 11])).await;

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
            sent_items: vec![],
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
            meta.from_cache = true;
        }
        let stale_file_id_err = "Bad Request: wrong file identifier/HTTP URL specified";
        settle_task(
            &ctx,
            &cached_task,
            Settled::Failed {
                reason: stale_file_id_err,
            },
        )
        .await;
        let degraded = stores
            .link_cache()
            .get("bsky:did:plc:abc123/3abc", Duration::from_secs(3600))
            .await
            .unwrap();
        assert!(degraded.media[0].file_id.is_empty());

        settle_task(
            &ctx,
            &cached_task,
            Settled::Failed {
                reason: stale_file_id_err,
            },
        )
        .await;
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

        let stale_err = "Bad Request: wrong file identifier/HTTP URL specified";
        settle_task(&ctx, &task, Settled::Failed { reason: stale_err }).await;

        let entry = stores
            .link_cache()
            .get("twitter:1", Duration::from_secs(3600))
            .await
            .expect("a failed cached send must not drop the entry outright");
        assert_eq!(entry.media.len(), 1);
        assert!(entry.media[0].file_id.is_empty(), "the stale id must go");
        assert_eq!(entry.media[0].url, "https://pbs.twimg.com/media/photo.jpg");
        assert_eq!(entry.caption, "cap", "the text is still good");

        settle_task(&ctx, &task, Settled::Failed { reason: stale_err }).await;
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
    async fn settled_failed_preserves_cache_on_unrelated_errors_and_fresh_subset_fetches() {
        let sender = MockSender::empty();
        let stores = TestStores::new();
        let ctx = stores.ctx(&sender);
        let cached_task = cached_sequence_task();
        stores.link_cache().put("twitter:1", &cached_photo()).await;

        // 1. Unrelated permanent errors (blocked user, chat not found, entity
        //    parse, post-connect timeout, retry exhaustion) must NOT degrade
        //    or evict a healthy shared LinkCache entry.
        for reason in [
            "Forbidden: bot was blocked by the user",
            "Bad Request: chat not found",
            "Bad Request: can't parse entities: Can't find end of the entity",
            super::super::error::POST_CONNECT_TIMEOUT_MESSAGE,
            "task failed after 2 retries",
        ] {
            settle_task(&ctx, &cached_task, Settled::Failed { reason }).await;
            let entry = stores
                .link_cache()
                .get("twitter:1", Duration::from_secs(3600))
                .await
                .expect("healthy shared cache entry must not be evicted");
            assert_eq!(
                entry.media[0].file_id, "AgAC-file-id",
                "healthy file_id must not be degraded for unrelated error: {reason}"
            );
        }

        // 2. A fresh `PagePlan::Subset` fetch (`from_cache: false`, `Source`
        //    items, non-empty empty-`file_id` snapshot) failing even with a
        //    media error must NOT invalidate an existing shared cache entry.
        let mut fresh_snapshot = cached_photo();
        fresh_snapshot.media[0].file_id.clear();
        let mut subset_meta = default_meta("cap");
        subset_meta.cache_data = Some(fresh_snapshot);
        subset_meta.selected_indices = Some(vec![0]);
        subset_meta.from_cache = false;
        let fresh_subset_task = Task::SendMediaSequence {
            meta: subset_meta,
            media_batches: vec![vec![photo_item(
                "https://pbs.twimg.com/media/photo.jpg",
                false,
                false,
            )]],
            batch_index: 0,
            sent_message_ids: vec![],
            sent_items: vec![],
        };
        assert!(!fresh_subset_task.is_cached_send());
        settle_task(
            &ctx,
            &fresh_subset_task,
            Settled::Failed {
                reason: "media fetch failed",
            },
        )
        .await;
        let entry = stores
            .link_cache()
            .get("twitter:1", Duration::from_secs(3600))
            .await
            .expect("fresh subset fetch failure must not evict shared cache");
        assert_eq!(
            entry.media[0].file_id, "AgAC-file-id",
            "fresh subset fetch failure must not degrade shared cache"
        );
    }

    #[tokio::test]
    async fn full_send_restores_original_source_order_in_link_cache() {
        let sender = MockSender::empty();
        let stores = TestStores::new();
        let ctx = stores.ctx(&sender);

        let mut snapshot = cached_photo();
        snapshot.url = "https://x.com/u/status/555".into();
        snapshot.media.clear();

        // Source order is [Video0, Photo1]; Task::from_items sends [Photo1, Video0].
        let task = Task::from_items(
            super::super::Delivery::default(),
            snapshot.url.clone(),
            "cap".into(),
            vec![
                MediaItemPayload::Video {
                    media: MediaRef::Source("https://video.twimg.com/v0.mp4".into()),
                    has_spoiler: false,
                    thumbnail: None,
                    fallback_url: None,
                },
                photo_item("https://pbs.twimg.com/media/p1.jpg", false, false),
            ],
            Some(snapshot),
        );
        assert_eq!(task.send_meta().unwrap().source_order, Some(vec![1, 0]));

        // `send_media_sequence` collects file_ids in delivery order: [Photo1, Video0].
        cache_sent_task(
            &ctx,
            &task,
            vec![
                CachedMedia::new(
                    CachedMediaKind::Photo,
                    "fid-photo-1",
                    "https://pbs.twimg.com/media/p1.jpg",
                ),
                CachedMedia::new(
                    CachedMediaKind::Video,
                    "fid-video-0",
                    "https://video.twimg.com/v0.mp4",
                ),
            ],
        )
        .await;

        let persisted = stores
            .link_cache()
            .get("twitter:555", Duration::from_secs(3600))
            .await
            .expect("full send must persist to link cache");
        assert_eq!(persisted.media.len(), 2);
        assert_eq!(persisted.media[0].kind, CachedMediaKind::Video);
        assert_eq!(persisted.media[0].file_id, "fid-video-0");
        assert_eq!(persisted.media[1].kind, CachedMediaKind::Photo);
        assert_eq!(persisted.media[1].file_id, "fid-photo-1");
    }

    #[tokio::test]
    async fn post_send_edit_prompt_paginates_templates_rolls_back_and_handles_open_failure() {
        // 1. Over TEMPLATES_PER_PAGE shows pager buttons in the keyboard.
        let sender = MockSender::ok(vec![Outcome::MessageOk]);
        let stores = TestStores::new();
        stores
            .chat_store()
            .update(1, |data| {
                for i in 0..(TEMPLATES_PER_PAGE + 3) {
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
        post_send_actions(&ctx, &task, outcome_ids(vec![10])).await;
        let markup = sender.markups()[0].clone().expect("keyboard attached");
        assert!(
            markup
                .inline_keyboard
                .iter()
                .flatten()
                .any(|b| b.text == "1/2"),
            "{markup:?}"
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
        post_send_actions(&rollback_ctx, &rollback_task, outcome_ids(vec![10])).await;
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
        post_send_actions(&open_ctx, &task, outcome_ids(vec![10])).await;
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

    #[test]
    fn build_forward_task_selects_copy_media_or_originals_by_options() {
        let target = ForwardTarget {
            chat_id: -1009,
            thread_id: Some(77),
            title: Some("Art".into()),
        };
        let photo = SentMediaItem {
            message_id: 10,
            kind: CachedMediaKind::Photo,
            file_id: "AgAC-p1".into(),
            source_url: "https://i.pximg.net/img-original/1_p0.png".into(),
            fallback_url: Some("https://i.pximg.net/img-master/1_p0.jpg".into()),
            is_document: false,
        };
        let video = SentMediaItem {
            message_id: 11,
            kind: CachedMediaKind::Video,
            file_id: "BAAC-v1".into(),
            source_url: "https://video.twimg.com/v.mp4".into(),
            fallback_url: None,
            is_document: false,
        };
        let base_edit = EditMessage {
            url: "https://www.pixiv.net/artworks/1".into(),
            chat_id: 1,
            forward_message_ids: vec![10],
            original_caption: "orig".into(),
            current_caption: "edited".into(),
            original_sensitive: false,
            silent: true,
            sent_items: vec![photo.clone()],
            ..EditMessage::default()
        };

        // 1. Default Off + unchanged spoiler → fast copyMessages with thread_id + silent.
        let t1 = build_forward_task_from_edit(&target, &base_edit, Some(1), Some(2), Locale::En);
        assert!(matches!(
            t1,
            Task::ForwardMessages {
                to_chat_id: -1009,
                thread_id: Some(77),
                disable_notification: true,
                originals_after: None,
                ..
            }
        ));

        // 2. Attach + unchanged spoiler → copyMessages with originals_after populated.
        let mut attach_edit = base_edit.clone();
        attach_edit.original_file_mode = OriginalFileMode::Attach;
        let t2 = build_forward_task_from_edit(&target, &attach_edit, Some(1), Some(2), Locale::En);
        assert!(matches!(
            t2,
            Task::ForwardMessages {
                originals_after: Some(ref items),
                ..
            } if items.len() == 1 && items[0].url == photo.source_url
        ));

        // 3. Replace on pure photo post → ForwardOriginals carrying edited caption.
        let mut replace_edit = base_edit.clone();
        replace_edit.original_file_mode = OriginalFileMode::Replace;
        let t3 = build_forward_task_from_edit(&target, &replace_edit, Some(1), Some(2), Locale::En);
        assert!(matches!(
            t3,
            Task::ForwardOriginals {
                to_chat_id: -1009,
                thread_id: Some(77),
                disable_notification: true,
                caption: Some(ref cap),
                ref items,
                ..
            } if cap == "edited" && items.len() == 1
        ));

        // 4. Replace on mixed photo + video post → ForwardMedia for video + originals_after for photo.
        let mut mixed_edit = replace_edit.clone();
        mixed_edit.sent_items = vec![photo.clone(), video];
        let t4 = build_forward_task_from_edit(&target, &mixed_edit, Some(1), Some(2), Locale::En);
        assert!(matches!(
            t4,
            Task::ForwardMedia {
                ref media_batches,
                originals_after: Some(ref origs),
                ..
            } if media_batches.len() == 1 && media_batches[0].len() == 1 && origs.len() == 1
        ));

        // 5. Spoiler toggled → ForwardMedia by file_id with has_spoiler = true.
        let mut spoiler_edit = base_edit;
        spoiler_edit.spoiler_override = Some(true);
        let t5 = build_forward_task_from_edit(&target, &spoiler_edit, Some(1), Some(2), Locale::En);
        assert!(matches!(
            t5,
            Task::ForwardMedia {
                ref caption,
                ref media_batches,
                ..
            } if caption == "edited"
                && matches!(
                    media_batches[0][0],
                    MediaItemPayload::Photo {
                        media: MediaRef::FileId(ref id),
                        has_spoiler: true,
                        ..
                    } if id == "AgAC-p1"
                )
        ));
    }

    #[tokio::test]
    async fn partial_cache_merge_preserves_full_page_list_and_merges_file_ids_by_index() {
        let sender = MockSender::empty();
        let stores = TestStores::new();
        let ctx = stores.ctx(&sender);

        // 4-page Pixiv post with degraded placeholders (fresh fetch, Strategy A).
        let mut full = cached_photo();
        full.url = "https://www.pixiv.net/artworks/777".into();
        full.media = (0..4)
            .map(|i| {
                CachedMedia::new(
                    CachedMediaKind::Photo,
                    "",
                    format!("https://i.pximg.net/img-original/777_p{i}.png"),
                )
            })
            .collect();

        // First partial send: pages 1-2 (indices 0, 1).
        let mut meta1 = default_meta("cap");
        meta1.source_url = full.url.clone();
        meta1.cache_data = Some(full.clone());
        meta1.selected_indices = Some(vec![0, 1]);
        let task1 = Task::SendMediaSequence {
            meta: meta1,
            media_batches: vec![vec![
                photo_item("https://i.pximg.net/img-original/777_p0.png", false, false),
                photo_item("https://i.pximg.net/img-original/777_p1.png", false, false),
            ]],
            batch_index: 0,
            sent_message_ids: vec![],
            sent_items: vec![],
        };
        cache_sent_task(
            &ctx,
            &task1,
            vec![
                CachedMedia::new(
                    CachedMediaKind::Photo,
                    "fid-0",
                    "https://i.pximg.net/img-original/777_p0.png",
                ),
                CachedMedia::new(
                    CachedMediaKind::Photo,
                    "fid-1",
                    "https://i.pximg.net/img-original/777_p1.png",
                ),
            ],
        )
        .await;

        let after1 = stores
            .link_cache()
            .get("pixiv:777", Duration::from_secs(3600))
            .await
            .expect("full 4-page entry must be persisted");
        assert_eq!(after1.media.len(), 4);
        assert_eq!(after1.media[0].file_id, "fid-0");
        assert_eq!(after1.media[1].file_id, "fid-1");
        assert!(after1.media[2].is_degraded());
        assert!(after1.media[3].is_degraded());

        // Second partial send: pages 3-4 (indices 2, 3) merges into existing entry.
        let mut meta2 = default_meta("cap");
        meta2.source_url = full.url.clone();
        meta2.cache_data = Some(after1);
        meta2.selected_indices = Some(vec![2, 3]);
        let task2 = Task::SendMediaSequence {
            meta: meta2,
            media_batches: vec![vec![
                photo_item("https://i.pximg.net/img-original/777_p2.png", false, false),
                photo_item("https://i.pximg.net/img-original/777_p3.png", false, false),
            ]],
            batch_index: 0,
            sent_message_ids: vec![],
            sent_items: vec![],
        };
        cache_sent_task(
            &ctx,
            &task2,
            vec![
                CachedMedia::new(
                    CachedMediaKind::Photo,
                    "fid-2",
                    "https://i.pximg.net/img-original/777_p2.png",
                ),
                CachedMedia::new(
                    CachedMediaKind::Photo,
                    "fid-3",
                    "https://i.pximg.net/img-original/777_p3.png",
                ),
            ],
        )
        .await;

        let after2 = stores
            .link_cache()
            .get("pixiv:777", Duration::from_secs(3600))
            .await
            .unwrap();
        let ids: Vec<&str> = after2.media.iter().map(|m| m.file_id.as_str()).collect();
        assert_eq!(ids, vec!["fid-0", "fid-1", "fid-2", "fid-3"]);

        // Separate truncation notice reply in post_send_actions.
        let notice_sender = MockSender::ok(vec![Outcome::MessageOk]);
        let notice_ctx = stores.ctx(&notice_sender);
        let mut trunc_meta = default_meta("cap");
        trunc_meta.page_truncation = Some((10, 32));
        let trunc_task = Task::SendMediaSequence {
            meta: trunc_meta,
            media_batches: vec![],
            batch_index: 0,
            sent_message_ids: vec![],
            sent_items: vec![],
        };
        post_send_actions(
            &notice_ctx,
            &trunc_task,
            SendOutcome {
                message_ids: vec![10],
                ..SendOutcome::default()
            },
        )
        .await;
        assert_eq!(notice_sender.messages().len(), 1);
        assert!(
            notice_sender.messages()[0].contains("1–10")
                && notice_sender.messages()[0].contains("32")
                && notice_sender.messages()[0].contains("#p11-20"),
            "{:?}",
            notice_sender.messages()
        );
    }

    #[tokio::test]
    async fn partial_cache_merge_preserves_existing_file_ids_and_urls_against_empty_slots() {
        let sender = MockSender::empty();
        let stores = TestStores::new();
        let ctx = stores.ctx(&sender);

        // Existing cache from #p1 send of a mixed [RemotePhoto, LocalVideo] post.
        let mut photo_slot = CachedMedia::new(
            CachedMediaKind::Photo,
            "fid-0",
            "https://cdn.example/p0.jpg",
        );
        photo_slot.fallback_url = Some("https://cdn.example/p0_small.jpg".into());
        let mut existing = cached_photo();
        existing.url = "https://x.com/u/status/888".into();
        existing.media = vec![photo_slot, CachedMedia::new(CachedMediaKind::Video, "", "")];
        stores.link_cache().put("twitter:888", &existing).await;

        // Fresh #p2 send arrives with an empty-file_id snapshot for slot 0 and
        // a newly uploaded local video file_id (with empty URL) for slot 1.
        let mut fresh_snap = existing.clone();
        fresh_snap.media[0].file_id.clear();
        fresh_snap.media[0].fallback_url = None;
        let mut meta = default_meta("cap");
        meta.source_url = existing.url.clone();
        meta.cache_data = Some(fresh_snap);
        meta.selected_indices = Some(vec![1]);
        let task = Task::SendMediaSequence {
            meta,
            media_batches: vec![vec![MediaItemPayload::Video {
                media: MediaRef::Source("/tmp/local.mp4".into()),
                has_spoiler: false,
                thumbnail: None,
                fallback_url: None,
            }]],
            batch_index: 0,
            sent_message_ids: vec![],
            sent_items: vec![],
        };
        cache_sent_task(
            &ctx,
            &task,
            vec![CachedMedia::new(CachedMediaKind::Video, "fid-1", "")],
        )
        .await;

        let merged = stores
            .link_cache()
            .get("twitter:888", Duration::from_secs(3600))
            .await
            .expect("merged entry must remain cached");
        assert_eq!(merged.media.len(), 2);
        assert_eq!(
            merged.media[0].file_id, "fid-0",
            "existing slot 0 file_id must be preserved"
        );
        assert_eq!(
            merged.media[0].url, "https://cdn.example/p0.jpg",
            "existing slot 0 url must be preserved"
        );
        assert_eq!(
            merged.media[0].fallback_url.as_deref(),
            Some("https://cdn.example/p0_small.jpg"),
            "existing slot 0 fallback_url must be preserved"
        );
        assert_eq!(
            merged.media[1].file_id, "fid-1",
            "slot 1 must gain its newly obtained file_id"
        );

        // Merging a newly obtained file_id with an empty URL into a degraded
        // remote slot must preserve the slot's existing HTTP(S) URL.
        let mut degraded = merged.clone();
        degraded.media[0].file_id.clear();
        stores.link_cache().put("twitter:888", &degraded).await;
        let mut meta_p1 = default_meta("cap");
        meta_p1.source_url = existing.url.clone();
        meta_p1.cache_data = Some(degraded);
        meta_p1.selected_indices = Some(vec![0]);
        let task_p1 = Task::SendMediaSequence {
            meta: meta_p1,
            media_batches: vec![vec![photo_item("https://cdn.example/p0.jpg", false, false)]],
            batch_index: 0,
            sent_message_ids: vec![],
            sent_items: vec![],
        };
        cache_sent_task(
            &ctx,
            &task_p1,
            vec![CachedMedia::new(
                CachedMediaKind::Photo,
                "fid-0-refreshed",
                "",
            )],
        )
        .await;

        let refreshed = stores
            .link_cache()
            .get("twitter:888", Duration::from_secs(3600))
            .await
            .unwrap();
        assert_eq!(refreshed.media[0].file_id, "fid-0-refreshed");
        assert_eq!(
            refreshed.media[0].url, "https://cdn.example/p0.jpg",
            "existing valid URL must never be overwritten with an empty one"
        );
        assert_eq!(refreshed.media[1].file_id, "fid-1");
    }
}
