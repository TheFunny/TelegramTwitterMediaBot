//! Task payloads and the send/forward executors, split by concern:
//! [`input_media`] builds Telegram input types from payloads, [`upload`] is
//! the download-and-reupload fallback (Telegram's own fetch of a media URL is
//! blocked by hotlink protection, so the bot downloads the file itself and
//! uploads it via multipart), [`post_send`] covers everything around a send
//! (cache write, keep-alive media, settlement, post-send actions, queue
//! entry points) and [`error`] holds the Bot API error policy. This module
//! keeps the payload types and the senders themselves.

mod error;
mod input_media;
mod post_send;
mod upload;

use crate::ctx::AppContext;
use crate::handlers::log_key;
use crate::i18n::Locale;
use crate::link_cache::{CachedMedia, CachedMediaKind, CachedPost};
use crate::media_sender::ForwardOptions;
use crate::state::{ForwardTarget, OriginalFileMode, SentMediaItem};
pub(crate) use error::classify_to_send_error;
pub use error::{
    Classification, SendError, classify_request_error, is_media_fetch_failure, is_size_error,
};
use input_media::{build_media_group, item_url};
use post_send::{cache_animation_send, cache_sent_task};
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::sync::LazyLock;
use teloxide::RequestError;
use teloxide::prelude::*;
use teloxide::types::{ChatId, InputMedia, MessageId};
use upload::{
    PreparedItem, PreparedMedia, forward_originals_batch, prepare_upload_item,
    send_batch_via_upload,
};

// The crate-facing API of this module lives in its submodules; re-export the
// parts other modules use so call sites stay `send::x`.
pub(crate) use post_send::{
    CALLBACK_ACTION_ORIGINAL, CALLBACK_ACTION_RESTORE, CALLBACK_ACTION_SILENT,
    CALLBACK_ACTION_SPOILER, CALLBACK_FORWARD, CALLBACK_SKIP, CALLBACK_TARGET_PREFIX,
    CALLBACK_TEMPLATE_PAGE_PREFIX, CALLBACK_TEMPLATE_PREFIX, KeepAliveRegistry,
    MAX_CALLBACK_DATA_BYTES, Settled, build_forward_task_from_edit, dead_letter_notify,
    edit_prompt_expired_text, enqueue_retry, handle_task, notify_failure, post_send_actions,
    render_edit_card, settle_task,
};

/// Total HTTP timeout for Bot API send/upload calls (`sendMediaGroup`,
/// `sendAnimation`, `sendDocument`, `copyMessages`, …). teloxide's default
/// client uses 17 s (sized for 10 s `getUpdates` long-polling), which is too
/// short for Telegram to fetch multi-photo/video URLs from Twitter/Pixiv or
/// accept a 50 MB multipart upload — causing the client to time out and retry
/// while Telegram still delivers the first request (duplicate media).
pub(crate) const SEND_REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);
const SEND_CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

fn build_send_client() -> reqwest::Client {
    let mut builder = teloxide::net::default_reqwest_settings()
        .connect_timeout(SEND_CONNECT_TIMEOUT)
        .timeout(SEND_REQUEST_TIMEOUT)
        .http2_adaptive_window(true);
    // Match `teloxide::net::client_from_env`: honour `TELOXIDE_PROXY`, treating
    // a blank value as unset (consistent with `Config::load` and `x-media`).
    if let Some(proxy) = std::env::var("TELOXIDE_PROXY")
        .ok()
        .filter(|s| !s.trim().is_empty())
    {
        builder = builder.proxy(reqwest::Proxy::all(&proxy).expect("invalid TELOXIDE_PROXY"));
    }
    builder
        .build()
        .expect("failed to build Telegram HTTP client")
}

/// One process-wide Bot for media sends, handlers and queue workers, configured
/// with [`SEND_REQUEST_TIMEOUT`] instead of teloxide's 17 s polling default.
/// Forced at startup in main so a missing token or invalid proxy fails fast
/// instead of on the first task.
pub static BOT: LazyLock<Bot> = LazyLock::new(|| Bot::from_env_with_client(build_send_client()));

/// Where an item's bytes come from. One `media: String` used to carry both
/// meanings with a `file_id: bool` beside it to say which — three copies of a
/// flag every reader had to re-check.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MediaRef {
    /// A media URL Telegram fetches itself, or a local path to upload.
    Source(String),
    /// A Telegram file id from the link cache: sent as-is, no fetch, no upload.
    FileId(String),
}

/// A queued retry persists this payload, so its wire shape is a contract with
/// the rows already on disk: `media` used to be a bare string with a
/// `file_id: bool` beside it, and a row in that older shape no longer parses —
/// the queue dead-letters it (`handle_task`'s "invalid task payload") and the
/// dead-letter path still names the post, so the one-time upgrade cost is a
/// retry that could not be resumed anyway.
#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MediaItemPayload {
    Photo {
        media: MediaRef,
        has_spoiler: bool,
        /// Smaller variant used when the primary media exceeds Telegram's
        /// size limits.
        #[serde(default)]
        fallback_url: Option<String>,
    },
    Video {
        media: MediaRef,
        has_spoiler: bool,
        thumbnail: Option<String>,
        #[serde(default)]
        fallback_url: Option<String>,
    },
    Animation {
        media: MediaRef,
        has_spoiler: bool,
    },
    /// Document payload used when re-sending an item that Telegram delivered as
    /// a document (e.g. >20:1 tall image) during spoiler-override forwarding.
    Document {
        media: MediaRef,
    },
}

impl MediaItemPayload {
    /// The item's media reference, whatever kind of item it is.
    pub(crate) fn media_ref(&self) -> &MediaRef {
        match self {
            MediaItemPayload::Photo { media, .. }
            | MediaItemPayload::Video { media, .. }
            | MediaItemPayload::Animation { media, .. }
            | MediaItemPayload::Document { media } => media,
        }
    }

    fn fallback_url(&self) -> Option<&str> {
        match self {
            MediaItemPayload::Photo { fallback_url, .. }
            | MediaItemPayload::Video { fallback_url, .. } => fallback_url.as_deref(),
            MediaItemPayload::Animation { .. } | MediaItemPayload::Document { .. } => None,
        }
    }

    /// The cover-frame URL for videos (used by the upload fallback, which
    /// otherwise drops the thumbnail the URL-send path applies).
    fn thumbnail_url(&self) -> Option<&str> {
        match self {
            MediaItemPayload::Video { thumbnail, .. } => thumbnail.as_deref(),
            MediaItemPayload::Photo { .. }
            | MediaItemPayload::Animation { .. }
            | MediaItemPayload::Document { .. } => None,
        }
    }
}

/// One lossless original photo queued for delivery as a Telegram `Document`.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct OriginalDocItem {
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_url: Option<String>,
}

/// Result of delivering a post to the originating chat: message ids, per-item
/// snapshots (for spoiler-override / original-file forwarding), and the final
/// rendered HTML caption attached to message 0.
#[derive(Clone, Debug, Default)]
pub struct SendOutcome {
    pub message_ids: Vec<i64>,
    pub sent_items: Vec<SentMediaItem>,
    pub rendered_caption: String,
}

/// Common delivery and caching metadata shared by [`Task::SendMediaSequence`]
/// and [`Task::SendAnimation`]. Flattened on the wire (`#[serde(flatten)]`) so
/// existing SQLite task rows keep the exact same JSON schema.
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct SendMeta {
    pub chat_id: i64,
    pub reply_to_message_id: i64,
    pub caption: String,
    pub source_url: String,
    pub edit_before_forward: bool,
    pub forward_channel_id: Option<i64>,
    /// Resolved named forward target (channel or forum topic).
    #[serde(default)]
    pub forward_target: Option<ForwardTarget>,
    /// Resolved target alias (for edit-card pre-selection).
    #[serde(default)]
    pub forward_target_name: Option<String>,
    /// Route match code (`"default"` / `"nsfw"` / `"site:pixiv"`).
    #[serde(default)]
    pub forward_route_reason: Option<String>,
    #[serde(default)]
    pub silent_forward: bool,
    #[serde(default)]
    pub original_file_mode: OriginalFileMode,
    #[serde(default)]
    pub site_id: String,
    #[serde(default)]
    pub sensitive: bool,
    pub notify_chat_id: Option<i64>,
    pub notify_message_id: Option<i64>,
    /// Raw render data captured on a cache miss; the send fills in the
    /// Telegram file ids and persists the entry (see `link_cache`).
    #[serde(default)]
    pub cache_data: Option<CachedPost>,
    /// Locale active when the task was created, used for queued retry /
    /// post-send / dead-letter messages.
    #[serde(default)]
    pub locale: Option<Locale>,
    /// Original 0-based page indices aligned with the task's flattened media
    /// items when sending a subset (`#p...` or `max_pages`), so
    /// `cache_sent_task` merges new `file_id`s back into the full cached page
    /// list without clobbering other pages.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selected_indices: Option<Vec<usize>>,
    /// Set `(shown, total)` when this send was truncated by the chat's
    /// `max_pages` cap so `post_send_actions` can reply with a separate notice.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page_truncation: Option<(usize, usize)>,
    /// True when this send originated from a `LinkCache` hit (healthy
    /// `FileId`s or degraded source URLs). Distinguishes true cached sends
    /// from fresh `PagePlan::Subset` fetches that carry an empty-`file_id`
    /// snapshot in `cache_data` for merge-on-success.
    #[serde(default)]
    pub from_cache: bool,
    /// Maps flattened delivery position to original 0-based source index when
    /// `photos_first` reordered a full-post send (`selected_indices` is
    /// `None`), so `cache_sent_task` persists `LinkCache.media` in original
    /// source order.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_order: Option<Vec<usize>>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Task {
    SendMediaSequence {
        #[serde(flatten)]
        meta: SendMeta,
        media_batches: Vec<Vec<MediaItemPayload>>,
        batch_index: usize,
        sent_message_ids: Vec<i64>,
        #[serde(default)]
        sent_items: Vec<SentMediaItem>,
    },
    SendAnimation {
        #[serde(flatten)]
        meta: SendMeta,
        animation: MediaItemPayload,
    },
    ForwardMessages {
        from_chat_id: i64,
        to_chat_id: i64,
        #[serde(default)]
        thread_id: Option<i32>,
        #[serde(default)]
        disable_notification: bool,
        message_ids: Vec<i64>,
        #[serde(default)]
        forward_offset: usize,
        /// Optional lossless original photos to deliver immediately after
        /// `copyMessages` succeeds (`OriginalFileMode::Attach`).
        #[serde(default)]
        originals_after: Option<Vec<OriginalDocItem>>,
        #[serde(default)]
        source_url: Option<String>,
        notify_chat_id: Option<i64>,
        notify_message_id: Option<i64>,
        #[serde(default)]
        locale: Option<Locale>,
    },
    /// Forwards media directly to a target channel/topic by Telegram `file_id`
    /// (used when spoiler state was toggled on the edit card, or for
    /// non-photo media alongside `Replace`-mode original documents).
    ForwardMedia {
        to_chat_id: i64,
        #[serde(default)]
        thread_id: Option<i32>,
        #[serde(default)]
        disable_notification: bool,
        caption: String,
        #[serde(default)]
        source_url: String,
        media_batches: Vec<Vec<MediaItemPayload>>,
        #[serde(default)]
        batch_index: usize,
        #[serde(default)]
        is_single_animation: bool,
        #[serde(default)]
        originals_after: Option<Vec<OriginalDocItem>>,
        notify_chat_id: Option<i64>,
        notify_message_id: Option<i64>,
        #[serde(default)]
        locale: Option<Locale>,
    },
    /// Streams lossless original photo files and sends them as `Document`
    /// messages/albums to a target channel or forum topic.
    ForwardOriginals {
        to_chat_id: i64,
        #[serde(default)]
        thread_id: Option<i32>,
        #[serde(default)]
        disable_notification: bool,
        #[serde(default)]
        caption: Option<String>,
        #[serde(default)]
        source_url: String,
        items: Vec<OriginalDocItem>,
        #[serde(default)]
        item_offset: usize,
        notify_chat_id: Option<i64>,
        notify_message_id: Option<i64>,
        #[serde(default)]
        locale: Option<Locale>,
    },
}

/// The delivery envelope of a task built from ready-made items: who receives
/// the media, where a failure notice goes, and whether the chat's
/// edit-before-forward / channel-forward settings apply. The fresh-send path
/// fills it from the chat's settings, the startup repair from the queued row it
/// replaces, so the two shapes cannot drift apart.
#[derive(Default)]
pub(crate) struct Delivery {
    pub chat_id: i64,
    pub reply_to_message_id: i64,
    pub edit_before_forward: bool,
    pub forward_channel_id: Option<i64>,
    pub forward_target: Option<ForwardTarget>,
    pub forward_target_name: Option<String>,
    pub forward_route_reason: Option<String>,
    pub silent_forward: bool,
    pub original_file_mode: OriginalFileMode,
    pub site_id: String,
    pub sensitive: bool,
    pub notify_chat_id: Option<i64>,
    pub notify_message_id: Option<i64>,
    pub locale: Option<Locale>,
    pub selected_indices: Option<Vec<usize>>,
    pub page_truncation: Option<(usize, usize)>,
    pub from_cache: bool,
}

impl Task {
    /// A send task for ready-made `items`: a lone animation takes the
    /// SendAnimation path, everything else the media sequence (photos first,
    /// chunked). The one place that shape is written.
    pub(crate) fn from_items(
        delivery: Delivery,
        source_url: String,
        caption: String,
        items: Vec<MediaItemPayload>,
        cache_data: Option<CachedPost>,
    ) -> Task {
        let mut meta = SendMeta {
            chat_id: delivery.chat_id,
            reply_to_message_id: delivery.reply_to_message_id,
            caption,
            source_url,
            edit_before_forward: delivery.edit_before_forward,
            forward_channel_id: delivery.forward_channel_id,
            forward_target: delivery.forward_target,
            forward_target_name: delivery.forward_target_name,
            forward_route_reason: delivery.forward_route_reason,
            silent_forward: delivery.silent_forward,
            original_file_mode: delivery.original_file_mode,
            site_id: delivery.site_id,
            sensitive: delivery.sensitive,
            notify_chat_id: delivery.notify_chat_id,
            notify_message_id: delivery.notify_message_id,
            cache_data,
            locale: delivery.locale,
            selected_indices: delivery.selected_indices,
            page_truncation: delivery.page_truncation,
            from_cache: delivery.from_cache,
            source_order: None,
        };
        if items.len() == 1 && matches!(items[0], MediaItemPayload::Animation { .. }) {
            Task::SendAnimation {
                meta,
                animation: items.into_iter().next().unwrap(),
            }
        } else {
            // Telegram's sendMediaGroup only accepts photo/video/audio/document,
            // never animation; convert any animation inside a multi-item batch
            // to Video before ordering and chunking.
            let items: Vec<MediaItemPayload> = items
                .into_iter()
                .map(|item| match item {
                    MediaItemPayload::Animation { media, has_spoiler } => MediaItemPayload::Video {
                        media,
                        has_spoiler,
                        thumbnail: None,
                        fallback_url: None,
                    },
                    other => other,
                })
                .collect();
            // Keep `selected_indices` aligned 1-to-1 with the photo-first order
            // on partial sends, and record `source_order` on full sends when
            // `photos_first` reorders mixed photo+video media so
            // `cache_sent_task` restores original source order in `LinkCache`.
            let ordered = if meta.selected_indices.is_some() {
                let (ordered, aligned_indices) =
                    photos_first_with_indices(items, meta.selected_indices.take());
                meta.selected_indices = aligned_indices;
                ordered
            } else {
                let (ordered, source_order) = photos_first_tracking_order(items);
                meta.source_order = source_order;
                ordered
            };
            Task::SendMediaSequence {
                meta,
                // Photos first so a mixed photo+video group starts with a photo
                // (Telegram's sendMediaGroup rule); order within each kind is kept.
                media_batches: chunk_media_items(ordered),
                // A fresh delivery: nothing of this payload has been sent.
                batch_index: 0,
                sent_message_ids: vec![],
                sent_items: vec![],
            }
        }
    }

    pub(crate) fn send_meta(&self) -> Option<&SendMeta> {
        match self {
            Task::SendMediaSequence { meta, .. } | Task::SendAnimation { meta, .. } => Some(meta),
            Task::ForwardMessages { .. }
            | Task::ForwardMedia { .. }
            | Task::ForwardOriginals { .. } => None,
        }
    }

    pub(crate) fn delivery(&self) -> Option<Delivery> {
        let meta = self.send_meta()?;
        Some(Delivery {
            chat_id: meta.chat_id,
            reply_to_message_id: meta.reply_to_message_id,
            edit_before_forward: meta.edit_before_forward,
            forward_channel_id: meta.forward_channel_id,
            forward_target: meta.forward_target.clone(),
            forward_target_name: meta.forward_target_name.clone(),
            forward_route_reason: meta.forward_route_reason.clone(),
            silent_forward: meta.silent_forward,
            original_file_mode: meta.original_file_mode,
            site_id: meta.site_id.clone(),
            sensitive: meta.sensitive,
            notify_chat_id: meta.notify_chat_id,
            notify_message_id: meta.notify_message_id,
            locale: meta.locale,
            selected_indices: meta.selected_indices.clone(),
            page_truncation: meta.page_truncation,
            from_cache: meta.from_cache,
        })
    }

    fn cache_data(&self) -> Option<&CachedPost> {
        self.send_meta().and_then(|m| m.cache_data.as_ref())
    }

    pub(crate) fn source_url(&self) -> Option<&str> {
        match self {
            Task::SendMediaSequence { meta, .. } | Task::SendAnimation { meta, .. } => {
                Some(meta.source_url.as_str())
            }
            Task::ForwardMessages { source_url, .. } => source_url.as_deref(),
            Task::ForwardMedia { source_url, .. } | Task::ForwardOriginals { source_url, .. } => {
                (!source_url.is_empty()).then_some(source_url.as_str())
            }
        }
    }

    pub(crate) fn locale(&self) -> Option<Locale> {
        match self {
            Task::SendMediaSequence { meta, .. } | Task::SendAnimation { meta, .. } => meta.locale,
            Task::ForwardMessages { locale, .. }
            | Task::ForwardMedia { locale, .. }
            | Task::ForwardOriginals { locale, .. } => *locale,
        }
    }

    /// True when this forward task already delivered part of its payload
    /// (partial copy / partial batch / partial original upload), so the prompt
    /// must be closed instead of allowing a duplicate restart from offset 0.
    pub(crate) fn has_partial_forward_progress(&self) -> bool {
        match self {
            Task::ForwardMessages { forward_offset, .. } => *forward_offset > 0,
            Task::ForwardMedia { batch_index, .. } => *batch_index > 0,
            Task::ForwardOriginals {
                item_offset,
                caption,
                ..
            } => *item_offset > 0 || caption.is_none(),
            Task::SendMediaSequence { .. } | Task::SendAnimation { .. } => false,
        }
    }

    /// True when this send originated from the link cache (a cached file id or
    /// degraded URL that goes permanently bad should be degraded/dropped so
    /// the next request re-fetches, whereas a fresh `PagePlan::Subset` fetch
    /// carrying an empty-`file_id` snapshot must NOT invalidate cache).
    fn is_cached_send(&self) -> bool {
        let Some(meta) = self.send_meta() else {
            return false;
        };
        if meta.from_cache {
            return true;
        }
        // Fallback for legacy queued tasks serialized before `from_cache`
        // existed: carrying any Telegram `FileId` proves the task came from
        // cache, while a fresh `PagePlan::Subset` fetch carries only `Source`s.
        match self {
            Task::SendMediaSequence { media_batches, .. } => media_batches
                .iter()
                .flatten()
                .any(|item| matches!(item.media_ref(), MediaRef::FileId(_))),
            Task::SendAnimation { animation, .. } => {
                matches!(animation.media_ref(), MediaRef::FileId(_))
            }
            Task::ForwardMessages { .. }
            | Task::ForwardMedia { .. }
            | Task::ForwardOriginals { .. } => false,
        }
    }

    /// The chat this task delivers media to (`None` for a channel copy, which
    /// names two chats instead).
    pub(crate) fn chat_id(&self) -> Option<i64> {
        self.send_meta().map(|m| m.chat_id)
    }

    /// Where a failure notice for this task goes (both `None` for a copy with
    /// nothing to notify).
    pub(crate) fn notify_target(&self) -> (Option<i64>, Option<i64>) {
        match self {
            Task::SendMediaSequence { meta, .. } | Task::SendAnimation { meta, .. } => {
                (meta.notify_chat_id, meta.notify_message_id)
            }
            Task::ForwardMessages {
                notify_chat_id,
                notify_message_id,
                ..
            }
            | Task::ForwardMedia {
                notify_chat_id,
                notify_message_id,
                ..
            }
            | Task::ForwardOriginals {
                notify_chat_id,
                notify_message_id,
                ..
            } => (*notify_chat_id, *notify_message_id),
        }
    }

    /// Local file paths referenced by this task's media (ugoira / bsky remux
    /// MP4 and the like); empty for URL or Telegram file-id sends.
    pub(crate) fn local_media_paths(&self) -> Vec<std::path::PathBuf> {
        // The task's items: sequence batches flattened, or the lone animation.
        let items: Vec<&MediaItemPayload> = match self {
            Task::SendMediaSequence { media_batches, .. } => {
                media_batches.iter().flatten().collect()
            }
            Task::SendAnimation { animation, .. } => {
                std::slice::from_ref(animation).iter().collect()
            }
            Task::ForwardMessages { .. }
            | Task::ForwardMedia { .. }
            | Task::ForwardOriginals { .. } => Vec::new(),
        };
        let mut out = Vec::new();
        for item in items {
            // A file id names a Telegram-hosted copy, not a local file.
            if matches!(item.media_ref(), MediaRef::FileId(_)) {
                continue;
            }
            let media = item_url(item);
            if !is_http_url(media) {
                out.push(std::path::PathBuf::from(media));
            }
        }
        out
    }
}

/// Telegram file id of the message's media, matched to the payload kind.
fn file_id_of_message(message: &Message, item: &MediaItemPayload) -> Option<String> {
    match item {
        // `photo()` returns all sizes, smallest first — the largest carries
        // the file id of the sent media.
        MediaItemPayload::Photo { .. } => message
            .photo()
            .and_then(|sizes| sizes.last())
            .map(|p| p.file.id.to_string()),
        MediaItemPayload::Video { .. } => message.video().map(|v| v.file.id.to_string()),
        MediaItemPayload::Animation { .. } => message.animation().map(|a| a.file.id.to_string()),
        MediaItemPayload::Document { .. } => message.document().map(|d| d.file.id.to_string()),
    }
}

fn kind_of_item(item: &MediaItemPayload) -> CachedMediaKind {
    match item {
        MediaItemPayload::Photo { .. } | MediaItemPayload::Document { .. } => {
            CachedMediaKind::Photo
        }
        MediaItemPayload::Video { .. } => CachedMediaKind::Video,
        MediaItemPayload::Animation { .. } => CachedMediaKind::Animation,
    }
}

/// Resolves a replayable remote source URL for `item` (from `MediaRef::Source`
/// on fresh sends, or by looking up its `file_id` in `cache_data` on cache-hit
/// sends so lossless original forwarding works on cached posts too).
fn resolve_item_source_url(item: &MediaItemPayload, cache_data: Option<&CachedPost>) -> String {
    match item.media_ref() {
        MediaRef::Source(url) => replayable_cache_url(url),
        MediaRef::FileId(id) => cache_data
            .and_then(|cached| cached.media.iter().find(|m| m.file_id == *id))
            .map(|m| replayable_cache_url(&m.url))
            .unwrap_or_default(),
    }
}

fn sent_item_for(
    message: &Message,
    item: &MediaItemPayload,
    cache_data: Option<&CachedPost>,
) -> SentMediaItem {
    let is_document =
        message.document().is_some() || matches!(item, MediaItemPayload::Document { .. });
    let file_id = if is_document {
        message
            .document()
            .map(|d| d.file.id.to_string())
            .or_else(|| match item.media_ref() {
                MediaRef::FileId(id) => Some(id.clone()),
                MediaRef::Source(_) => None,
            })
            .unwrap_or_default()
    } else {
        file_id_of_message(message, item)
            .or_else(|| match item.media_ref() {
                MediaRef::FileId(id) => Some(id.clone()),
                MediaRef::Source(_) => None,
            })
            .unwrap_or_default()
    };
    let fallback_url = item
        .fallback_url()
        .filter(|u| is_http_url(u))
        .map(str::to_string);
    SentMediaItem {
        message_id: message.id.0 as i64,
        kind: kind_of_item(item),
        file_id,
        source_url: resolve_item_source_url(item, cache_data),
        fallback_url,
        is_document,
    }
}

/// Captures [`SentMediaItem`] snapshots for a delivered batch so edit-before-
/// forward can toggle spoiler (via `file_id` resend) or forward lossless
/// originals (via `source_url` document upload).
fn collect_sent_items(
    messages: &[Message],
    batch: &[MediaItemPayload],
    cache_data: Option<&CachedPost>,
    out: &mut Vec<SentMediaItem>,
) {
    for (message, item) in messages.iter().zip(batch.iter()) {
        out.push(sent_item_for(message, item, cache_data));
    }
}

/// Captures [`SentMediaItem`] snapshots for `(batch_index, message)` pairs in
/// original batch order, matching each delivered message to `batch[idx]` even
/// when upload delivery reorders documents around media groups.
pub(super) fn collect_sent_items_indexed(
    delivered: &[(usize, Message)],
    batch: &[MediaItemPayload],
    cache_data: Option<&CachedPost>,
    out: &mut Vec<SentMediaItem>,
) {
    let mut ordered: Vec<(usize, &Message)> = delivered.iter().map(|(i, m)| (*i, m)).collect();
    ordered.sort_by_key(|(idx, _)| *idx);
    for (idx, message) in ordered {
        let Some(item) = batch.get(idx) else {
            continue;
        };
        out.push(sent_item_for(message, item, cache_data));
    }
}

/// Returns true when `value` is an `http://` or `https://` URL (as opposed to
/// a local filesystem path).
pub(crate) fn is_http_url(value: &str) -> bool {
    value.starts_with("http://") || value.starts_with("https://")
}

/// A cache entry may replay a remote source URL. Local temp paths disappear
/// when the task settles and must never be persisted as a source.
pub(super) fn replayable_cache_url(media: &str) -> String {
    if is_http_url(media) {
        media.to_string()
    } else {
        String::new()
    }
}

fn cached_media_for(
    message: &Message,
    item: &MediaItemPayload,
    cache_data: Option<&CachedPost>,
) -> Option<CachedMedia> {
    let file_id = file_id_of_message(message, item)?;
    let cached_slot = match item.media_ref() {
        MediaRef::FileId(id) => cache_data.and_then(|c| c.media.iter().find(|m| m.file_id == *id)),
        MediaRef::Source(_) => None,
    };
    let fallback_url = item
        .fallback_url()
        .filter(|u| is_http_url(u))
        .map(str::to_string)
        .or_else(|| {
            cached_slot
                .and_then(|m| m.fallback_url.as_deref())
                .filter(|u| is_http_url(u))
                .map(str::to_string)
        });
    let thumbnail_url = item
        .thumbnail_url()
        .filter(|u| is_http_url(u))
        .map(str::to_string)
        .or_else(|| {
            cached_slot
                .and_then(|m| m.thumbnail_url.as_deref())
                .filter(|u| is_http_url(u))
                .map(str::to_string)
        });
    Some(CachedMedia {
        kind: kind_of_item(item),
        file_id,
        url: resolve_item_source_url(item, cache_data),
        fallback_url,
        thumbnail_url,
    })
}

/// Collects the Telegram file ids of a sent media group, aligned to the
/// batch's items.
fn collect_file_ids(
    messages: &[Message],
    batch: &[MediaItemPayload],
    cache_data: Option<&CachedPost>,
    out: &mut Vec<CachedMedia>,
) {
    for (message, item) in messages.iter().zip(batch.iter()) {
        if let Some(media) = cached_media_for(message, item, cache_data) {
            out.push(media);
        }
    }
}

/// Collects Telegram file ids for `(batch_index, message)` pairs in original
/// batch order, matching each delivered message to `batch[idx]`.
pub(super) fn collect_file_ids_indexed(
    delivered: &[(usize, Message)],
    batch: &[MediaItemPayload],
    cache_data: Option<&CachedPost>,
    out: &mut Vec<CachedMedia>,
) {
    let mut ordered: Vec<(usize, &Message)> = delivered.iter().map(|(i, m)| (*i, m)).collect();
    ordered.sort_by_key(|(idx, _)| *idx);
    for (idx, message) in ordered {
        let Some(item) = batch.get(idx) else {
            continue;
        };
        if let Some(media) = cached_media_for(message, item, cache_data) {
            out.push(media);
        }
    }
}

/// Telegram's `sendMediaGroup` accepts 2–10 items per group; 10 (not the older
/// 9) means a 10-image post arrives as one album instead of two messages.
pub const MAX_MEDIA_GROUP: usize = 10;

/// Maximum number of message IDs per `copyMessages` call in
/// [`forward_messages`]. Telegram allows up to 100 IDs per call, but
/// `Bot::copy_messages` charges one token per copied message against the
/// per-chat burst (`rate_limit::CAPACITY = 20`) and global burst (`30`).
/// Chunking at 20 lets the first batch dispatch immediately without an upfront
/// multi-minute sleep and prevents a single acquire from driving the global
/// rate-limit bucket negative.
pub const FORWARD_BATCH_SIZE: usize = 20;

/// Splits media into batches of at most [`MAX_MEDIA_GROUP`] items, moving the
/// items out (no per-item clone).
pub fn chunk_media_items<T>(items: Vec<T>) -> Vec<Vec<T>> {
    let mut items = items.into_iter();
    let mut batches = Vec::new();
    loop {
        let batch: Vec<T> = items.by_ref().take(MAX_MEDIA_GROUP).collect();
        if batch.is_empty() {
            return batches;
        }
        batches.push(batch);
    }
}

/// Orders media for a Telegram media group: when photos and videos are
/// mixed, the first item must be a photo (Telegram's sendMediaGroup rule).
/// Stable sort keeps the source order within each kind; a lone animation is
/// untouched (it takes the SendAnimation path before this runs).
pub fn photos_first(mut items: Vec<MediaItemPayload>) -> Vec<MediaItemPayload> {
    items.sort_by_key(|item| match item {
        MediaItemPayload::Photo { .. } => 0,
        MediaItemPayload::Video { .. }
        | MediaItemPayload::Animation { .. }
        | MediaItemPayload::Document { .. } => 1,
    });
    items
}

fn photos_first_tracking_order(
    items: Vec<MediaItemPayload>,
) -> (Vec<MediaItemPayload>, Option<Vec<usize>>) {
    let orig_indices: Vec<usize> = (0..items.len()).collect();
    let (ordered, aligned) = photos_first_with_indices(items, Some(orig_indices));
    let source_order = aligned.filter(|indices| {
        indices
            .iter()
            .enumerate()
            .any(|(pos, &orig_idx)| pos != orig_idx)
    });
    (ordered, source_order)
}

fn photos_first_with_indices(
    items: Vec<MediaItemPayload>,
    indices: Option<Vec<usize>>,
) -> (Vec<MediaItemPayload>, Option<Vec<usize>>) {
    let Some(indices) = indices else {
        return (photos_first(items), None);
    };
    if indices.len() != items.len() {
        return (photos_first(items), Some(indices));
    }
    let mut pairs: Vec<(usize, MediaItemPayload)> = indices.into_iter().zip(items).collect();
    pairs.sort_by_key(|(_, item)| match item {
        MediaItemPayload::Photo { .. } => 0,
        MediaItemPayload::Video { .. }
        | MediaItemPayload::Animation { .. }
        | MediaItemPayload::Document { .. } => 1,
    });
    let (ordered_indices, ordered_items): (Vec<_>, Vec<_>) = pairs.into_iter().unzip();
    (ordered_items, Some(ordered_indices))
}

/// Exponential backoff with jitter, capped at 30s.
pub fn retry_delay_seconds(attempts: u32) -> f64 {
    let jitter: f64 = rand::random_range(0.2..0.8);
    (2f64.powi(attempts as i32) + jitter).min(30.0)
}

fn updated_sequence_task(
    task: &Task,
    batch_index: usize,
    sent_message_ids: Vec<i64>,
    sent_items: Vec<SentMediaItem>,
) -> Task {
    let mut updated = task.clone();
    match &mut updated {
        Task::SendMediaSequence {
            batch_index: index,
            sent_message_ids: ids,
            sent_items: items,
            ..
        } => {
            *index = batch_index;
            *ids = sent_message_ids;
            *items = sent_items;
        }
        _ => unreachable!("updated_sequence_task requires a SendMediaSequence task"),
    }
    updated
}

/// The caption's text tail: everything after the author link, provided it
/// really is the post's text.
///
/// `raw_text` is the *unescaped* title + content; the caption itself is HTML
/// escaped and may have been truncated inside it, so `visible` is matched
/// against the prefix of `encode_text(raw_text)`. `None` for a caption with
/// another layout — pixiv's title-inside-a-link, a `/set_format` that moves
/// `{title}`/`{content}` off the author line — which is left unquoted instead
/// of guessing where the text begins.
fn text_tail<'c>(caption: &'c str, raw_text: &str) -> Option<&'c str> {
    let (_, tail) = caption.rsplit_once("</a>: ")?;
    let visible = tail.strip_suffix('\u{2026}').unwrap_or(tail);
    if visible.is_empty() {
        return None;
    }
    let escaped = html_escape::encode_text(raw_text);
    escaped.starts_with(visible).then_some(tail)
}

/// The raw text a task's caption embeds, read from the same cache snapshot the
/// caption came from: `title` and `content` joined the way the sites' built-in
/// captions join them.
fn task_text(task: &Task) -> String {
    task.cache_data()
        .map(CachedPost::raw_text)
        .unwrap_or_default()
}

/// Wraps the post's text inside the caption in an expandable blockquote once
/// that text is long enough that the message would otherwise be a wall of text
/// (`threshold` is `CAPTION_QUOTE_TEXT_CHARS`; `0` disables the wrap). The URL
/// and the author line stay outside the quote.
///
/// Applied at the send boundary, after the caller's `truncate_caption`:
/// Telegram measures a caption *after entities parsing*, so the tags cost no
/// length and a wrapped caption cannot exceed the 1024-character limit.
/// Retries replay the task's (unwrapped) caption, so the decision is remade on
/// every attempt — changing the threshold takes effect immediately.
///
/// A caption that already carries a blockquote is left as it is: the API
/// rejects nested ones ("all other entities can't contain each other"), and a
/// user-written `/set_format` template may contain one.
pub(crate) fn quote_long_caption<'a>(
    caption: &'a str,
    text: &str,
    threshold: usize,
) -> Cow<'a, str> {
    if threshold == 0 || caption.contains("<blockquote") || text.chars().count() < threshold {
        return Cow::Borrowed(caption);
    }
    let Some(tail) = text_tail(caption, text) else {
        return Cow::Borrowed(caption);
    };
    let prefix = &caption[..caption.len() - tail.len()];
    Cow::Owned(format!(
        "{prefix}<blockquote expandable>{tail}</blockquote>"
    ))
}

/// Renders a post's caption (applying `format` or falling back to `built_in`,
/// truncated to Telegram's limit) and wraps long text tails in an expandable
/// blockquote. Single shared entrypoint for `/debug`, inline answers, and
/// text-only sends so none can drift from the media send path.
pub(crate) fn render_caption_quoted(
    format: &str,
    built_in: &str,
    url: &str,
    fields: x_media::site::CaptionFields<'_>,
    quote_chars: usize,
) -> String {
    let caption = x_media::site::caption_from_fields(format, built_in, url, fields);
    let text = x_media::site::compose_text(fields.title, fields.content);
    quote_long_caption(&caption, &text, quote_chars).into_owned()
}

/// Renders a freshly fetched post's caption with optional per-site format and
/// long-post quoting.
pub(crate) fn render_fetched_caption(
    fetched: &x_media::site::Fetched,
    format: &str,
    quote_chars: usize,
) -> String {
    render_caption_quoted(
        format,
        &fetched.caption,
        &fetched.source_url,
        fetched.fields(),
        quote_chars,
    )
}

/// Renders a cached post's caption with optional per-site format and long-post
/// quoting (decoding legacy `pre_escaped` entries cleanly).
pub(crate) fn render_cached_caption(
    cached: &CachedPost,
    format: &str,
    quote_chars: usize,
) -> String {
    let caption = cached.render_caption(format);
    let text = cached.raw_text();
    quote_long_caption(&caption, &text, quote_chars).into_owned()
}

/// True when `item` is a remote URL whose host requires site-specific headers
/// (e.g. Pixiv's `Referer` on `pximg.net`). Telegram's own URL fetch sends no
/// site headers, so trying a URL send first wastes an API round-trip and burns
/// rate-limit tokens twice before inevitably falling back to multipart upload.
fn item_needs_direct_upload(item: &MediaItemPayload) -> bool {
    matches!(
        item.media_ref(),
        MediaRef::Source(url) if is_http_url(url) && x_media::site::needs_media_headers(url)
    )
}

/// True when a batch contains at least one source item that requires direct
/// upload (e.g. a header-gated `pximg.net` URL). Mixed batches carrying cached
/// `MediaRef::FileId` items are supported because `prepare_upload_item` passes
/// file ids through alongside uploaded files in the same media group.
fn batch_needs_direct_upload(
    batch: &[MediaItemPayload],
    needs_upload: fn(&MediaItemPayload) -> bool,
) -> bool {
    batch
        .iter()
        .any(|item| matches!(item.media_ref(), MediaRef::Source(_)) && needs_upload(item))
}

/// Sends the media batches starting at `task.batch_index`, extending
/// `sent_message_ids`. Returns [`SendOutcome`] on full success; on failure
/// returns a [`SendError`] whose task carries the resumed state.
pub async fn send_media_sequence(
    ctx: &AppContext<'_>,
    task: &Task,
) -> Result<SendOutcome, SendError> {
    send_media_sequence_with(ctx, task, item_needs_direct_upload).await
}

#[allow(clippy::too_many_arguments)]
async fn upload_and_record_batch(
    ctx: &AppContext<'_>,
    chat_id: i64,
    reply_to: i64,
    batch: &[MediaItemPayload],
    caption: Option<&str>,
    cache_data: Option<&CachedPost>,
    resume_task: Task,
    cached_media: &mut Vec<CachedMedia>,
    sent: &mut Vec<i64>,
    sent_items: &mut Vec<SentMediaItem>,
) -> Result<(), SendError> {
    let delivered =
        send_batch_via_upload(ctx.sender, chat_id, reply_to, batch, caption, resume_task).await?;
    collect_file_ids_indexed(&delivered, batch, cache_data, cached_media);
    collect_sent_items_indexed(&delivered, batch, cache_data, sent_items);
    // Keep delivery order for `forward_message_ids` so `sent[0]` stays the
    // captioned message (edit-before-forward edits caption on message 0) and
    // ids stay monotonically ascending for `copyMessages`.
    sent.extend(delivered.into_iter().map(|(_, m)| m.id.0 as i64));
    Ok(())
}

async fn send_media_sequence_with(
    ctx: &AppContext<'_>,
    task: &Task,
    needs_direct_upload: fn(&MediaItemPayload) -> bool,
) -> Result<SendOutcome, SendError> {
    let Task::SendMediaSequence {
        meta,
        media_batches,
        batch_index,
        sent_message_ids,
        sent_items: prev_sent_items,
    } = task
    else {
        unreachable!("send_media_sequence requires a SendMediaSequence task")
    };
    let chat_id = meta.chat_id;
    let reply_to = meta.reply_to_message_id;
    let caption = &meta.caption;
    // A long post is quoted so the message reads as a card rather than a wall
    // of text; the text comes from the same cache snapshot as the caption.
    let text = task_text(task);
    let rendered_caption =
        quote_long_caption(caption, &text, ctx.config.caption_quote_text_chars).into_owned();
    let mut sent = sent_message_ids.clone();
    let mut sent_items = prev_sent_items.clone();
    // File ids accumulated across batches for the link cache. Only a fresh
    // (non-resumed) full send populates the cache.
    let mut cached_media: Vec<CachedMedia> = Vec::new();
    let fresh_send = *batch_index == 0 && sent.is_empty();
    for idx in *batch_index..media_batches.len() {
        let batch = &media_batches[idx];
        // Only attach the caption when nothing has been delivered yet: a
        // mid-batch partial resume in batch 0 already put the caption on
        // `sent[0]`.
        let caption = if idx == 0 && sent.is_empty() {
            Some(rendered_caption.as_str())
        } else {
            None
        };
        if batch_needs_direct_upload(batch, needs_direct_upload) {
            log::debug!(
                "batch {idx} for [key={}] chat={chat_id} requires site headers; uploading directly",
                log_key(&meta.source_url)
            );
            upload_and_record_batch(
                ctx,
                chat_id,
                reply_to,
                batch,
                caption,
                meta.cache_data.as_ref(),
                updated_sequence_task(task, idx, sent.clone(), sent_items.clone()),
                &mut cached_media,
                &mut sent,
                &mut sent_items,
            )
            .await?;
            continue;
        }
        let items = match build_media_group(batch, caption) {
            Ok(items) => items,
            Err(message) => {
                return Err(SendError::Permanent {
                    message,
                    task: Box::new(updated_sequence_task(task, idx, sent, sent_items)),
                });
            }
        };
        let has_source = batch
            .iter()
            .any(|item| matches!(item.media_ref(), MediaRef::Source(_)));
        match ctx
            .sender
            .send_media_group(
                ChatId(chat_id),
                Some(MessageId(reply_to as i32)),
                ForwardOptions::default(),
                items,
            )
            .await
        {
            Ok(messages) => {
                log::debug!(
                    "media group batch {idx}/{} sent ({} item(s))",
                    media_batches.len(),
                    batch.len()
                );
                collect_file_ids(
                    &messages,
                    batch,
                    meta.cache_data.as_ref(),
                    &mut cached_media,
                );
                collect_sent_items(&messages, batch, meta.cache_data.as_ref(), &mut sent_items);
                sent.extend(messages.into_iter().map(|m| m.id.0 as i64));
            }
            Err(RequestError::Api(api))
                if has_source && (is_media_fetch_failure(&api) || is_size_error(&api)) =>
            {
                log::warn!(
                    "Telegram could not fetch media for batch {idx} [key={}] chat={chat_id} ({}), downloading and reuploading",
                    log_key(&meta.source_url),
                    crate::handlers::log_escape(&api.to_string())
                );
                upload_and_record_batch(
                    ctx,
                    chat_id,
                    reply_to,
                    batch,
                    caption,
                    meta.cache_data.as_ref(),
                    updated_sequence_task(task, idx, sent.clone(), sent_items.clone()),
                    &mut cached_media,
                    &mut sent,
                    &mut sent_items,
                )
                .await?;
            }
            Err(e) => {
                return Err(classify_to_send_error(
                    &e,
                    updated_sequence_task(task, idx, sent, sent_items),
                    "media fetch failed",
                ));
            }
        }
    }
    let expected_items: usize = media_batches.iter().map(Vec::len).sum();
    if fresh_send && cached_media.len() == expected_items {
        cache_sent_task(ctx, task, cached_media).await;
    }
    Ok(SendOutcome {
        message_ids: sent,
        sent_items,
        rendered_caption,
    })
}

async fn send_animation_via_upload(
    ctx: &AppContext<'_>,
    task: &Task,
    meta: &SendMeta,
    animation: &MediaItemPayload,
    caption: &str,
) -> Result<SendOutcome, SendError> {
    let (media_url, has_spoiler) = match animation {
        MediaItemPayload::Animation { has_spoiler, .. } => (item_url(animation), *has_spoiler),
        MediaItemPayload::Photo { .. }
        | MediaItemPayload::Video { .. }
        | MediaItemPayload::Document { .. } => {
            unreachable!("SendAnimation carries an Animation payload")
        }
    };
    let key = log_key(&meta.source_url);
    // Single-item local preparation — the same pipeline the media group
    // fallback uses (download with the upload-cap check, downscale/transcode
    // photos, smaller-URL fallback). Animations have no smaller variant, so an
    // oversized file surfaces as a permanent error here.
    match prepare_upload_item(animation.clone(), 0, None, &key).await {
        Ok(prepared) => {
            let PreparedItem {
                media, keep_alive, ..
            } = prepared;
            let PreparedMedia::GroupItem { media: boxed, .. } = media else {
                unreachable!("an Animation payload prepares to InputMedia::Animation")
            };
            let InputMedia::Animation(animation_media) = *boxed else {
                unreachable!("an Animation payload prepares to InputMedia::Animation")
            };
            // Hold the temp file until the request completes.
            let _keep_alive = keep_alive;
            match ctx
                .sender
                .send_animation(
                    ChatId(meta.chat_id),
                    Some(MessageId(meta.reply_to_message_id as i32)),
                    ForwardOptions::default(),
                    caption,
                    has_spoiler,
                    animation_media.media,
                )
                .await
            {
                Ok(message) => {
                    let id = message.id.0 as i64;
                    let mut sent_items = Vec::new();
                    collect_sent_items(
                        std::slice::from_ref(&message),
                        std::slice::from_ref(animation),
                        meta.cache_data.as_ref(),
                        &mut sent_items,
                    );
                    cache_animation_send(ctx, task, &message, media_url).await;
                    Ok(SendOutcome {
                        message_ids: vec![id],
                        sent_items,
                        rendered_caption: caption.to_string(),
                    })
                }
                Err(e) => Err(classify_to_send_error(
                    &e,
                    task.clone(),
                    "media fetch failed",
                )),
            }
        }
        Err(e) => Err(SendError::from_fallback(e, task.clone())),
    }
}

/// Sends a lone animation (gif), URL first with the download fallback (or
/// direct upload when the source host requires site-specific headers).
pub async fn send_animation(ctx: &AppContext<'_>, task: &Task) -> Result<SendOutcome, SendError> {
    send_animation_with(ctx, task, item_needs_direct_upload).await
}

async fn send_animation_with(
    ctx: &AppContext<'_>,
    task: &Task,
    needs_direct_upload: fn(&MediaItemPayload) -> bool,
) -> Result<SendOutcome, SendError> {
    let Task::SendAnimation { meta, animation } = task else {
        unreachable!("send_animation requires a SendAnimation task")
    };
    let chat_id = meta.chat_id;
    let reply_to = meta.reply_to_message_id;
    let caption = &meta.caption;
    // Same long-post quoting as the media-group path (see
    // `quote_long_caption`); both sends below share this string.
    let text = task_text(task);
    let rendered_caption =
        quote_long_caption(caption, &text, ctx.config.caption_quote_text_chars).into_owned();
    let (media_url, has_spoiler) = match animation {
        MediaItemPayload::Animation { has_spoiler, .. } => (item_url(animation), *has_spoiler),
        MediaItemPayload::Photo { .. }
        | MediaItemPayload::Video { .. }
        | MediaItemPayload::Document { .. } => {
            unreachable!("SendAnimation carries an Animation payload")
        }
    };
    if needs_direct_upload(animation) {
        log::debug!(
            "animation for [key={}] chat={chat_id} requires site headers; uploading directly",
            log_key(&meta.source_url)
        );
        return send_animation_via_upload(ctx, task, meta, animation, &rendered_caption).await;
    }
    // The payload knows whether its media is a URL/path or a cached file id
    // (this used to go through `input_file_for`, which treated a file id as a
    // local path and answered "local media file missing").
    let url_file = match animation.input_file() {
        Ok(file) => file,
        Err(message) => {
            return Err(SendError::Permanent {
                message,
                task: Box::new(task.clone()),
            });
        }
    };
    match ctx
        .sender
        .send_animation(
            ChatId(chat_id),
            Some(MessageId(reply_to as i32)),
            ForwardOptions::default(),
            &rendered_caption,
            has_spoiler,
            url_file,
        )
        .await
    {
        Ok(message) => {
            let id = message.id.0 as i64;
            let mut sent_items = Vec::new();
            collect_sent_items(
                std::slice::from_ref(&message),
                std::slice::from_ref(animation),
                meta.cache_data.as_ref(),
                &mut sent_items,
            );
            cache_animation_send(ctx, task, &message, media_url).await;
            Ok(SendOutcome {
                message_ids: vec![id],
                sent_items,
                rendered_caption,
            })
        }
        Err(RequestError::Api(api))
            if matches!(animation.media_ref(), MediaRef::Source(_))
                && (is_media_fetch_failure(&api) || is_size_error(&api)) =>
        {
            log::warn!(
                "Telegram could not fetch animation URL for [key={}] chat={chat_id} ({}), downloading and reuploading",
                log_key(&meta.source_url),
                crate::handlers::log_escape(&api.to_string())
            );
            send_animation_via_upload(ctx, task, meta, animation, &rendered_caption).await
        }
        Err(e) => Err(classify_to_send_error(
            &e,
            task.clone(),
            "media fetch failed",
        )),
    }
}

/// Sends a post that has no media of its own: its caption — the post's URL,
/// author and text, in the chat's per-site format, long-post quoting included
/// — becomes the message. Such a post used to be answered with "No media
/// found", throwing away text the fetch had already parsed and escaped.
///
/// No queue entry: there is no `Task` shape for text, and a post with nothing
/// to download is cheap for the user to paste again, so a failure is reported
/// rather than retried.
pub(crate) async fn send_text_post(
    ctx: &AppContext<'_>,
    chat_id: i64,
    reply_to: i64,
    caption: String,
    locale: Locale,
) {
    match ctx
        .sender
        .send_html_message(ChatId(chat_id), caption, Some(MessageId(reply_to as i32)))
        .await
    {
        Ok(_) => log::info!("sent the post's text for chat={chat_id}"),
        Err(e) => {
            log::warn!("could not send the post's text for chat={chat_id}: {e}");
            notify_failure(
                ctx.sender,
                Some(chat_id),
                Some(reply_to),
                &crate::tr!(locale, "send.text_post_failed"),
            )
            .await;
        }
    }
}

pub async fn forward_messages(ctx: &AppContext<'_>, task: &Task) -> Result<(), SendError> {
    let Task::ForwardMessages {
        from_chat_id,
        to_chat_id,
        thread_id,
        disable_notification,
        message_ids,
        forward_offset,
        originals_after,
        source_url,
        notify_chat_id,
        notify_message_id,
        locale,
    } = task
    else {
        unreachable!("forward_messages requires a ForwardMessages task")
    };
    let opts = ForwardOptions {
        thread_id: *thread_id,
        disable_notification: *disable_notification,
    };
    let mut offset = (*forward_offset).min(message_ids.len());
    while offset < message_ids.len() {
        let end = (offset + FORWARD_BATCH_SIZE).min(message_ids.len());
        let ids = message_ids[offset..end]
            .iter()
            .copied()
            .map(|id| MessageId(id as i32))
            .collect();
        if let Err(e) = ctx
            .sender
            .copy_messages(ChatId(*to_chat_id), ChatId(*from_chat_id), ids, opts)
            .await
        {
            let mut retry_task = task.clone();
            if let Task::ForwardMessages { forward_offset, .. } = &mut retry_task {
                *forward_offset = offset;
            }
            return Err(classify_to_send_error(&e, retry_task, "media fetch failed"));
        }
        offset = end;
    }
    log::debug!(
        "copied {} message(s) chat={from_chat_id} channel={to_chat_id} thread={thread_id:?} silent={disable_notification}",
        message_ids.len()
    );
    if let Some(items) = originals_after.as_ref().filter(|items| !items.is_empty()) {
        let originals_task = Task::ForwardOriginals {
            to_chat_id: *to_chat_id,
            thread_id: *thread_id,
            disable_notification: *disable_notification,
            caption: None,
            source_url: source_url.clone().unwrap_or_default(),
            items: items.clone(),
            item_offset: 0,
            notify_chat_id: *notify_chat_id,
            notify_message_id: *notify_message_id,
            locale: *locale,
        };
        forward_originals(ctx, &originals_task).await?;
    }
    Ok(())
}

/// Forwards media directly to a target channel/topic using existing Telegram
/// `file_id`s (spoiler-override forwarding, or non-photo media in `Replace`
/// mode), optionally chaining [`forward_originals`] afterwards.
pub async fn forward_media(ctx: &AppContext<'_>, task: &Task) -> Result<(), SendError> {
    let Task::ForwardMedia {
        to_chat_id,
        thread_id,
        disable_notification,
        caption,
        source_url,
        media_batches,
        batch_index,
        is_single_animation,
        originals_after,
        notify_chat_id,
        notify_message_id,
        locale,
    } = task
    else {
        unreachable!("forward_media requires a ForwardMedia task")
    };
    let opts = ForwardOptions {
        thread_id: *thread_id,
        disable_notification: *disable_notification,
    };
    let target_chat = ChatId(*to_chat_id);
    if *is_single_animation
        && *batch_index == 0
        && let Some(MediaItemPayload::Animation { has_spoiler, .. }) =
            media_batches.first().and_then(|b| b.first())
    {
        let anim = &media_batches[0][0];
        let file = anim.input_file().map_err(|message| SendError::Permanent {
            message,
            task: Box::new(task.clone()),
        })?;
        ctx.sender
            .send_animation(target_chat, None, opts, caption, *has_spoiler, file)
            .await
            .map_err(|e| classify_to_send_error(&e, task.clone(), "forward media failed"))?;
    } else {
        for (idx, batch) in media_batches.iter().enumerate().skip(*batch_index) {
            let batch_caption = (idx == 0 && !caption.is_empty()).then_some(caption.as_str());
            let resume_task = || {
                let mut t = task.clone();
                if let Task::ForwardMedia { batch_index, .. } = &mut t {
                    *batch_index = idx;
                }
                t
            };
            // Document-only single item goes via send_document directly.
            if batch.len() == 1 && matches!(batch[0], MediaItemPayload::Document { .. }) {
                let file = batch[0]
                    .input_file()
                    .map_err(|message| SendError::Permanent {
                        message,
                        task: Box::new(resume_task()),
                    })?;
                ctx.sender
                    .send_document(target_chat, None, opts, batch_caption, file)
                    .await
                    .map_err(|e| {
                        classify_to_send_error(&e, resume_task(), "forward document failed")
                    })?;
                continue;
            }
            let items = build_media_group(batch, batch_caption).map_err(|message| {
                SendError::Permanent {
                    message,
                    task: Box::new(resume_task()),
                }
            })?;
            ctx.sender
                .send_media_group(target_chat, None, opts, items)
                .await
                .map_err(|e| {
                    classify_to_send_error(&e, resume_task(), "forward media group failed")
                })?;
        }
    }
    if let Some(items) = originals_after.as_ref().filter(|items| !items.is_empty()) {
        let originals_task = Task::ForwardOriginals {
            to_chat_id: *to_chat_id,
            thread_id: *thread_id,
            disable_notification: *disable_notification,
            caption: None,
            source_url: source_url.clone(),
            items: items.clone(),
            item_offset: 0,
            notify_chat_id: *notify_chat_id,
            notify_message_id: *notify_message_id,
            locale: *locale,
        };
        forward_originals(ctx, &originals_task).await?;
    }
    Ok(())
}

/// Streams lossless original photo files and forwards them as Telegram
/// `Document` messages/albums, advancing `item_offset` on partial delivery.
pub async fn forward_originals(ctx: &AppContext<'_>, task: &Task) -> Result<(), SendError> {
    let Task::ForwardOriginals {
        to_chat_id,
        thread_id,
        disable_notification,
        caption,
        source_url,
        items,
        item_offset,
        ..
    } = task
    else {
        unreachable!("forward_originals requires a ForwardOriginals task")
    };
    let opts = ForwardOptions {
        thread_id: *thread_id,
        disable_notification: *disable_notification,
    };
    let key = if source_url.is_empty() {
        "?".to_string()
    } else {
        log_key(source_url)
    };
    let mut offset = (*item_offset).min(items.len());
    while offset < items.len() {
        let end = (offset + MAX_MEDIA_GROUP).min(items.len());
        let batch = &items[offset..end];
        let batch_caption = if offset == 0 {
            caption.as_deref()
        } else {
            None
        };
        let delivered = forward_originals_batch(
            ctx.sender,
            *to_chat_id,
            opts,
            batch,
            batch_caption,
            &key,
            |part_delivered| {
                let mut retry_task = task.clone();
                if let Task::ForwardOriginals { item_offset, .. } = &mut retry_task {
                    *item_offset = offset + part_delivered;
                }
                retry_task
            },
        )
        .await?;
        offset += delivered;
    }
    Ok(())
}

/// Dispatches any forward task variant (`ForwardMessages`, `ForwardMedia`, or
/// `ForwardOriginals`).
pub async fn execute_forward_task(ctx: &AppContext<'_>, task: &Task) -> Result<(), SendError> {
    match task {
        Task::ForwardMessages { .. } => forward_messages(ctx, task).await,
        Task::ForwardMedia { .. } => forward_media(ctx, task).await,
        Task::ForwardOriginals { .. } => forward_originals(ctx, task).await,
        Task::SendMediaSequence { .. } | Task::SendAnimation { .. } => {
            unreachable!("execute_forward_task requires a forward task")
        }
    }
}

#[cfg(test)]
pub(super) mod fixtures {
    use super::*;
    use crate::ctx::test_support::{cached_photo, photo_item};
    use teloxide::{ApiError, RequestError};

    /// Telegram's "I could not fetch this URL" error, which triggers the
    /// download-and-reupload fallback.
    pub(super) fn media_fetch_error() -> RequestError {
        RequestError::Api(ApiError::Unknown("Bad Request: WEBPAGE_MEDIA_EMPTY".into()))
    }

    pub(super) fn default_meta(caption: &str) -> SendMeta {
        SendMeta {
            chat_id: 1,
            reply_to_message_id: 2,
            caption: caption.into(),
            source_url: "https://x.com/u/status/1".into(),
            edit_before_forward: false,
            forward_channel_id: None,
            notify_chat_id: Some(1),
            notify_message_id: Some(2),
            cache_data: None,
            locale: None,
            ..SendMeta::default()
        }
    }

    pub(super) fn sequence_task(media: &str) -> Task {
        sequence_task_with(media, "cap", None)
    }

    /// A media-group task; `text` (when given) rides in the link-cache
    /// snapshot as `content`, which is where the quote threshold reads it.
    pub(super) fn sequence_task_with(media: &str, caption: &str, text: Option<&str>) -> Task {
        let mut meta = default_meta(caption);
        meta.cache_data = text.map(|text| CachedPost {
            url: "https://x.com/u/status/1".into(),
            caption: caption.into(),
            title: String::new(),
            content: text.into(),
            author: "me".into(),
            author_url: "https://x.com/u".into(),
            tags: String::new(),
            sensitive: false,
            media: vec![],
            alias_keys: vec![],
            pre_escaped: false,
        });
        Task::SendMediaSequence {
            meta,
            media_batches: vec![vec![photo_item(media, false, false)]],
            batch_index: 0,
            sent_message_ids: vec![],
            sent_items: vec![],
        }
    }

    pub(super) fn animation_task(media: &str) -> Task {
        Task::SendAnimation {
            meta: default_meta("cap"),
            animation: MediaItemPayload::Animation {
                media: MediaRef::Source(media.into()),
                has_spoiler: false,
            },
        }
    }

    pub(super) fn forward_task(message_ids: Vec<i64>) -> Task {
        Task::ForwardMessages {
            from_chat_id: 1,
            to_chat_id: 2,
            thread_id: None,
            disable_notification: false,
            message_ids,
            forward_offset: 0,
            originals_after: None,
            source_url: None,
            notify_chat_id: None,
            notify_message_id: None,
            locale: None,
        }
    }

    pub(super) fn cached_sequence_task() -> Task {
        let mut meta = default_meta("cap");
        meta.notify_chat_id = None;
        meta.notify_message_id = None;
        meta.cache_data = Some(cached_photo());
        meta.from_cache = true;
        Task::SendMediaSequence {
            meta,
            media_batches: vec![vec![photo_item("AgAC-file-id", false, true)]],
            batch_index: 0,
            sent_message_ids: vec![],
            sent_items: vec![],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ctx::test_support::{TestStores, api_error, photo_item};
    use teloxide::ApiError;

    /// The two multipart upload caps and empirical photo dimension limit,
    /// pinned where the bot draws them: photos are the 10 MiB case, everything
    /// else the 50 MB one, and width + height <= 10000.
    #[test]
    fn upload_caps_match_telegrams_limits() {
        const { assert!(crate::photo::MAX_UPLOAD_BYTES == 10 * 1024 * 1024) };
        const { assert!(super::upload::MAX_MEDIA_UPLOAD_BYTES == 50 * 1024 * 1024) };
        const { assert!(super::upload::MAX_MEDIA_GROUP_UPLOAD_BYTES == 45 * 1024 * 1024) };
        const {
            assert!(
                super::upload::MAX_MEDIA_GROUP_UPLOAD_BYTES < super::upload::MAX_MEDIA_UPLOAD_BYTES
            )
        };
        const { assert!(crate::photo::MAX_PHOTO_DOWNLOAD_BYTES <= crate::photo::MAX_DECODE_BYTES) };
        const { assert!(crate::photo::PHOTO_MAX_DIMENSION_SUM == 10000) };
    }

    #[test]
    fn chunk_media_items_sizes() {
        assert_eq!(chunk_media_items::<i32>(vec![]), Vec::<Vec<i32>>::new());
        assert_eq!(chunk_media_items((0..9).collect()).len(), 1);
        assert_eq!(chunk_media_items((0..10).collect()).len(), 1);
        assert_eq!(chunk_media_items((0..11).collect()).len(), 2);
        assert_eq!(chunk_media_items((0..25).collect()).len(), 3);
        assert_eq!(chunk_media_items((0..25).collect())[2].len(), 5);
        assert!(
            chunk_media_items((0..25).collect())
                .iter()
                .all(|c| c.len() <= MAX_MEDIA_GROUP)
        );
    }

    #[test]
    fn photos_first_orders_photos_before_videos() {
        use MediaItemPayload::{Photo, Video};
        let photo = |u: &str| Photo {
            media: MediaRef::Source(u.into()),
            has_spoiler: false,
            fallback_url: None,
        };
        let video = |u: &str| Video {
            media: MediaRef::Source(u.into()),
            has_spoiler: false,
            thumbnail: None,
            fallback_url: None,
        };
        let items = vec![
            video("https://v/1.mp4"),
            photo("https://p/1.jpg"),
            video("https://v/2.mp4"),
            photo("https://p/2.jpg"),
        ];
        let ordered = photos_first(items);
        // All photos first (stable: p1 before p2), then all videos in order.
        let kinds: Vec<&str> = ordered
            .iter()
            .map(|i| match i.media_ref() {
                MediaRef::Source(media) | MediaRef::FileId(media) => media.as_str(),
            })
            .collect();
        assert_eq!(
            kinds,
            [
                "https://p/1.jpg",
                "https://p/2.jpg",
                "https://v/1.mp4",
                "https://v/2.mp4"
            ]
        );
        // Already-photos-first input is unchanged.
        let items = vec![photo("https://p/1.jpg"), video("https://v/1.mp4")];
        assert!(matches!(photos_first(items)[0], Photo { .. }));
    }

    /// A media-less post goes out as a message; a failure is reported rather
    /// than swallowed (there is no task to retry).
    #[tokio::test]
    async fn a_text_post_is_sent_or_reported() {
        let sender = MockSender::scripted(vec![Outcome::MessageOk], || api_error("boom"));
        let stores = TestStores::new();
        let ctx = stores.ctx(&sender);

        send_text_post(
            &ctx,
            1,
            2,
            "https://x.com/u/status/1\n<a>u</a>: hello".to_string(),
            Locale::En,
        )
        .await;

        assert_eq!(sender.calls(), vec!["send_html_message"]);
        assert_eq!(
            sender.messages(),
            vec!["https://x.com/u/status/1\n<a>u</a>: hello"]
        );

        // The failure path: the send fails, the notice follows.
        let sender = MockSender::scripted(vec![Outcome::MessageErr, Outcome::MessageOk], || {
            api_error("Bad Request: chat not found")
        });
        let ctx = stores.ctx(&sender);

        send_text_post(&ctx, 1, 2, "text".into(), Locale::En).await;

        assert_eq!(sender.calls(), vec!["send_html_message", "send_message"]);
        assert!(sender.messages()[1].contains("Could not send this post's text"));
    }

    #[test]
    fn retry_delay_seconds_bounds() {
        for attempts in 0..10 {
            let delay = retry_delay_seconds(attempts);
            assert!(delay >= 1.0, "attempts={attempts}: {delay}");
            assert!(delay <= 30.0, "attempts={attempts}: {delay}");
        }
    }

    #[test]
    fn media_item_payload_fallback_url_serde_default() {
        // `fallback_url` is optional in the wire shape: a payload written
        // without it deserializes with `None`.
        let json = serde_json::json!({
            "kind": "photo",
            "media": {"source": "https://a/b.jpg"},
            "has_spoiler": false,
        });
        let photo: MediaItemPayload = serde_json::from_value(json).unwrap();
        assert!(matches!(
            photo,
            MediaItemPayload::Photo {
                fallback_url: None,
                ..
            }
        ));
        assert_eq!(photo.fallback_url(), None);
    }

    #[test]
    fn task_serde_round_trip_preserves_resume_state() {
        let task = Task::SendMediaSequence {
            meta: SendMeta {
                chat_id: 111,
                reply_to_message_id: 222,
                caption: "cap".into(),
                source_url: "https://x.com/u/status/1".into(),
                edit_before_forward: true,
                forward_channel_id: Some(333),
                notify_chat_id: Some(111),
                notify_message_id: Some(222),
                cache_data: None,
                locale: None,
                ..SendMeta::default()
            },
            media_batches: vec![
                vec![MediaItemPayload::Photo {
                    media: MediaRef::Source("https://a/b.jpg".into()),
                    has_spoiler: true,
                    fallback_url: Some("https://a/b_small.jpg".into()),
                }],
                vec![MediaItemPayload::Video {
                    media: MediaRef::Source("https://a/v.mp4".into()),
                    has_spoiler: false,
                    thumbnail: Some("https://a/t.jpg".into()),
                    fallback_url: None,
                }],
            ],
            batch_index: 1,
            sent_message_ids: vec![11, 12],
            sent_items: vec![],
        };
        let json = serde_json::to_value(&task).unwrap();
        assert_eq!(json["type"], "send_media_sequence");
        // Flattened wire format: top-level keys stay identical to legacy rows.
        assert_eq!(json["chat_id"], 111);
        assert_eq!(json["forward_channel_id"], 333);
        assert_eq!(json["batch_index"], 1);
        let decoded: Task = serde_json::from_value(json).unwrap();
        match decoded {
            Task::SendMediaSequence {
                meta,
                batch_index,
                sent_message_ids,
                media_batches,
                ..
            } => {
                assert_eq!(batch_index, 1);
                assert_eq!(sent_message_ids, vec![11, 12]);
                assert_eq!(meta.forward_channel_id, Some(333));
                assert_eq!(media_batches.len(), 2);
                assert!(matches!(
                    media_batches[0][0],
                    MediaItemPayload::Photo {
                        has_spoiler: true,
                        ..
                    }
                ));
            }
            other => panic!("expected SendMediaSequence, got {other:?}"),
        }
    }

    #[test]
    fn render_caption_quoted_applies_chat_format_and_long_post_quote() {
        let fields = x_media::site::CaptionFields {
            author: "Author",
            author_url: "https://x.com/u",
            title: "Pinned title",
            content: "Pinned body",
            tags: "#tag",
        };

        assert_eq!(
            render_caption_quoted(
                "",
                "built-in caption",
                "https://x.com/u/status/1",
                fields,
                200
            ),
            "built-in caption"
        );
        assert_eq!(
            render_caption_quoted(
                "{author} · {title}",
                "built-in caption",
                "https://x.com/u/status/1",
                fields,
                200,
            ),
            "Author · Pinned title"
        );
        assert_eq!(
            render_caption_quoted(
                "{url} {title}",
                "built-in",
                "https://x.com/u/status/1",
                fields,
                200
            ),
            "https://x.com/u/status/1 Pinned title"
        );

        let long = "正".repeat(300);
        let long_fields = x_media::site::CaptionFields {
            author: "Author",
            author_url: "https://x.com/u",
            title: "",
            content: long.as_str(),
            tags: "",
        };
        let quoted = render_caption_quoted(
            "",
            "https://x.com/u/status/1\n<a href=\"https://x.com/u\">Author</a>: 正…",
            "https://x.com/u/status/1",
            long_fields,
            200,
        );
        assert!(quoted.contains("<blockquote expandable>"), "{quoted}");
    }

    // ── MediaSender-mock tests: fallback trigger + error classification ──

    use super::fixtures::{
        animation_task, default_meta, forward_task, media_fetch_error, sequence_task,
        sequence_task_with,
    };
    use crate::media_sender::test_support::{MockSender, Outcome};

    /// A media-group task whose built-in caption carries `text` behind the
    /// author link — the shape the quote threshold locates the text in.
    fn sequence_task_with_text(media: &str, text: &str) -> Task {
        let caption =
            format!("https://x.com/u/status/1\n<a href=\"https://x.com/u\">me</a>: {text}");
        sequence_task_with(media, &caption, Some(text))
    }

    #[test]
    fn quote_long_caption_wraps_only_the_text_tail() {
        let text = "一二三四五";
        let prefix = "https://x.com/u/status/1\n<a href=\"https://x.com/u\">me</a>: ";
        let caption = format!("{prefix}{text}");

        // Only the text goes inside the quote; the URL and author line stay
        // outside.
        assert_eq!(
            quote_long_caption(&caption, text, 5),
            format!("{prefix}<blockquote expandable>{text}</blockquote>")
        );
        // One char below the threshold, disabled, and a short text: untouched.
        assert_eq!(
            quote_long_caption(&caption, text, 6),
            format!("{prefix}{text}")
        );
        assert_eq!(quote_long_caption(&caption, text, 0), caption);
        // No author-line anchor means no text to locate — a pixiv caption
        // (title inside the link) and a `{content}`-first format stay as they
        // are rather than risking a blockquote nested in a tag.
        let pixiv =
            format!("<a href=\"https://pixiv.net/1\">{text}</a> / <a href=\"u\">me</a>\ntag");
        assert_eq!(quote_long_caption(&pixiv, text, 5), pixiv);
        let content_first = format!("{text}\nhttps://x.com/u/status/1");
        assert_eq!(quote_long_caption(&content_first, text, 5), content_first);
        // An empty body has nothing to quote.
        assert_eq!(quote_long_caption(prefix, text, 5), prefix);
        // A caption that already carries a blockquote is never nested.
        let quoted = format!("<blockquote>{caption}</blockquote>");
        assert_eq!(quote_long_caption(&quoted, text, 5), quoted);
    }

    /// `truncate_caption` cuts inside the text and appends an ellipsis; the
    /// visible prefix still marks it, so the long-text case that most needs
    /// quoting is still quoted.
    #[test]
    fn quote_long_caption_wraps_a_truncated_text() {
        let text = "一二三四五六七八九十";
        let prefix = "https://x.com/u/status/1\n<a href=\"https://x.com/u\">me</a>: ";
        let caption = format!("{prefix}一二三四五…");
        assert_eq!(
            quote_long_caption(&caption, text, 5),
            format!("{prefix}<blockquote expandable>一二三四五…</blockquote>")
        );

        // Raw visible length (5 chars), not escaped length (9 chars for `a &amp; b`),
        // decides whether the threshold is reached.
        let escaped_caption = format!("{prefix}a &amp; b");
        assert_eq!(
            quote_long_caption(&escaped_caption, "a & b", 6),
            escaped_caption
        );
        assert_eq!(
            quote_long_caption(&escaped_caption, "a & b", 5),
            format!("{prefix}<blockquote expandable>a &amp; b</blockquote>")
        );
    }

    #[tokio::test]
    async fn long_text_caption_reaches_telegram_quoted() {
        // The threshold is pinned here instead of read from the environment.
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("media.jpg");
        std::fs::write(&file, b"not-a-real-jpeg").unwrap();
        let mut stores = TestStores::new();
        stores.config_mut().caption_quote_text_chars = 5;
        let prefix = "https://x.com/u/status/1\n<a href=\"https://x.com/u\">me</a>: ";

        for (text, expected) in [
            (
                "一二三四五",
                format!("{prefix}<blockquote expandable>一二三四五</blockquote>"),
            ),
            ("一二三四", format!("{prefix}一二三四")),
        ] {
            let sender = MockSender::ok(vec![Outcome::GroupOk]);
            let ctx = stores.ctx(&sender);
            let task = sequence_task_with_text(file.to_str().unwrap(), text);
            assert!(send_media_sequence(&ctx, &task).await.is_ok());
            assert_eq!(sender.captions(), vec![expected], "text {text:?}");
        }
    }

    #[tokio::test]
    async fn media_group_fetch_failure_falls_back_then_permanent() {
        // A local file avoids any network in the fallback (the prep pipeline
        // uploads local paths directly). The first group send fails with a
        // media-fetch error → the download-reupload fallback runs → the
        // reupload also fails → Permanent.
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("media.jpg");
        std::fs::write(&file, b"not-a-real-jpeg").unwrap();
        let sender = MockSender::scripted(
            vec![Outcome::GroupErr, Outcome::GroupErr],
            media_fetch_error,
        );
        let stores = TestStores::new();
        let ctx = stores.ctx(&sender);
        let task = sequence_task(file.to_str().unwrap());
        let result = send_media_sequence(&ctx, &task).await;
        assert!(
            matches!(result, Err(SendError::Permanent { .. })),
            "got {result:?}"
        );
        // Two group sends: the original + the fallback reupload.
        assert_eq!(sender.calls(), vec!["send_media_group", "send_media_group"]);
    }

    #[tokio::test]
    async fn media_group_retry_after_classifies_retryable_without_fallback() {
        use teloxide::types::Seconds;
        // RetryAfter is not a media-fetch failure: no fallback, straight to a
        // retryable error carrying the Telegram delay.
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("media.jpg");
        std::fs::write(&file, b"not-a-real-jpeg").unwrap();
        let sender = MockSender::scripted(vec![Outcome::GroupErr], || {
            RequestError::RetryAfter(Seconds::from_seconds(7))
        });
        let stores = TestStores::new();
        let ctx = stores.ctx(&sender);
        let task = sequence_task(file.to_str().unwrap());
        let result = send_media_sequence(&ctx, &task).await;
        match result {
            Err(SendError::Retryable { delay_seconds, .. }) => {
                assert_eq!(delay_seconds, 7.0)
            }
            other => panic!("expected Retryable, got {other:?}"),
        }
        assert_eq!(sender.calls(), vec!["send_media_group"]);
    }

    #[tokio::test]
    async fn animation_fetch_failure_falls_back_then_permanent() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("gif.mp4");
        std::fs::write(&file, b"not-a-real-mp4").unwrap();
        let sender = MockSender::scripted(
            vec![Outcome::AnimationErr, Outcome::AnimationErr],
            media_fetch_error,
        );
        let task = animation_task(file.to_str().unwrap());
        let stores = TestStores::new();
        let ctx = stores.ctx(&sender);
        let result = send_animation(&ctx, &task).await;
        assert!(
            matches!(result, Err(SendError::Permanent { .. })),
            "got {result:?}"
        );
        assert_eq!(sender.calls(), vec!["send_animation", "send_animation"]);
    }

    /// A media group through a **real** `Bot` — its request building, the
    /// per-chat limiter, the bot-wide budget — against a stand-in API. The
    /// scripted mock bypasses `media_sender`'s implementation entirely, so a
    /// call site that stops charging the limiters (or a broken request shape)
    /// is invisible to every other test.
    #[tokio::test]
    async fn a_media_group_reaches_the_api_through_a_real_bot() {
        use crate::media_sender::test_support::fake_api::FakeApi;
        use teloxide::Bot;

        let api = FakeApi::start().await;
        let bot = Bot::new("42:TEST").set_api_url(api.url());
        let stores = TestStores::new();
        let ctx = stores.ctx(&bot);
        // A chat of its own: the limiter buckets are process-wide.
        let mut task = sequence_task("https://cdn.example/1.jpg");
        if let Task::SendMediaSequence { meta, .. } = &mut task {
            meta.chat_id = 987_654;
        }
        let bucket = crate::handlers::RATE_LIMITERS.limiter_for(987_654);
        let before = bucket.tokens();

        let outcome = send_media_sequence(&ctx, &task).await;
        assert!(outcome.is_ok());

        // The request teloxide built: one group, the URL, the caption on the
        // first item.
        assert_eq!(api.methods(), vec!["SendMediaGroup"]);
        let body = api.body("SendMediaGroup");
        assert_eq!(body["chat_id"], 987_654);
        assert_eq!(body["media"][0]["media"], "https://cdn.example/1.jpg");
        assert_eq!(body["media"][0]["caption"], "cap");
        // …and the send charged the pace limiter before it went out.
        let after = bucket.tokens();
        assert!(
            after < before,
            "a send must charge the chat's budget ({before} -> {after})"
        );
    }

    #[tokio::test]
    async fn forward_classifies_retry_after_and_permanent() {
        use teloxide::types::Seconds;
        let task = forward_task(vec![3]);
        // RetryAfter → Retryable with the Telegram delay.
        let sender = MockSender::scripted(vec![Outcome::CopyErr], || {
            RequestError::RetryAfter(Seconds::from_seconds(7))
        });
        let stores = TestStores::new();
        let ctx = stores.ctx(&sender);
        match forward_messages(&ctx, &task).await {
            Err(SendError::Retryable { delay_seconds, .. }) => {
                assert_eq!(delay_seconds, 7.0)
            }
            other => panic!("expected Retryable, got {other:?}"),
        }
        // A generic API error → Permanent.
        let sender = MockSender::scripted(vec![Outcome::CopyErr], || {
            RequestError::Api(ApiError::Unknown(
                "Bad Request: message is not modified".into(),
            ))
        });
        let ctx = stores.ctx(&sender);
        assert!(matches!(
            forward_messages(&ctx, &task).await,
            Err(SendError::Permanent { .. })
        ));
    }

    #[tokio::test]
    async fn long_forward_is_split_into_telegram_batches() {
        const { assert!(FORWARD_BATCH_SIZE <= 20) };
        let sender = MockSender::ok(vec![Outcome::CopyOk; 3]);
        let stores = TestStores::new();
        let ctx = stores.ctx(&sender);
        let task = forward_task((1..=41).collect());
        forward_messages(&ctx, &task).await.unwrap();
        assert_eq!(
            sender.calls(),
            vec!["copy_messages", "copy_messages", "copy_messages"]
        );
        let batches = sender.copied_batches();
        assert!(
            batches.iter().all(|b| b.len() <= FORWARD_BATCH_SIZE),
            "every copy_messages batch must fit within per-chat burst capacity: {batches:?}"
        );
        assert_eq!(
            batches,
            vec![
                (1..=20).collect::<Vec<_>>(),
                (21..=40).collect::<Vec<_>>(),
                vec![41],
            ]
        );
    }

    #[tokio::test]
    async fn failed_forward_resumes_after_completed_batches() {
        use teloxide::types::Seconds;
        let sender = MockSender::scripted(vec![Outcome::CopyOk, Outcome::CopyErr], || {
            RequestError::RetryAfter(Seconds::from_seconds(7))
        });
        let stores = TestStores::new();
        let ctx = stores.ctx(&sender);
        let task = forward_task((1..=41).collect());

        let retry_task = match forward_messages(&ctx, &task).await {
            Err(SendError::Retryable { task, .. }) => {
                let Task::ForwardMessages { forward_offset, .. } = *task else {
                    panic!("retry task is not a forward");
                };
                assert_eq!(forward_offset, FORWARD_BATCH_SIZE);
                *task
            }
            other => panic!("expected retryable forward, got {other:?}"),
        };
        assert_eq!(
            sender.copied_batches(),
            vec![(1..=20).collect::<Vec<_>>(), (21..=40).collect::<Vec<_>>()],
            "first batch completed and second batch failed"
        );

        let resume_sender = MockSender::ok(vec![Outcome::CopyOk, Outcome::CopyOk]);
        let resume_ctx = stores.ctx(&resume_sender);
        forward_messages(&resume_ctx, &retry_task).await.unwrap();
        assert_eq!(
            resume_sender.copied_batches(),
            vec![(21..=40).collect::<Vec<_>>(), vec![41]],
            "resumed forward must skip the already-copied 1..=20 batch"
        );
    }

    #[test]
    fn task_from_items_tracks_source_order_only_when_photos_first_reorders() {
        let video = MediaItemPayload::Video {
            media: MediaRef::Source("https://v/0.mp4".into()),
            has_spoiler: false,
            thumbnail: None,
            fallback_url: None,
        };
        let photo = photo_item("https://p/1.jpg", false, false);

        // [Video0, Photo1] is reordered to [Photo1, Video0], recording source_order = [1, 0].
        let reordered = Task::from_items(
            Delivery::default(),
            "https://x.com/u/status/1".into(),
            "cap".into(),
            vec![video.clone(), photo.clone()],
            None,
        );
        let Task::SendMediaSequence {
            meta,
            media_batches,
            ..
        } = reordered
        else {
            panic!("expected SendMediaSequence");
        };
        assert!(matches!(
            media_batches[0][0],
            MediaItemPayload::Photo { .. }
        ));
        assert!(matches!(
            media_batches[0][1],
            MediaItemPayload::Video { .. }
        ));
        assert_eq!(meta.source_order, Some(vec![1, 0]));

        // Already photos-first [Photo0, Video1] needs no source_order field.
        let already_ordered = Task::from_items(
            Delivery::default(),
            "https://x.com/u/status/1".into(),
            "cap".into(),
            vec![photo, video],
            None,
        );
        assert_eq!(already_ordered.send_meta().unwrap().source_order, None);
    }

    #[test]
    fn local_media_cache_does_not_store_a_dead_path() {
        assert_eq!(replayable_cache_url("/tmp/tgxmb-ugoira/video.mp4"), "");
        assert_eq!(
            replayable_cache_url("https://cdn.example/video.mp4"),
            "https://cdn.example/video.mp4"
        );
    }

    #[test]
    fn send_client_timeout_exceeds_teloxide_polling_default() {
        const { assert!(SEND_REQUEST_TIMEOUT.as_secs() == 120) };
        const { assert!(SEND_CONNECT_TIMEOUT.as_secs() == 10) };
        let _client = build_send_client();
    }

    #[tokio::test]
    async fn gateway_timeout_retries_without_immediate_upload_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("media.jpg");
        std::fs::write(&file, b"not-a-real-jpeg").unwrap();
        let sender = MockSender::scripted(vec![Outcome::GroupErr], || {
            RequestError::Api(ApiError::Unknown("Gateway Timeout".into()))
        });
        let stores = TestStores::new();
        let ctx = stores.ctx(&sender);
        let task = sequence_task(file.to_str().unwrap());

        assert!(matches!(
            send_media_sequence(&ctx, &task).await,
            Err(SendError::Retryable { .. })
        ));
        // Only the initial attempt ran — no immediate download-and-reupload.
        assert_eq!(sender.calls(), vec!["send_media_group"]);

        let anim_sender = MockSender::scripted(vec![Outcome::AnimationErr], || {
            RequestError::Api(ApiError::Unknown("Gateway Timeout".into()))
        });
        let anim_ctx = stores.ctx(&anim_sender);
        let anim_task = animation_task(file.to_str().unwrap());
        assert!(matches!(
            send_animation(&anim_ctx, &anim_task).await,
            Err(SendError::Retryable { .. })
        ));
        assert_eq!(anim_sender.calls(), vec!["send_animation"]);
    }

    #[test]
    fn direct_upload_predicate_matches_only_header_gated_source_urls() {
        let pximg = photo_item(
            "https://i.pximg.net/img-original/img/2026/01/01/1_p0.jpg",
            false,
            false,
        );
        let twimg = photo_item("https://pbs.twimg.com/media/1.jpg", false, false);
        let local = photo_item("/tmp/tgxmb-1/media.jpg", false, false);
        let cached = photo_item("AgAC-file-id", false, true);

        assert!(item_needs_direct_upload(&pximg));
        assert!(!item_needs_direct_upload(&twimg));
        assert!(!item_needs_direct_upload(&local));
        assert!(!item_needs_direct_upload(&cached));

        assert!(batch_needs_direct_upload(
            &[twimg.clone(), pximg.clone()],
            item_needs_direct_upload
        ));
        assert!(!batch_needs_direct_upload(
            &[twimg, local],
            item_needs_direct_upload
        ));
        assert!(
            batch_needs_direct_upload(&[cached.clone(), pximg], item_needs_direct_upload),
            "mixed [FileId, Source(pximg.net)] batches must route to direct upload"
        );
        assert!(
            !batch_needs_direct_upload(std::slice::from_ref(&cached), item_needs_direct_upload),
            "all-FileId batches must not route to direct upload"
        );
        assert!(
            !batch_needs_direct_upload(std::slice::from_ref(&cached), |_| true),
            "all-FileId batches must never route to direct upload even when predicate returns true"
        );
    }

    /// H8 regression: mixed `[FileId, Source]` batches route directly to upload
    /// when a source requires headers, recover via upload fallback on URL-fetch
    /// failure, while all-`FileId` batches never enter upload fallback.
    #[tokio::test]
    async fn mixed_file_id_and_source_batches_succeed_and_all_file_id_skips_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let local_photo = dir.path().join("page1.jpg");
        std::fs::write(&local_photo, b"jpg-bytes").unwrap();

        let cached_post = CachedPost {
            url: "https://www.pixiv.net/artworks/42".into(),
            caption: "cap".into(),
            title: String::new(),
            content: String::new(),
            author: "artist".into(),
            author_url: "https://www.pixiv.net/users/1".into(),
            tags: String::new(),
            sensitive: false,
            media: vec![
                CachedMedia::new(
                    CachedMediaKind::Photo,
                    "AgAC-p0",
                    "https://i.pximg.net/img-original/p0.jpg",
                ),
                CachedMedia::new(
                    CachedMediaKind::Photo,
                    "",
                    "https://i.pximg.net/img-original/p1.jpg",
                ),
            ],
            alias_keys: vec![],
            pre_escaped: false,
        };

        let mut meta = default_meta("cap");
        meta.source_url = cached_post.url.clone();
        meta.cache_data = Some(cached_post);
        let mixed_task = Task::SendMediaSequence {
            meta,
            media_batches: vec![vec![
                photo_item("AgAC-p0", true, true),
                photo_item(local_photo.to_str().unwrap(), false, false),
            ]],
            batch_index: 0,
            sent_message_ids: vec![],
            sent_items: vec![],
        };

        // 1. Direct upload path (e.g. mixed [FileId, Source(pximg.net)]):
        //    succeeds on the first send_media_group call with both file_id and attach upload.
        let direct_sender = MockSender::ok(vec![Outcome::GroupOkTyped]);
        let stores = TestStores::new();
        let direct_ctx = stores.ctx(&direct_sender);
        let outcome = send_media_sequence_with(&direct_ctx, &mixed_task, |_| true)
            .await
            .expect("mixed [FileId, Source] direct upload must succeed");
        assert_eq!(direct_sender.calls(), vec!["send_media_group"]);
        assert_eq!(direct_sender.captions(), vec!["cap"]);
        let sent_media = direct_sender.group_media();
        assert_eq!(sent_media.len(), 1);
        assert_eq!(sent_media[0][0], "AgAC-p0");
        assert!(
            sent_media[0][1].starts_with("attach://"),
            "source item must be multipart-uploaded: {:?}",
            sent_media[0]
        );
        assert_eq!(direct_sender.group_sends()[0].2, vec![true, false]);
        assert_eq!(outcome.message_ids, vec![100, 101]);
        assert_eq!(outcome.sent_items.len(), 2);
        assert_eq!(
            outcome.sent_items[0].source_url,
            "https://i.pximg.net/img-original/p0.jpg"
        );
        // Full send of a partially-cached post must preserve the FileId slot's
        // cached HTTP source URL in LinkCache instead of wiping it to "".
        let persisted = stores
            .link_cache()
            .get("pixiv:42", std::time::Duration::from_secs(3600))
            .await
            .expect("full send of partially-cached post should persist to link_cache");
        assert_eq!(persisted.media.len(), 2);
        assert_eq!(persisted.media[0].file_id, "photo-fid-100");
        assert_eq!(
            persisted.media[0].url,
            "https://i.pximg.net/img-original/p0.jpg"
        );
        assert_eq!(persisted.media[1].file_id, "photo-fid-101");

        // 2. URL-failure upload fallback path: first send fails with WEBPAGE_MEDIA_EMPTY,
        //    upload fallback preserves FileId and uploads Source, second call succeeds.
        let fallback_sender = MockSender::scripted(
            vec![Outcome::GroupErr, Outcome::GroupOkTyped],
            media_fetch_error,
        );
        let fallback_ctx = stores.ctx(&fallback_sender);
        let outcome = send_media_sequence(&fallback_ctx, &mixed_task)
            .await
            .expect("mixed [FileId, Source] must recover via upload fallback");
        assert_eq!(
            fallback_sender.calls(),
            vec!["send_media_group", "send_media_group"]
        );
        assert_eq!(outcome.message_ids, vec![100, 101]);
        assert_eq!(outcome.sent_items.len(), 2);

        // 3. All-FileId batch must NOT enter upload fallback on media-fetch error.
        let all_file_id_task = Task::SendMediaSequence {
            meta: default_meta("cap"),
            media_batches: vec![vec![
                photo_item("AgAC-p0", false, true),
                photo_item("AgAC-p1", false, true),
            ]],
            batch_index: 0,
            sent_message_ids: vec![],
            sent_items: vec![],
        };
        let file_id_sender = MockSender::scripted(
            vec![Outcome::GroupErr, Outcome::GroupOkTyped],
            media_fetch_error,
        );
        let file_id_ctx = stores.ctx(&file_id_sender);
        let err = send_media_sequence(&file_id_ctx, &all_file_id_task)
            .await
            .expect_err("all-FileId batch must fail without upload fallback");
        assert!(matches!(err, SendError::Permanent { .. }));
        assert_eq!(file_id_sender.calls(), vec!["send_media_group"]);

        // 4. All-FileId SendAnimation also skips upload fallback on media-fetch error.
        let anim_task = Task::SendAnimation {
            meta: default_meta("cap"),
            animation: MediaItemPayload::Animation {
                media: MediaRef::FileId("CgAC-anim".into()),
                has_spoiler: false,
            },
        };
        let anim_sender = MockSender::scripted(
            vec![Outcome::AnimationErr, Outcome::AnimationOk],
            media_fetch_error,
        );
        let anim_ctx = stores.ctx(&anim_sender);
        let err = send_animation(&anim_ctx, &anim_task)
            .await
            .expect_err("cached animation must fail without upload fallback");
        assert!(matches!(err, SendError::Permanent { .. }));
        assert_eq!(anim_sender.calls(), vec!["send_animation"]);
    }

    /// H9 + H10 end-to-end regression through `send_media_sequence_with`:
    /// verifies (1) mixed `[Photo0, Document1, Video2]` via upload keeps
    /// `message_ids[0]` as captioned `Photo0` while `sent_items` pairs every
    /// item by original index, and (2) a >45 MiB multipart split that fails
    /// retryably on sub-batch 2 retains sub-batch 1's `sent_items` across
    /// `send_batch_via_upload` -> `advance_partial_batch` -> retry.
    #[tokio::test]
    async fn upload_pipeline_preserves_reordered_pairing_and_split_partial_sent_items() {
        let dir = tempfile::tempdir().unwrap();
        let photo_path = dir.path().join("p0.jpg");
        let video_path = dir.path().join("v2.mp4");
        std::fs::write(&photo_path, b"jpg").unwrap();
        std::fs::write(&video_path, b"mp4").unwrap();

        let stores = TestStores::new();

        // 1. Reordered [Photo0, Document1(FileId), Video2] through upload_and_record_batch.
        let reordered_task = Task::SendMediaSequence {
            meta: default_meta("cap"),
            media_batches: vec![vec![
                photo_item(photo_path.to_str().unwrap(), false, false),
                MediaItemPayload::Document {
                    media: MediaRef::FileId("BQAC-doc1".into()),
                },
                MediaItemPayload::Video {
                    media: MediaRef::Source(video_path.to_str().unwrap().into()),
                    has_spoiler: false,
                    thumbnail: None,
                    fallback_url: None,
                },
            ]],
            batch_index: 0,
            sent_message_ids: vec![],
            sent_items: vec![],
        };
        let sender = MockSender::ok(vec![Outcome::GroupOkTyped, Outcome::DocumentOkTyped]);
        let ctx = stores.ctx(&sender);
        let outcome = send_media_sequence_with(&ctx, &reordered_task, |_| true)
            .await
            .expect("mixed [Photo, Document, Video] upload should succeed");
        assert_eq!(sender.calls(), vec!["send_media_group", "send_document"]);
        assert_eq!(sender.doc_files(), vec!["BQAC-doc1"]);
        assert_eq!(outcome.message_ids, vec![100, 101, 102]);
        assert_eq!(outcome.sent_items.len(), 3);
        assert_eq!(outcome.sent_items[0].message_id, 100);
        assert_eq!(outcome.sent_items[0].kind, CachedMediaKind::Photo);
        assert_eq!(outcome.sent_items[0].file_id, "photo-fid-100");
        assert!(!outcome.sent_items[0].is_document);

        assert_eq!(outcome.sent_items[1].message_id, 102);
        assert_eq!(outcome.sent_items[1].kind, CachedMediaKind::Photo);
        assert_eq!(outcome.sent_items[1].file_id, "doc-fid-102");
        assert!(outcome.sent_items[1].is_document);

        assert_eq!(outcome.sent_items[2].message_id, 101);
        assert_eq!(outcome.sent_items[2].kind, CachedMediaKind::Video);
        assert_eq!(outcome.sent_items[2].file_id, "video-fid-101");
        assert!(!outcome.sent_items[2].is_document);

        // 2. Split upload (>45 MiB across two 25 MiB sparse local files):
        //    sub-batch 1 succeeds, sub-batch 2 fails retryably, retry completes with both sent_items.
        let big1 = dir.path().join("big1.mp4");
        let big2 = dir.path().join("big2.mp4");
        for path in [&big1, &big2] {
            let f = std::fs::File::create(path).unwrap();
            f.set_len(25 * 1024 * 1024).unwrap();
        }
        let split_task = Task::SendMediaSequence {
            meta: default_meta("split cap"),
            media_batches: vec![vec![
                MediaItemPayload::Video {
                    media: MediaRef::Source(big1.to_str().unwrap().into()),
                    has_spoiler: false,
                    thumbnail: None,
                    fallback_url: None,
                },
                MediaItemPayload::Video {
                    media: MediaRef::Source(big2.to_str().unwrap().into()),
                    has_spoiler: false,
                    thumbnail: None,
                    fallback_url: None,
                },
            ]],
            batch_index: 0,
            sent_message_ids: vec![],
            sent_items: vec![],
        };
        let split_sender =
            MockSender::scripted(vec![Outcome::GroupOkTyped, Outcome::GroupErr], || {
                teloxide::RequestError::RetryAfter(teloxide::types::Seconds::from_seconds(4))
            });
        let split_ctx = stores.ctx(&split_sender);
        let retry_task = match send_media_sequence_with(&split_ctx, &split_task, |_| true).await {
            Err(SendError::Retryable { task, .. }) => *task,
            other => panic!("expected Retryable after sub-batch 2 failure, got {other:?}"),
        };
        match &retry_task {
            Task::SendMediaSequence {
                media_batches,
                sent_message_ids,
                sent_items,
                ..
            } => {
                assert_eq!(media_batches[0].len(), 1);
                assert_eq!(sent_message_ids, &vec![100]);
                assert_eq!(sent_items.len(), 1);
                assert_eq!(sent_items[0].message_id, 100);
                assert_eq!(sent_items[0].file_id, "video-fid-100");
                assert_eq!(sent_items[0].kind, CachedMediaKind::Video);
            }
            other => panic!("expected SendMediaSequence, got {other:?}"),
        }

        let resume_sender = MockSender::ok(vec![Outcome::GroupOkTyped]);
        let resume_ctx = stores.ctx(&resume_sender);
        let resumed = send_media_sequence_with(&resume_ctx, &retry_task, |_| true)
            .await
            .expect("retry of second split sub-batch should succeed");
        assert!(resume_sender.captions().is_empty());
        assert_eq!(resumed.message_ids, vec![100, 100]);
        assert_eq!(resumed.sent_items.len(), 2);
        assert_eq!(resumed.sent_items[0].file_id, "video-fid-100");
        assert_eq!(resumed.sent_items[1].file_id, "video-fid-100");
    }

    #[tokio::test]
    async fn header_gated_media_skips_initial_url_send_for_group_and_animation() {
        let dir = tempfile::tempdir().unwrap();
        let photo_file = dir.path().join("media.jpg");
        std::fs::write(&photo_file, b"not-a-real-jpeg").unwrap();
        let gif_file = dir.path().join("gif.mp4");
        std::fs::write(&gif_file, b"not-a-real-mp4").unwrap();

        // Only ONE GroupOk outcome is scripted: attempting a URL send before
        // upload would fail or make a second call.
        let group_sender = MockSender::ok(vec![Outcome::GroupOk]);
        let stores = TestStores::new();
        let group_ctx = stores.ctx(&group_sender);
        let group_task = sequence_task(photo_file.to_str().unwrap());
        send_media_sequence_with(&group_ctx, &group_task, |_| true)
            .await
            .expect("direct upload group send should succeed on first API call");
        assert_eq!(group_sender.calls(), vec!["send_media_group"]);

        let anim_sender = MockSender::ok(vec![Outcome::AnimationOk]);
        let anim_ctx = stores.ctx(&anim_sender);
        let mut anim_task = animation_task(gif_file.to_str().unwrap());
        if let Task::SendAnimation { meta, .. } = &mut anim_task {
            meta.source_url = "https://www.pixiv.net/artworks/1".into();
        }
        send_animation_with(&anim_ctx, &anim_task, |_| true)
            .await
            .expect("direct upload animation send should succeed on first API call");
        assert_eq!(anim_sender.calls(), vec!["send_animation"]);
    }

    #[tokio::test]
    async fn resumed_batch_zero_with_sent_ids_omits_duplicate_caption() {
        let sender = MockSender::ok(vec![Outcome::GroupOk]);
        let stores = TestStores::new();
        let ctx = stores.ctx(&sender);
        let mut task = sequence_task("https://cdn.example/remaining.jpg");
        if let Task::SendMediaSequence {
            sent_message_ids, ..
        } = &mut task
        {
            sent_message_ids.push(42);
        }

        let outcome = send_media_sequence(&ctx, &task).await.unwrap();
        assert_eq!(outcome.message_ids, vec![42]);
        assert!(
            sender.captions().is_empty(),
            "caption was already delivered on sent[0]: {:?}",
            sender.captions()
        );
    }

    #[tokio::test]
    async fn multi_batch_partial_failure_resumes_at_failed_batch_without_re_captioning() {
        let mut task = sequence_task("https://cdn.example/1.jpg");
        if let Task::SendMediaSequence { media_batches, .. } = &mut task {
            *media_batches = vec![
                vec![photo_item("https://cdn.example/1.jpg", false, false)],
                vec![photo_item("https://cdn.example/2.jpg", false, false)],
            ];
        }
        let sender = MockSender::scripted(vec![Outcome::GroupOk, Outcome::GroupErr], || {
            teloxide::RequestError::RetryAfter(teloxide::types::Seconds::from_seconds(3))
        });
        let stores = TestStores::new();
        let ctx = stores.ctx(&sender);

        let retry_task = match send_media_sequence(&ctx, &task).await {
            Err(SendError::Retryable {
                delay_seconds,
                task,
            }) => {
                assert_eq!(delay_seconds, 3.0);
                *task
            }
            other => panic!("expected Retryable on second batch, got {other:?}"),
        };
        assert_eq!(sender.captions(), vec!["cap"]);
        match &retry_task {
            Task::SendMediaSequence { batch_index, .. } => {
                assert_eq!(*batch_index, 1);
            }
            other => panic!("expected SendMediaSequence, got {other:?}"),
        }

        let resume_sender = MockSender::ok(vec![Outcome::GroupOk]);
        let resume_ctx = stores.ctx(&resume_sender);
        send_media_sequence(&resume_ctx, &retry_task).await.unwrap();
        assert_eq!(resume_sender.calls(), vec!["send_media_group"]);
        assert!(
            resume_sender.captions().is_empty(),
            "resumed batch 1 must omit duplicate caption"
        );
    }

    #[tokio::test]
    async fn cached_animation_sends_by_file_id_and_quotes_long_caption() {
        let long = "文".repeat(250);
        let caption =
            format!("https://x.com/u/status/1\n<a href=\"https://x.com/u\">me</a>: {long}");
        let mut meta = default_meta(&caption);
        meta.cache_data = Some(CachedPost {
            url: "https://x.com/u/status/1".into(),
            caption,
            title: String::new(),
            content: long,
            author: "me".into(),
            author_url: "https://x.com/u".into(),
            tags: String::new(),
            sensitive: false,
            media: vec![CachedMedia::new(
                CachedMediaKind::Animation,
                "CgAC-file-id",
                "https://v/1.mp4",
            )],
            alias_keys: vec![],
            pre_escaped: false,
        });
        let task = Task::SendAnimation {
            meta,
            animation: MediaItemPayload::Animation {
                media: MediaRef::FileId("CgAC-file-id".into()),
                has_spoiler: false,
            },
        };
        let sender = MockSender::ok(vec![Outcome::AnimationOk]);
        let stores = TestStores::new();
        let ctx = stores.ctx(&sender);

        let outcome = send_animation(&ctx, &task).await.unwrap();
        assert_eq!(outcome.message_ids, vec![MockSender::SENT_ID]);
        assert_eq!(sender.calls(), vec!["send_animation"]);
        assert!(
            sender.captions()[0].contains("<blockquote expandable>"),
            "{:?}",
            sender.captions()
        );
    }

    #[test]
    fn task_local_media_paths_filters_remote_and_file_ids() {
        let mut seq = sequence_task("/tmp/local_1.mp4");
        if let Task::SendMediaSequence { media_batches, .. } = &mut seq {
            media_batches[0].push(photo_item("https://cdn/remote.jpg", false, false));
            media_batches[0].push(photo_item("AgAC-id", false, true));
        }
        assert_eq!(
            seq.local_media_paths(),
            vec![std::path::Path::new("/tmp/local_1.mp4")]
        );
        assert_eq!(
            animation_task("/tmp/local_anim.mp4").local_media_paths(),
            vec![std::path::Path::new("/tmp/local_anim.mp4")]
        );
        assert!(
            animation_task("https://cdn/anim.mp4")
                .local_media_paths()
                .is_empty()
        );
        assert!(forward_task(vec![1, 2]).local_media_paths().is_empty());
    }

    #[test]
    fn collect_file_ids_picks_largest_photo_preserves_http_urls_and_skips_mismatches() {
        let photo_msg: Message = serde_json::from_value(serde_json::json!({
            "message_id": 10,
            "date": 0,
            "chat": { "id": 1, "type": "private" },
            "photo": [
                { "file_id": "small-id", "file_unique_id": "u1", "width": 90, "height": 90 },
                { "file_id": "large-id", "file_unique_id": "u2", "width": 1200, "height": 900 }
            ]
        }))
        .unwrap();
        let video_msg: Message = serde_json::from_value(serde_json::json!({
            "message_id": 11,
            "date": 0,
            "chat": { "id": 1, "type": "private" },
            "video": {
                "file_id": "video-id",
                "file_unique_id": "u3",
                "width": 640,
                "height": 360,
                "duration": 5,
                "mime_type": "video/mp4"
            }
        }))
        .unwrap();
        let anim_msg: Message = serde_json::from_value(serde_json::json!({
            "message_id": 12,
            "date": 0,
            "chat": { "id": 1, "type": "private" },
            "animation": {
                "file_id": "anim-id",
                "file_unique_id": "u4",
                "width": 320,
                "height": 240,
                "duration": 2,
                "mime_type": "video/mp4"
            }
        }))
        .unwrap();
        let text_only_msg: Message = serde_json::from_value(serde_json::json!({
            "message_id": 13,
            "date": 0,
            "chat": { "id": 1, "type": "private" },
            "text": "no media"
        }))
        .unwrap();

        let batch = vec![
            MediaItemPayload::Photo {
                media: MediaRef::Source("https://cdn/orig.jpg".into()),
                has_spoiler: false,
                fallback_url: Some("https://cdn/small.jpg".into()),
            },
            MediaItemPayload::Video {
                media: MediaRef::Source("/tmp/local_remux.mp4".into()),
                has_spoiler: false,
                thumbnail: Some("https://cdn/thumb.jpg".into()),
                fallback_url: Some("/tmp/local_fallback.mp4".into()),
            },
            MediaItemPayload::Animation {
                media: MediaRef::Source("https://cdn/a.mp4".into()),
                has_spoiler: false,
            },
            photo_item("https://cdn/missing.jpg", false, false),
        ];

        let mut out = Vec::new();
        collect_file_ids(
            &[photo_msg, video_msg, anim_msg, text_only_msg],
            &batch,
            None,
            &mut out,
        );
        assert_eq!(out.len(), 3, "mismatched/text-only message must be skipped");
        assert_eq!(out[0].kind, CachedMediaKind::Photo);
        assert_eq!(out[0].file_id, "large-id");
        assert_eq!(out[0].url, "https://cdn/orig.jpg");
        assert_eq!(
            out[0].fallback_url.as_deref(),
            Some("https://cdn/small.jpg")
        );

        assert_eq!(out[1].kind, CachedMediaKind::Video);
        assert_eq!(out[1].file_id, "video-id");
        assert_eq!(
            out[1].url, "",
            "local video path must not persist as source url"
        );
        assert_eq!(
            out[1].fallback_url, None,
            "local fallback path must be dropped"
        );
        assert_eq!(
            out[1].thumbnail_url.as_deref(),
            Some("https://cdn/thumb.jpg")
        );

        assert_eq!(out[2].kind, CachedMediaKind::Animation);
        assert_eq!(out[2].file_id, "anim-id");
        assert_eq!(out[2].url, "https://cdn/a.mp4");
    }
}
