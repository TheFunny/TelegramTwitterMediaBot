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
use upload::{PreparedItem, PreparedMedia, prepare_upload_item, send_batch_via_upload};

// The crate-facing API of this module lives in its submodules; re-export the
// parts other modules use so call sites stay `send::x`.
pub(crate) use post_send::{
    CALLBACK_FORWARD, CALLBACK_SKIP, CALLBACK_TEMPLATE_PREFIX, KEEP_ALIVE, MAX_CALLBACK_DATA_BYTES,
    Settled, dead_letter_notify, edit_prompt_expired_text, enqueue_retry, handle_task,
    notify_failure, post_send_actions, settle_task,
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
}

impl MediaItemPayload {
    /// The item's media reference, whatever kind of item it is.
    pub(crate) fn media_ref(&self) -> &MediaRef {
        match self {
            MediaItemPayload::Photo { media, .. }
            | MediaItemPayload::Video { media, .. }
            | MediaItemPayload::Animation { media, .. } => media,
        }
    }

    fn fallback_url(&self) -> Option<&str> {
        match self {
            MediaItemPayload::Photo { fallback_url, .. }
            | MediaItemPayload::Video { fallback_url, .. } => fallback_url.as_deref(),
            MediaItemPayload::Animation { .. } => None,
        }
    }

    /// The cover-frame URL for videos (used by the upload fallback, which
    /// otherwise drops the thumbnail the URL-send path applies).
    fn thumbnail_url(&self) -> Option<&str> {
        match self {
            MediaItemPayload::Video { thumbnail, .. } => thumbnail.as_deref(),
            MediaItemPayload::Photo { .. } | MediaItemPayload::Animation { .. } => None,
        }
    }
}

/// Common delivery and caching metadata shared by [`Task::SendMediaSequence`]
/// and [`Task::SendAnimation`]. Flattened on the wire (`#[serde(flatten)]`) so
/// existing SQLite task rows keep the exact same JSON schema.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct SendMeta {
    pub chat_id: i64,
    pub reply_to_message_id: i64,
    pub caption: String,
    pub source_url: String,
    pub edit_before_forward: bool,
    pub forward_channel_id: Option<i64>,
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
    },
    SendAnimation {
        #[serde(flatten)]
        meta: SendMeta,
        animation: MediaItemPayload,
    },
    ForwardMessages {
        from_chat_id: i64,
        to_chat_id: i64,
        message_ids: Vec<i64>,
        #[serde(default)]
        forward_offset: usize,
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
pub(crate) struct Delivery {
    pub chat_id: i64,
    pub reply_to_message_id: i64,
    pub edit_before_forward: bool,
    pub forward_channel_id: Option<i64>,
    pub notify_chat_id: Option<i64>,
    pub notify_message_id: Option<i64>,
    pub locale: Option<Locale>,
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
        let meta = SendMeta {
            chat_id: delivery.chat_id,
            reply_to_message_id: delivery.reply_to_message_id,
            caption,
            source_url,
            edit_before_forward: delivery.edit_before_forward,
            forward_channel_id: delivery.forward_channel_id,
            notify_chat_id: delivery.notify_chat_id,
            notify_message_id: delivery.notify_message_id,
            cache_data,
            locale: delivery.locale,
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
            let items = items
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
            Task::SendMediaSequence {
                meta,
                // Photos first so a mixed photo+video group starts with a photo
                // (Telegram's sendMediaGroup rule); order within each kind is kept.
                media_batches: chunk_media_items(photos_first(items)),
                // A fresh delivery: nothing of this payload has been sent.
                batch_index: 0,
                sent_message_ids: vec![],
            }
        }
    }

    pub(crate) fn send_meta(&self) -> Option<&SendMeta> {
        match self {
            Task::SendMediaSequence { meta, .. } | Task::SendAnimation { meta, .. } => Some(meta),
            Task::ForwardMessages { .. } => None,
        }
    }

    pub(crate) fn delivery(&self) -> Option<Delivery> {
        let meta = self.send_meta()?;
        Some(Delivery {
            chat_id: meta.chat_id,
            reply_to_message_id: meta.reply_to_message_id,
            edit_before_forward: meta.edit_before_forward,
            forward_channel_id: meta.forward_channel_id,
            notify_chat_id: meta.notify_chat_id,
            notify_message_id: meta.notify_message_id,
            locale: meta.locale,
        })
    }

    fn cache_data(&self) -> Option<&CachedPost> {
        self.send_meta().and_then(|m| m.cache_data.as_ref())
    }

    pub(crate) fn source_url(&self) -> Option<&str> {
        self.send_meta().map(|m| m.source_url.as_str())
    }

    pub(crate) fn locale(&self) -> Option<Locale> {
        match self {
            Task::SendMediaSequence { meta, .. } | Task::SendAnimation { meta, .. } => meta.locale,
            Task::ForwardMessages { locale, .. } => *locale,
        }
    }

    /// True when the media payloads are Telegram file ids from the link cache
    /// (a cached file id that goes permanently bad should be dropped so the
    /// next request re-fetches).
    fn is_cached_send(&self) -> bool {
        self.cache_data().is_some_and(|c| !c.media.is_empty())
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
            Task::ForwardMessages { .. } => Vec::new(),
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
    }
}

fn kind_of_item(item: &MediaItemPayload) -> CachedMediaKind {
    match item {
        MediaItemPayload::Photo { .. } => CachedMediaKind::Photo,
        MediaItemPayload::Video { .. } => CachedMediaKind::Video,
        MediaItemPayload::Animation { .. } => CachedMediaKind::Animation,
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

/// Collects the Telegram file ids of a sent media group, aligned to the
/// batch's items.
fn collect_file_ids(messages: &[Message], batch: &[MediaItemPayload], out: &mut Vec<CachedMedia>) {
    for (message, item) in messages.iter().zip(batch.iter()) {
        if let Some(file_id) = file_id_of_message(message, item) {
            let fallback_url = item
                .fallback_url()
                .filter(|u| is_http_url(u))
                .map(str::to_string);
            let thumbnail_url = item
                .thumbnail_url()
                .filter(|u| is_http_url(u))
                .map(str::to_string);
            out.push(CachedMedia {
                kind: kind_of_item(item),
                file_id,
                url: replayable_cache_url(item_url(item)),
                fallback_url,
                thumbnail_url,
            });
        }
    }
}

/// Telegram's `sendMediaGroup` accepts 2–10 items per group; 10 (not the older
/// 9) means a 10-image post arrives as one album instead of two messages.
pub const MAX_MEDIA_GROUP: usize = 10;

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
        MediaItemPayload::Video { .. } | MediaItemPayload::Animation { .. } => 1,
    });
    items
}

/// Exponential backoff with jitter, capped at 30s.
pub fn retry_delay_seconds(attempts: u32) -> f64 {
    let jitter: f64 = rand::random_range(0.2..0.8);
    (2f64.powi(attempts as i32) + jitter).min(30.0)
}

fn updated_sequence_task(task: &Task, batch_index: usize, sent_message_ids: Vec<i64>) -> Task {
    let mut updated = task.clone();
    match &mut updated {
        Task::SendMediaSequence {
            batch_index: index,
            sent_message_ids: ids,
            ..
        } => {
            *index = batch_index;
            *ids = sent_message_ids;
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

/// True when a batch contains a header-gated source URL and has no cached
/// Telegram file ids (which `send_batch_via_upload` cannot re-upload).
fn batch_needs_direct_upload(
    batch: &[MediaItemPayload],
    needs_upload: fn(&MediaItemPayload) -> bool,
) -> bool {
    batch.iter().any(needs_upload)
        && batch
            .iter()
            .all(|item| !matches!(item.media_ref(), MediaRef::FileId(_)))
}

/// Sends the media batches starting at `task.batch_index`, extending
/// `sent_message_ids`. Returns all sent message ids on full success; on
/// failure returns a [`SendError`] whose task carries the resumed state.
pub async fn send_media_sequence(ctx: &AppContext<'_>, task: &Task) -> Result<Vec<i64>, SendError> {
    send_media_sequence_with(ctx, task, item_needs_direct_upload).await
}

async fn send_media_sequence_with(
    ctx: &AppContext<'_>,
    task: &Task,
    needs_direct_upload: fn(&MediaItemPayload) -> bool,
) -> Result<Vec<i64>, SendError> {
    let Task::SendMediaSequence {
        meta,
        media_batches,
        batch_index,
        sent_message_ids,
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
    let caption = quote_long_caption(caption, &text, ctx.config.caption_quote_text_chars);
    let mut sent = sent_message_ids.clone();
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
            Some(caption.as_ref())
        } else {
            None
        };
        if batch_needs_direct_upload(batch, needs_direct_upload) {
            log::debug!(
                "batch {idx} for [key={}] chat={chat_id} requires site headers; uploading directly",
                log_key(&meta.source_url)
            );
            match send_batch_via_upload(
                ctx.sender,
                chat_id,
                reply_to,
                batch,
                caption,
                updated_sequence_task(task, idx, sent.clone()),
            )
            .await
            {
                Ok(messages) => {
                    collect_file_ids(&messages, batch, &mut cached_media);
                    sent.extend(messages.into_iter().map(|m| m.id.0 as i64));
                    continue;
                }
                Err(e) => return Err(e),
            }
        }
        let items = match build_media_group(batch, caption) {
            Ok(items) => items,
            Err(message) => {
                return Err(SendError::Permanent {
                    message,
                    task: Box::new(updated_sequence_task(task, idx, sent)),
                });
            }
        };
        match ctx
            .sender
            .send_media_group(ChatId(chat_id), MessageId(reply_to as i32), items)
            .await
        {
            Ok(messages) => {
                log::debug!(
                    "media group batch {idx}/{} sent ({} item(s))",
                    media_batches.len(),
                    batch.len()
                );
                collect_file_ids(&messages, batch, &mut cached_media);
                sent.extend(messages.into_iter().map(|m| m.id.0 as i64));
            }
            Err(RequestError::Api(api)) if is_media_fetch_failure(&api) || is_size_error(&api) => {
                log::warn!(
                    "Telegram could not fetch media for batch {idx} [key={}] chat={chat_id} ({}), downloading and reuploading",
                    log_key(&meta.source_url),
                    crate::handlers::log_escape(&api.to_string())
                );
                match send_batch_via_upload(
                    ctx.sender,
                    chat_id,
                    reply_to,
                    batch,
                    caption,
                    updated_sequence_task(task, idx, sent.clone()),
                )
                .await
                {
                    Ok(messages) => {
                        collect_file_ids(&messages, batch, &mut cached_media);
                        sent.extend(messages.into_iter().map(|m| m.id.0 as i64));
                    }
                    Err(e) => return Err(e),
                }
            }
            Err(e) => {
                return Err(classify_to_send_error(
                    &e,
                    updated_sequence_task(task, idx, sent),
                    "media fetch failed",
                ));
            }
        }
    }
    let expected_items: usize = media_batches.iter().map(Vec::len).sum();
    if fresh_send && cached_media.len() == expected_items {
        cache_sent_task(ctx, task, cached_media).await;
    }
    Ok(sent)
}

async fn send_animation_via_upload(
    ctx: &AppContext<'_>,
    task: &Task,
    meta: &SendMeta,
    animation: &MediaItemPayload,
    caption: &str,
) -> Result<Vec<i64>, SendError> {
    let (media_url, has_spoiler) = match animation {
        MediaItemPayload::Animation { has_spoiler, .. } => (item_url(animation), *has_spoiler),
        MediaItemPayload::Photo { .. } | MediaItemPayload::Video { .. } => {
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
            let PreparedMedia::GroupItem(boxed) = media else {
                unreachable!("an Animation payload prepares to InputMedia::Animation")
            };
            let InputMedia::Animation(animation) = *boxed else {
                unreachable!("an Animation payload prepares to InputMedia::Animation")
            };
            // Hold the temp file until the request completes.
            let _keep_alive = keep_alive;
            match ctx
                .sender
                .send_animation(
                    ChatId(meta.chat_id),
                    MessageId(meta.reply_to_message_id as i32),
                    caption,
                    has_spoiler,
                    animation.media,
                )
                .await
            {
                Ok(message) => {
                    let id = message.id.0 as i64;
                    cache_animation_send(ctx, task, &message, media_url).await;
                    Ok(vec![id])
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
pub async fn send_animation(ctx: &AppContext<'_>, task: &Task) -> Result<Vec<i64>, SendError> {
    send_animation_with(ctx, task, item_needs_direct_upload).await
}

async fn send_animation_with(
    ctx: &AppContext<'_>,
    task: &Task,
    needs_direct_upload: fn(&MediaItemPayload) -> bool,
) -> Result<Vec<i64>, SendError> {
    let Task::SendAnimation { meta, animation } = task else {
        unreachable!("send_animation requires a SendAnimation task")
    };
    let chat_id = meta.chat_id;
    let reply_to = meta.reply_to_message_id;
    let caption = &meta.caption;
    // Same long-post quoting as the media-group path (see
    // `quote_long_caption`); both sends below share this string.
    let text = task_text(task);
    let caption = quote_long_caption(caption, &text, ctx.config.caption_quote_text_chars);
    let (media_url, has_spoiler) = match animation {
        MediaItemPayload::Animation { has_spoiler, .. } => (item_url(animation), *has_spoiler),
        MediaItemPayload::Photo { .. } | MediaItemPayload::Video { .. } => {
            unreachable!("SendAnimation carries an Animation payload")
        }
    };
    if needs_direct_upload(animation) {
        log::debug!(
            "animation for [key={}] chat={chat_id} requires site headers; uploading directly",
            log_key(&meta.source_url)
        );
        return send_animation_via_upload(ctx, task, meta, animation, &caption).await;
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
            MessageId(reply_to as i32),
            &caption,
            has_spoiler,
            url_file,
        )
        .await
    {
        Ok(message) => {
            let id = message.id.0 as i64;
            cache_animation_send(ctx, task, &message, media_url).await;
            Ok(vec![id])
        }
        Err(RequestError::Api(api)) if is_media_fetch_failure(&api) || is_size_error(&api) => {
            log::warn!(
                "Telegram could not fetch animation URL for [key={}] chat={chat_id} ({}), downloading and reuploading",
                log_key(&meta.source_url),
                crate::handlers::log_escape(&api.to_string())
            );
            send_animation_via_upload(ctx, task, meta, animation, &caption).await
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
        message_ids,
        forward_offset,
        ..
    } = task
    else {
        unreachable!("forward_messages requires a ForwardMessages task")
    };
    let mut offset = (*forward_offset).min(message_ids.len());
    while offset < message_ids.len() {
        let end = (offset + 100).min(message_ids.len());
        let ids = message_ids[offset..end]
            .iter()
            .copied()
            .map(|id| MessageId(id as i32))
            .collect();
        if let Err(e) = ctx
            .sender
            .copy_messages(ChatId(*to_chat_id), ChatId(*from_chat_id), ids)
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
        "copied {} message(s) chat={from_chat_id} channel={to_chat_id}",
        message_ids.len()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::post_send::{build_edit_markup, cache_sent_task};
    use super::upload::sniff_ext;
    use super::*;
    use crate::ctx::test_support::{TestStores, api_error, cached_photo, photo_item};
    use std::collections::HashMap;
    use std::time::Duration;
    use teloxide::ApiError;

    /// The two multipart upload caps, pinned where the bot draws them: photos
    /// are the 10 MiB case, everything else the 50 MB one. A single cap for
    /// both refused to download a 10–50 MB video that Telegram would have
    /// accepted (and a video has no smaller variant to fall back to).
    #[test]
    fn upload_caps_match_telegrams_limits() {
        const { assert!(crate::photo::MAX_UPLOAD_BYTES == 10 * 1024 * 1024) };
        const { assert!(super::upload::MAX_MEDIA_UPLOAD_BYTES == 50 * 1024 * 1024) };
        const { assert!(crate::photo::MAX_PHOTO_DOWNLOAD_BYTES <= crate::photo::MAX_DECODE_BYTES) };
    }

    #[test]
    fn oversized_photo_boundary() {
        // The empirical Telegram limit: sum 10000 passes, 10001 fails. Pinned
        // cross-crate because `photo.rs` and `upload.rs` both branch on it.
        // Const-block asserts so clippy's assertions_on_constants stays quiet.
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
    fn edit_markup_lists_templates_sorted_then_confirm() {
        // Six names: a HashMap walk would land on this order by chance only
        // 1 time in 720.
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
        // Telegram rejects a keyboard over 100 buttons, which would drop the
        // whole prompt; the cap keeps it well under that.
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
            super::post_send::MAX_TEMPLATE_BUTTONS + 2,
            "the cap plus the confirm/skip pair"
        );
        // Names are folded, not one per row.
        assert_eq!(keyboard.inline_keyboard[0].len(), 3);
        assert_eq!(keyboard.inline_keyboard.last().unwrap().len(), 2);
        assert_eq!(
            templates
                .len()
                .saturating_sub(super::post_send::MAX_TEMPLATE_BUTTONS),
            140
        );
        // Under the cap nothing is hidden and every name gets a button.
        let few: HashMap<String, String> = (0..4)
            .map(|i| (format!("t{i}"), "[]".to_string()))
            .collect();
        assert_eq!(
            few.len()
                .saturating_sub(super::post_send::MAX_TEMPLATE_BUTTONS),
            0
        );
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
        // A send failure names the post (the cache key) and the cause, so the
        // user knows which of their links died.
        let task = sequence_task("https://x.com/u/status/1");
        let text =
            super::post_send::failure_text(Locale::En, task.source_url(), "retries exhausted");
        assert!(text.contains("twitter:1"), "{text}");
        assert!(text.contains("retries exhausted"), "{text}");

        // A channel-forward failure has no source URL: it must not claim a
        // post failed.
        let forward = Task::ForwardMessages {
            from_chat_id: 1,
            to_chat_id: 2,
            message_ids: vec![1],
            forward_offset: 0,
            notify_chat_id: None,
            notify_message_id: None,
            locale: None,
        };
        let text =
            super::post_send::failure_text(Locale::En, forward.source_url(), "chat not found");
        assert!(text.starts_with("Forward failed permanently"), "{text}");
        assert!(text.contains("chat not found"), "{text}");
    }

    #[test]
    fn edit_prompt_text_states_the_ttl_and_the_confirm_requirement() {
        use std::time::Duration;

        let text = super::post_send::edit_prompt_text(Locale::En, Duration::from_secs(24 * 3600));
        assert!(text.contains("Expires in 24h"), "{text}");
        assert!(text.contains("Confirm"), "{text}");
        // The wording of the whole point: no Confirm, no forward.
        assert!(text.contains("Nothing is forwarded"), "{text}");
        // Sub-hour TTLs must not render "0h".
        assert!(
            super::post_send::edit_prompt_text(Locale::En, Duration::from_secs(90))
                .contains("Expires in 1m")
        );
        assert!(
            super::post_send::edit_prompt_text(Locale::En, Duration::from_secs(30))
                .contains("Expires in 30s")
        );
    }

    #[test]
    fn is_media_fetch_failure_matches_markers() {
        for description in [
            "Bad Request: WEBPAGE_MEDIA_EMPTY",
            "Bad Request: media_empty",
            "Bad Request: EMPTY_WEB_MEDIA",
            "Bad Request: webpage_curl_failed",
            "Bad Request: request timeout",
            // Telegram sends the code in upper case; the comparison is against
            // the lower-cased description.
            "Bad Request: PHOTO_INVALID_DIMENSIONS: width and height must be <= 10000",
        ] {
            let api = ApiError::Unknown(description.to_string());
            assert!(is_media_fetch_failure(&api), "{description}");
        }
        for description in [
            "Bad Request: message is not modified",
            "Forbidden: bot was blocked by the user",
        ] {
            let api = ApiError::Unknown(description.to_string());
            assert!(!is_media_fetch_failure(&api), "{description}");
        }
    }

    #[test]
    fn is_media_fetch_failure_matches_the_single_media_url_description() {
        // `sendPhoto`/`sendAnimation`-style URL sends answer with this one
        // instead of the `webpage_*` markers; without it the URL send failed
        // permanently instead of going through the reupload fallback.
        let api = ApiError::Unknown("Bad Request: failed to get HTTP URL content".into());
        assert!(is_media_fetch_failure(&api));
    }

    #[test]
    fn is_size_error_matches_known_errors() {
        // 413 upload cap.
        let e = ApiError::RequestEntityTooLarge;
        assert!(is_size_error(&e), "{e:?}");
        // Unknown descriptions with size wording.
        for description in [
            "Bad Request: file is too large",
            "Bad Request: media is too big",
            "Bad Request: url file size is too big",
        ] {
            let api = ApiError::Unknown(description.to_string());
            assert!(is_size_error(&api), "{description}");
        }
        // Unrelated errors must not match.
        for description in [
            "Bad Request: WEBPAGE_MEDIA_EMPTY",
            "Bad Request: message is not modified",
        ] {
            let api = ApiError::Unknown(description.to_string());
            assert!(!is_size_error(&api), "{description}");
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
    fn classification_mapping() {
        use teloxide::types::Seconds;
        // RetryAfter -> Retryable with its delay
        let e = RequestError::RetryAfter(Seconds::from_seconds(7));
        assert!(matches!(
            classify_request_error(&e),
            Classification::Retryable { delay_seconds } if delay_seconds == 7.0
        ));
        // Api error -> Permanent
        let e = RequestError::Api(ApiError::Unknown("Bad Request: something".into()));
        assert!(matches!(
            classify_request_error(&e),
            Classification::Permanent { .. }
        ));
        // Api media-fetch marker -> MediaFetchFailure
        let e = RequestError::Api(ApiError::Unknown("Bad Request: WEBPAGE_MEDIA_EMPTY".into()));
        assert!(matches!(
            classify_request_error(&e),
            Classification::MediaFetchFailure
        ));
        // A server-error description (teloxide drops the HTTP status, so a
        // JSON 5xx arrives as an unknown description) -> Retryable. Without
        // this a Telegram 502 dead-lettered the post.
        let e = RequestError::Api(ApiError::Unknown("Internal Server Error".into()));
        assert!(matches!(
            classify_request_error(&e),
            Classification::Retryable { .. }
        ));
        // An HTML/proxy error page in place of the API's JSON -> Retryable.
        let e = RequestError::InvalidJson {
            source: std::sync::Arc::new(
                serde_json::from_str::<serde_json::Value>("<html>502</html>").unwrap_err(),
            ),
            raw: "<html>502 Bad Gateway</html>".into(),
        };
        assert!(matches!(
            classify_request_error(&e),
            Classification::Retryable { .. }
        ));
        // A JSON body of the wrong shape is a type mismatch, not a transport
        // problem: still permanent.
        // (The `source` is only ever rendered, so an unrelated parse error
        // stands in for the shape mismatch; `raw` is what the classifier reads.)
        let e = RequestError::InvalidJson {
            source: std::sync::Arc::new(
                serde_json::from_str::<serde_json::Value>("x").unwrap_err(),
            ),
            raw: "{\"ok\":true,\"result\":true}".into(),
        };
        assert!(matches!(
            classify_request_error(&e),
            Classification::Permanent { .. }
        ));
        // MigrateToChatId -> Permanent
        let e = RequestError::MigrateToChatId(ChatId(123));
        assert!(matches!(
            classify_request_error(&e),
            Classification::Permanent { .. }
        ));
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
    fn media_item_payload_serde_tags() {
        let photo = photo_item("https://a/b.jpg", false, false);
        let json = serde_json::to_value(&photo).unwrap();
        assert_eq!(json["kind"], "photo");
    }

    #[test]
    fn sniff_ext_detects_formats() {
        assert_eq!(sniff_ext(&[0xFF, 0xD8, 0xFF, 0xE0]), "jpg");
        assert_eq!(sniff_ext(b"\x89PNG\r\n\x1a\n"), "png");
        assert_eq!(sniff_ext(b"RIFF\x00\x00\x00\x00WEBPVP8 "), "webp");
        assert_eq!(sniff_ext(b"GIF89a"), "gif");
        assert_eq!(sniff_ext(b"\x00\x00\x00\x18ftypisom"), "mp4");
        assert_eq!(sniff_ext(b"something else"), "bin");
    }

    // ── MediaSender-mock tests: fallback trigger + error classification ──

    use crate::media_sender::test_support::{MockSender, Outcome};

    /// Telegram's "I could not fetch this URL" error, which triggers the
    /// download-and-reupload fallback.
    fn media_fetch_error() -> RequestError {
        RequestError::Api(ApiError::Unknown("Bad Request: WEBPAGE_MEDIA_EMPTY".into()))
    }

    fn sequence_task(media: &str) -> Task {
        sequence_task_with(media, "cap", None)
    }

    /// A media-group task; `text` (when given) rides in the link-cache
    /// snapshot as `content`, which is where the quote threshold reads it.
    fn sequence_task_with(media: &str, caption: &str, text: Option<&str>) -> Task {
        Task::SendMediaSequence {
            meta: SendMeta {
                chat_id: 1,
                reply_to_message_id: 2,
                caption: caption.into(),
                source_url: "https://x.com/u/status/1".into(),
                edit_before_forward: false,
                forward_channel_id: None,
                notify_chat_id: Some(1),
                notify_message_id: Some(2),
                // The snapshot splits the post's text into title/content the way a
                // real fetch does; the quote threshold joins them again.
                cache_data: text.map(|text| CachedPost {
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
                }),
                locale: None,
            },
            media_batches: vec![vec![photo_item(media, false, false)]],
            batch_index: 0,
            sent_message_ids: vec![],
        }
    }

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
            let sender = MockSender::scripted(vec![Outcome::GroupOk], media_fetch_error);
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
        let task = Task::SendAnimation {
            meta: SendMeta {
                chat_id: 1,
                reply_to_message_id: 2,
                caption: "cap".into(),
                source_url: "https://x.com/u/status/1".into(),
                edit_before_forward: false,
                forward_channel_id: None,
                notify_chat_id: Some(1),
                notify_message_id: Some(2),
                cache_data: None,
                locale: None,
            },
            animation: MediaItemPayload::Animation {
                media: MediaRef::Source(file.to_string_lossy().into_owned()),
                has_spoiler: false,
            },
        };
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
        let bucket = crate::rate_limit::limiter_for(987_654);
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
        let task = Task::ForwardMessages {
            from_chat_id: 1,
            to_chat_id: 2,
            message_ids: vec![3],
            forward_offset: 0,
            notify_chat_id: None,
            notify_message_id: None,
            locale: None,
        };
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
        let sender = MockSender::scripted(vec![Outcome::CopyOk, Outcome::CopyOk], || {
            api_error("unused")
        });
        let stores = TestStores::new();
        let ctx = stores.ctx(&sender);
        let task = Task::ForwardMessages {
            from_chat_id: 1,
            to_chat_id: 2,
            message_ids: (1..=201).collect(),
            forward_offset: 0,
            notify_chat_id: None,
            notify_message_id: None,
            locale: None,
        };
        forward_messages(&ctx, &task).await.unwrap();
        assert_eq!(
            sender.calls(),
            vec!["copy_messages", "copy_messages", "copy_messages"]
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
        let task = Task::ForwardMessages {
            from_chat_id: 1,
            to_chat_id: 2,
            message_ids: (1..=201).collect(),
            forward_offset: 0,
            notify_chat_id: None,
            notify_message_id: None,
            locale: None,
        };

        match forward_messages(&ctx, &task).await {
            Err(SendError::Retryable { task, .. }) => {
                let Task::ForwardMessages { forward_offset, .. } = *task else {
                    panic!("retry task is not a forward");
                };
                assert_eq!(forward_offset, 100);
            }
            other => panic!("expected retryable forward, got {other:?}"),
        }
        assert_eq!(
            sender.calls(),
            vec!["copy_messages", "copy_messages"],
            "the first completed batch must not be replayed"
        );
    }

    #[tokio::test]
    async fn dead_letter_releases_keep_alive_temp_media() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ugoira.mp4");
        std::fs::write(&file, b"not-a-real-mp4").unwrap();
        let mut task = sequence_task(file.to_str().unwrap());
        if let Task::SendMediaSequence { meta, .. } = &mut task {
            // No chat to notify → no Bot is built by the notify path.
            meta.notify_chat_id = None;
            meta.notify_message_id = None;
        }
        let dir_path = dir.path().to_path_buf();
        KEEP_ALIVE.lock().push(std::sync::Arc::new(dir));

        // No chat to notify → the notify path sends nothing (its mock would
        // have no scripted outcome left).
        let sender = MockSender::scripted(vec![Outcome::MessageErr], media_fetch_error);
        let stores = TestStores::new();
        let ctx = stores.ctx(&sender);
        let payload = serde_json::to_value(&task).unwrap();
        dead_letter_notify(&ctx, payload, "task failed after 2 retries".into()).await;

        assert!(
            !KEEP_ALIVE.lock().iter().any(|dir| dir.path() == dir_path),
            "dead-lettered task kept its temp media alive"
        );
        assert!(
            !dir_path.exists(),
            "last keep-alive drop must remove the temp directory on disk"
        );
    }

    #[tokio::test]
    async fn one_settle_drops_only_one_shared_keep_alive_holder() {
        // Two pipelines of the same post (shared fetch) push the same temp
        // dir once each. One task settling must drop only its own reference —
        // clearing every holder would delete the file out from under the
        // other task's queued retry, which would then dead-letter on a local
        // media that no longer exists.
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ugoira.mp4");
        std::fs::write(&file, b"not-a-real-mp4").unwrap();
        let task = sequence_task(file.to_str().unwrap());
        let dir_path = dir.path().to_path_buf();
        let dir = std::sync::Arc::new(dir);
        {
            let mut alive = KEEP_ALIVE.lock();
            alive.push(std::sync::Arc::clone(&dir));
            alive.push(std::sync::Arc::clone(&dir));
        }

        // `Settled::Sent` never talks to the API, so no outcome is scripted.
        let sender = MockSender::scripted(vec![], media_fetch_error);
        let stores = TestStores::new();
        let ctx = stores.ctx(&sender);
        settle_task(&ctx, &task, Settled::Sent).await;

        let holders = KEEP_ALIVE
            .lock()
            .iter()
            .filter(|d| d.path() == dir_path)
            .count();
        // Drop this test's entries so the registry does not outlive it.
        KEEP_ALIVE.lock().retain(|d| d.path() != dir_path);
        assert_eq!(holders, 1, "one settle must drop exactly one shared holder");
    }

    #[tokio::test]
    async fn post_send_opens_and_records_the_edit_prompt() {
        let sender = MockSender::scripted(vec![Outcome::MessageOk], media_fetch_error);
        let stores = TestStores::new();
        let ctx = stores.ctx(&sender);
        let mut task = sent_task(None, false);
        if let Task::SendMediaSequence { meta, .. } = &mut task {
            meta.edit_before_forward = true;
        }

        post_send_actions(&ctx, &task, vec![10, 11]).await;

        assert_eq!(sender.calls(), vec!["send_message"]);
        // The prompt explains the Confirm requirement and the TTL (see the
        // pure `edit_prompt_text` test for the exact wording).
        let prompt_text = sender.messages().first().cloned().unwrap_or_default();
        assert!(prompt_text.contains("Expires in"), "{prompt_text}");
        assert!(prompt_text.contains("Confirm"), "{prompt_text}");
        // The prompt's own message id keys the record the reply will edit.
        let data = stores.chat_store().get(1).await;
        let record = data
            .edit_message
            .get(&MockSender::SENT_ID)
            .expect("the prompt record must be stored");
        assert_eq!(record.url, "https://x.com/u/status/1");
        assert_eq!(record.forward_message_ids, vec![10, 11]);
        // The prompt replies to the post's first media message, so several
        // links in one user message still get distinguishable prompts.
        assert_eq!(sender.message_replies(), vec![Some(10)]);
    }

    #[tokio::test]
    async fn post_send_forwards_immediately_when_configured() {
        let sender = MockSender::scripted(vec![Outcome::CopyOk], media_fetch_error);
        let stores = TestStores::new();
        let ctx = stores.ctx(&sender);
        let task = sent_task(Some(2), false);

        post_send_actions(&ctx, &task, vec![10, 11]).await;

        assert_eq!(sender.calls(), vec!["copy_messages"]);
        assert_eq!(stores.queued_tasks().await, 0);
    }

    #[tokio::test]
    async fn post_send_queues_a_retryable_forward() {
        use teloxide::types::Seconds;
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

    /// A re-leased row's handler must not run the forward: the new holder owns
    /// that copy, so running it here too would deliver the messages twice.
    #[tokio::test]
    async fn a_forward_skips_the_copy_once_the_lease_is_gone() {
        // The empty script panics on any call, so a copy that sneaks through
        // fails loudly rather than hiding behind an assertion.
        let sender = MockSender::scripted(vec![], || api_error("unused"));
        let stores = TestStores::new();
        let ctx = stores.ctx(&sender);
        let task = Task::ForwardMessages {
            from_chat_id: 1,
            to_chat_id: 2,
            message_ids: vec![10, 11],
            forward_offset: 0,
            notify_chat_id: None,
            notify_message_id: None,
            locale: None,
        };
        let payload = serde_json::to_value(&task).unwrap();
        // A lease the tasks table does not hold: `still_held` reads false.
        let pool = crate::db::open_store(stores.db_path()).unwrap();
        let outcome =
            crate::queue::scope_lease_for_test(pool, "gone", "tok", handle_task(&ctx, payload))
                .await;

        assert!(outcome.is_ok());
        assert!(sender.calls().is_empty(), "no copy may run");
    }

    /// The completion gate: a media send whose row was re-leased must not open
    /// the edit-before-forward prompt (nor forward) — the new holder does, so
    /// doing it here too would prompt and forward the post a second time.
    #[tokio::test]
    async fn a_media_send_skips_post_send_actions_once_the_lease_is_gone() {
        let sender = MockSender::scripted(vec![Outcome::GroupOk, Outcome::MessageOk], || {
            api_error("unused")
        });
        let stores = TestStores::new();
        let ctx = stores.ctx(&sender);
        let mut task = sent_task(Some(2), false);
        if let Task::SendMediaSequence {
            meta,
            media_batches,
            ..
        } = &mut task
        {
            // Two items so the send is one `send_media_group`; the prompt on so
            // the completion path has an observable call — a group send alone
            // reports no message ids, so a forward would copy nothing.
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

        // Control: the same task under a live lease does open the prompt — so
        // the assertion above cannot pass because the prompt was never
        // observable in the first place.
        let live = MockSender::scripted(vec![Outcome::GroupOk, Outcome::MessageOk], || {
            api_error("unused")
        });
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

        // The copy failed permanently → the chat is told, nothing is queued.
        assert_eq!(sender.calls(), vec!["copy_messages", "send_message"]);
        assert_eq!(stores.queued_tasks().await, 0);
    }

    // ── Settlement: the invariant every terminal path owes ──────────────

    /// An already-sent sequence task with the post-send knobs set: the state
    /// `post_send_actions` branches on.
    fn sent_task(forward_channel_id: Option<i64>, notify: bool) -> Task {
        Task::SendMediaSequence {
            meta: SendMeta {
                chat_id: 1,
                reply_to_message_id: 2,
                caption: "cap".into(),
                source_url: "https://x.com/u/status/1".into(),
                edit_before_forward: false,
                forward_channel_id,
                notify_chat_id: notify.then_some(1),
                notify_message_id: notify.then_some(2),
                cache_data: None,
                locale: None,
            },
            media_batches: vec![vec![photo_item("https://p/1.jpg", false, false)]],
            batch_index: 0,
            sent_message_ids: vec![],
        }
    }

    /// A task whose media are cached Telegram file ids (the only kind that can
    /// hold a link-cache entry).
    fn cached_sequence_task() -> Task {
        Task::SendMediaSequence {
            meta: SendMeta {
                chat_id: 1,
                reply_to_message_id: 2,
                caption: "cap".into(),
                source_url: "https://x.com/u/status/1".into(),
                edit_before_forward: false,
                forward_channel_id: None,
                notify_chat_id: None,
                notify_message_id: None,
                cache_data: Some(cached_photo()),
                locale: None,
            },
            media_batches: vec![vec![photo_item("AgAC-file-id", false, true)]],
            batch_index: 0,
            sent_message_ids: vec![],
        }
    }

    #[tokio::test]
    async fn a_degraded_entry_regains_the_file_ids_a_send_produced() {
        let sender = MockSender::scripted(vec![], media_fetch_error);
        let stores = TestStores::new();
        let ctx = stores.ctx(&sender);
        // A degraded entry: no file ids, URL only (what `invalidate_cache`
        // leaves behind).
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

        // A send served from a healthy entry must not rewrite it: the ids it
        // already holds are exactly what the next repeat wants. Which of the
        // two a send was is the *task's* cache snapshot — a healthy one carries
        // file ids.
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
        let sender = MockSender::scripted(vec![], media_fetch_error);
        let stores = TestStores::new();
        let ctx = stores.ctx(&sender);

        let mut post = cached_photo();
        post.url = "https://bsky.app/profile/alice.bsky.social/post/3abc".into();
        post.media[0].file_id.clear();
        post.alias_keys = vec!["bsky:did:plc:abc123/3abc".into()];
        let task = Task::SendMediaSequence {
            meta: SendMeta {
                chat_id: 1,
                reply_to_message_id: 2,
                caption: "cap".into(),
                source_url: post.url.clone(),
                edit_before_forward: false,
                forward_channel_id: None,
                notify_chat_id: None,
                notify_message_id: None,
                cache_data: Some(post),
                locale: None,
            },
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
        // First permanent failure degrades both canonical and alias keys; second removes both.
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
        let sender = MockSender::scripted(vec![], media_fetch_error);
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
        let sender = MockSender::scripted(vec![], media_fetch_error);
        let stores = TestStores::new();
        let ctx = stores.ctx(&sender);
        let task = cached_sequence_task();
        stores.link_cache().put("twitter:1", &cached_photo()).await;

        settle_task(&ctx, &task, Settled::Failed).await;

        // The file id is what failed, not the media: the entry survives with
        // its source URLs, so the next request re-sends without a fetch.
        let entry = stores
            .link_cache()
            .get("twitter:1", Duration::from_secs(3600))
            .await
            .expect("a failed cached send must not drop the entry outright");
        assert_eq!(entry.media.len(), 1);
        assert!(entry.media[0].file_id.is_empty(), "the stale id must go");
        assert_eq!(entry.media[0].url, "https://pbs.twimg.com/media/photo.jpg");
        assert_eq!(entry.caption, "cap", "the text is still good");

        // A second failure — this time the URLs did not work either — drops it.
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
    #[test]
    fn local_media_cache_does_not_store_a_dead_path() {
        assert_eq!(replayable_cache_url("/tmp/tgxmb-ugoira/video.mp4"), "");
        assert_eq!(
            replayable_cache_url("https://cdn.example/video.mp4"),
            "https://cdn.example/video.mp4"
        );
    }

    #[test]
    fn media_group_converts_animation_items_to_video() {
        let delivery = Delivery {
            chat_id: 1,
            reply_to_message_id: 2,
            edit_before_forward: false,
            forward_channel_id: None,
            notify_chat_id: Some(1),
            notify_message_id: Some(2),
            locale: None,
        };
        let task = Task::from_items(
            delivery,
            "https://x.com/u/status/1".into(),
            "cap".into(),
            vec![
                photo_item("https://p/1.jpg", false, false),
                MediaItemPayload::Animation {
                    media: MediaRef::Source("https://v/1.mp4".into()),
                    has_spoiler: true,
                },
            ],
            None,
        );
        let Task::SendMediaSequence { media_batches, .. } = task else {
            panic!("multi-item task must build SendMediaSequence");
        };
        let built = build_media_group(&media_batches[0], Some("cap")).unwrap();
        assert!(
            built
                .iter()
                .all(|m| !matches!(m, teloxide::types::InputMedia::Animation(_))),
            "sendMediaGroup must never contain InputMedia::Animation"
        );
        assert!(matches!(
            &media_batches[0][1],
            MediaItemPayload::Video {
                has_spoiler: true,
                ..
            }
        ));
    }

    #[test]
    fn video_media_omits_remote_http_thumbnail_and_keeps_local_thumbnail() {
        let dir = tempfile::tempdir().unwrap();
        let thumb_path = dir.path().join("thumb.jpg");
        std::fs::write(&thumb_path, b"jpg").unwrap();

        let batch = vec![
            MediaItemPayload::Video {
                media: MediaRef::Source("https://v/1.mp4".into()),
                has_spoiler: false,
                thumbnail: Some("https://pbs.twimg.com/thumb.jpg".into()),
                fallback_url: None,
            },
            MediaItemPayload::Video {
                media: MediaRef::Source("https://v/2.mp4".into()),
                has_spoiler: false,
                thumbnail: Some(thumb_path.to_string_lossy().into_owned()),
                fallback_url: None,
            },
        ];
        let built = build_media_group(&batch, Some("cap")).unwrap();
        match &built[0] {
            teloxide::types::InputMedia::Video(v) => assert!(
                v.thumbnail.is_none(),
                "remote HTTP thumbnail must be omitted from InputMediaVideo"
            ),
            other => panic!("expected Video, got {other:?}"),
        }
        assert!(
            matches!(
                &built[1],
                teloxide::types::InputMedia::Video(v) if v.thumbnail.is_some()
            ),
            "local file thumbnail should still be attached"
        );
    }

    #[test]
    fn send_client_timeout_exceeds_teloxide_polling_default() {
        const { assert!(SEND_REQUEST_TIMEOUT.as_secs() == 120) };
        const { assert!(SEND_CONNECT_TIMEOUT.as_secs() == 10) };
        let _client = build_send_client();
    }

    #[test]
    fn gateway_timeout_is_not_a_media_fetch_failure() {
        for description in ["Gateway Timeout", "504 Gateway Timeout"] {
            let api = ApiError::Unknown(description.to_string());
            assert!(
                !is_media_fetch_failure(&api),
                "504 must not trigger immediate reupload fallback: {description}"
            );
            assert!(matches!(
                classify_request_error(&RequestError::Api(api)),
                Classification::Retryable { .. }
            ));
        }
        // Telegram's own URL-fetch timeout still routes to the upload fallback.
        assert!(is_media_fetch_failure(&ApiError::Unknown(
            "Bad Request: request timeout".into()
        )));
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
        let anim_task = Task::SendAnimation {
            meta: SendMeta {
                chat_id: 1,
                reply_to_message_id: 2,
                caption: "cap".into(),
                source_url: "https://x.com/u/status/1".into(),
                edit_before_forward: false,
                forward_channel_id: None,
                notify_chat_id: Some(1),
                notify_message_id: Some(2),
                cache_data: None,
                locale: None,
            },
            animation: MediaItemPayload::Animation {
                media: MediaRef::Source(file.to_string_lossy().into_owned()),
                has_spoiler: false,
            },
        };
        assert!(matches!(
            send_animation(&anim_ctx, &anim_task).await,
            Err(SendError::Retryable { .. })
        ));
        assert_eq!(anim_sender.calls(), vec!["send_animation"]);
    }

    #[test]
    fn post_connect_timeout_is_permanent_while_connect_failures_retry() {
        match error::classify_network_error(true, false) {
            Classification::Permanent { message } => {
                assert_eq!(message, error::POST_CONNECT_TIMEOUT_MESSAGE);
            }
            _ => panic!("post-connect timeout must not auto-retry"),
        }
        assert!(matches!(
            error::classify_network_error(true, true),
            Classification::Retryable { .. }
        ));
        assert!(matches!(
            error::classify_network_error(false, true),
            Classification::Retryable { .. }
        ));
        assert!(matches!(
            error::classify_network_error(false, false),
            Classification::Retryable { .. }
        ));
    }

    /// Real `reqwest::Error` through `classify_request_error`: a hanging server
    /// after TCP accept trips the total request timeout (`is_timeout && !is_connect`)
    /// and must not auto-retry (avoiding duplicate deliveries), whereas a
    /// refused connection never reached Telegram and retries.
    #[tokio::test]
    async fn real_reqwest_post_connect_timeout_does_not_retry() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hold = tokio::spawn(async move {
            let (_socket, _) = listener.accept().await.unwrap();
            tokio::time::sleep(Duration::from_secs(5)).await;
        });

        let client = reqwest::Client::builder()
            .no_proxy()
            .connect_timeout(Duration::from_secs(2))
            .timeout(Duration::from_millis(50))
            .build()
            .unwrap();
        let timeout_err = client
            .get(format!("http://{addr}/"))
            .send()
            .await
            .unwrap_err();
        hold.abort();
        assert!(timeout_err.is_timeout());
        assert!(!timeout_err.is_connect());

        let req_err = RequestError::Network(std::sync::Arc::new(timeout_err));
        match classify_request_error(&req_err) {
            Classification::Permanent { message } => {
                assert_eq!(message, error::POST_CONNECT_TIMEOUT_MESSAGE);
            }
            _ => panic!("real post-connect timeout must classify as Permanent"),
        }

        // Control: a connection-refused error never reached Telegram and retries.
        let closed_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let closed_addr = closed_listener.local_addr().unwrap();
        drop(closed_listener);
        let connect_err = client
            .get(format!("http://{closed_addr}/"))
            .send()
            .await
            .unwrap_err();
        assert!(connect_err.is_connect());
        let req_err = RequestError::Network(std::sync::Arc::new(connect_err));
        assert!(matches!(
            classify_request_error(&req_err),
            Classification::Retryable { .. }
        ));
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
            !batch_needs_direct_upload(&[cached, pximg], item_needs_direct_upload),
            "batches carrying Telegram file ids must never route into upload fallback"
        );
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
        let group_sender = MockSender::scripted(vec![Outcome::GroupOk], media_fetch_error);
        let stores = TestStores::new();
        let group_ctx = stores.ctx(&group_sender);
        let group_task = sequence_task(photo_file.to_str().unwrap());
        send_media_sequence_with(&group_ctx, &group_task, |_| true)
            .await
            .expect("direct upload group send should succeed on first API call");
        assert_eq!(group_sender.calls(), vec!["send_media_group"]);

        let anim_sender = MockSender::scripted(vec![Outcome::AnimationOk], media_fetch_error);
        let anim_ctx = stores.ctx(&anim_sender);
        let anim_task = Task::SendAnimation {
            meta: SendMeta {
                chat_id: 1,
                reply_to_message_id: 2,
                caption: "cap".into(),
                source_url: "https://www.pixiv.net/artworks/1".into(),
                edit_before_forward: false,
                forward_channel_id: None,
                notify_chat_id: Some(1),
                notify_message_id: Some(2),
                cache_data: None,
                locale: None,
            },
            animation: MediaItemPayload::Animation {
                media: MediaRef::Source(gif_file.to_string_lossy().into_owned()),
                has_spoiler: false,
            },
        };
        send_animation_with(&anim_ctx, &anim_task, |_| true)
            .await
            .expect("direct upload animation send should succeed on first API call");
        assert_eq!(anim_sender.calls(), vec!["send_animation"]);
    }

    #[tokio::test]
    async fn resumed_batch_zero_with_sent_ids_omits_duplicate_caption() {
        let sender = MockSender::scripted(vec![Outcome::GroupOk], media_fetch_error);
        let stores = TestStores::new();
        let ctx = stores.ctx(&sender);
        let mut task = sequence_task("https://cdn.example/remaining.jpg");
        if let Task::SendMediaSequence {
            sent_message_ids, ..
        } = &mut task
        {
            sent_message_ids.push(42);
        }

        let ids = send_media_sequence(&ctx, &task).await.unwrap();
        assert_eq!(ids, vec![42]);
        assert!(
            sender.captions().is_empty(),
            "caption was already delivered on sent[0]: {:?}",
            sender.captions()
        );
    }
}
