//! URL extraction and the per-URL media pipeline: bounded job channel +
//! worker pool, link-cache fast path, fetch, task build and send dispatch.

use super::url_workers::UrlJob;
use super::{log_key, reply};
use crate::ctx::AppContext;
use crate::i18n::{Locale, resolve_locale, resolve_locale_from};
use crate::link_cache::{CachedMedia, CachedMediaKind, CachedPost};
use crate::media_sender::MediaSender;
use crate::send::{self, Delivery, MediaItemPayload, MediaRef, Task};
use crate::state::ChatData;
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::LazyLock;
use teloxide::RequestError;
use teloxide::types::{ChatAction, ChatId, Message, MessageEntityKind, MessageId};
use x_media::media::Media;

/// One fetch per post at a time, keyed by the normalized cache key. Two chats
/// posting the same link at the same moment (or a batch forward and a queued
/// retry) used to run two full fetches: two sets of source requests, and for an
/// ugoira or a bsky video two ffmpeg encodes of the same post. The first caller
/// runs it and the rest wait for its result. The entry is dropped the moment
/// the fetch settles, so this dedupes what is *concurrent* and never answers
/// from an old result: a repeat later fetches again, and a failure is not
/// cached (the user may well retry it).
static IN_FLIGHT_FETCHES: LazyLock<parking_lot::Mutex<HashMap<String, SharedFetch<FetchOutcome>>>> =
    LazyLock::new(Default::default);

/// A fetched post (or the error that stopped it), shared as-is: the error side
/// is not `Clone`, so callers read it through the `Arc` — the same shape the
/// send paths use for `&Fetched`.
pub(super) type FetchOutcome = Result<Option<x_media::site::Fetched>, x_media::site::FetchError>;

/// Runs `x_media::site::fetch(url)` coalesced with any concurrent in-flight
/// fetch for the same normalized `cache_key` (used by both the URL pipeline and
/// startup repair).
pub(super) async fn fetch_shared(
    url: &str,
    cache_key: Option<&str>,
) -> std::sync::Arc<FetchOutcome> {
    match cache_key {
        Some(key) => shared_fetch(&IN_FLIGHT_FETCHES, key, || x_media::site::fetch(url)).await,
        // A URL no site claims (reached only through `/test`): nothing to key
        // the sharing on, and the dispatcher answers without a request.
        None => std::sync::Arc::new(x_media::site::fetch(url).await),
    }
}

/// The channel a sharer publishes its result on, and waiters subscribe to.
type SharedFetch<T> = tokio::sync::broadcast::Sender<std::sync::Arc<T>>;

/// The sharing core, over the caller's own map so the sharing rules can
/// be tested without a network fetch.
///
/// A caller that finds a live entry subscribes *inside* the map lock and waits;
/// the caller that created the entry runs `fetch`, removes the map entry before
/// publishing so no late caller can subscribe to a post-send channel, and then
/// broadcasts the result. Two things keep that from stranding a request or
/// triggering a thundering herd: the entry is removed by a drop guard (before
/// the leader's sender closes the channel), and a waiter whose sharer vanished
/// loops back to compete for leadership so only one surviving waiter re-runs
/// `fetch`.
async fn shared_fetch<T, F, Fut>(
    map: &parking_lot::Mutex<HashMap<String, SharedFetch<T>>>,
    key: &str,
    fetch: F,
) -> std::sync::Arc<T>
where
    T: Send + Sync + 'static,
    F: FnOnce() -> Fut,
    Fut: Future<Output = T>,
{
    enum Role<T> {
        Leader(tokio::sync::broadcast::Sender<std::sync::Arc<T>>),
        Waiter(tokio::sync::broadcast::Receiver<std::sync::Arc<T>>),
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
                let outcome = std::sync::Arc::new(fetch().await);
                // Remove from `map` *before* `sender.send`: every waiter that
                // saw this entry already subscribed inside `map.lock()`, so it
                // is guaranteed to receive `outcome`; any caller arriving after
                // sees an empty slot instead of a post-send channel.
                drop(guard);
                // No receiver is the common case, not an error: a lone caller
                // has nobody to publish to.
                let _ = sender.send(std::sync::Arc::clone(&outcome));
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

/// Extracts URL and text-link entities (text + caption) that match a registered
/// site, deduped in order and paired with their normalized cache key so callers
/// never re-run site regexes to recover the key.
pub(super) fn extract_supported_urls(message: &Message) -> Vec<(String, String)> {
    let entities = message
        .parse_entities()
        .into_iter()
        .flatten()
        .chain(message.parse_caption_entities().into_iter().flatten());
    dedupe_supported_urls(entities.filter_map(|entity| url_of(entity.kind(), entity.text())))
}

/// True when `message` carries at least one URL claimed by a registered site
/// (short-circuits on the first match for the group-chat hint).
pub(super) fn has_supported_url(message: &Message) -> bool {
    message
        .parse_entities()
        .into_iter()
        .flatten()
        .chain(message.parse_caption_entities().into_iter().flatten())
        .filter_map(|entity| url_of(entity.kind(), entity.text()))
        .any(|url| x_media::site::cache_key(&url).is_some())
}

/// The URL an entity carries: a bare `Url` entity is its own text, a
/// `TextLink` is its target (its display text is often a different string).
/// Every other entity kind (bold, code, hashtag, …) carries none.
fn url_of(kind: &MessageEntityKind, text: &str) -> Option<String> {
    match kind {
        MessageEntityKind::Url => Some(text.to_string()),
        MessageEntityKind::TextLink { url } => Some(url.to_string()),
        _ => None,
    }
}

/// Keeps the first occurrence of each supported link, in order, paired with its
/// normalized cache key. Dedup is by the normalized post id so variant URLs of
/// the same post (`/status/1` vs `/status/1/photo/1`, or a text link whose
/// target equals a pasted URL) are sent once; URLs no site claims are dropped
/// in the same pass.
fn dedupe_supported_urls(urls: impl IntoIterator<Item = String>) -> Vec<(String, String)> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for url in urls {
        let Some(key) = x_media::site::cache_key(&url) else {
            continue;
        };
        if seen.insert(key.clone()) {
            out.push((url, key));
        }
    }
    out
}

/// The link-cache snapshot of a freshly fetched post: its caption and raw
/// render fields, with no media yet — the send fills in the Telegram file ids
/// and persists the entry. `None` for a post that carries no render data
/// (nothing to rebuild a caption format from later).
pub(super) fn cached_snapshot(fetched: &x_media::site::Fetched) -> Option<CachedPost> {
    fetched.render_fields().map(|fields| CachedPost {
        url: fetched.source_url.clone(),
        caption: fetched.caption.clone(),
        title: fields.title.to_string(),
        content: fields.content.to_string(),
        author: fields.author.to_string(),
        author_url: fields.author_url.to_string(),
        tags: fields.tags.to_string(),
        sensitive: fetched.sensitive,
        media: vec![],
        alias_keys: fetched.alias_cache_keys().to_vec(),
    })
}

pub(super) fn media_to_payload(media: &Media, sensitive: bool) -> Option<MediaItemPayload> {
    media_to_payload_with_key(media, sensitive, None)
}

pub(super) fn media_to_payload_with_key(
    media: &Media,
    sensitive: bool,
    key: Option<&str>,
) -> Option<MediaItemPayload> {
    let media_ref = match media.source() {
        x_media::media::MediaSource::Remote(url) => {
            // Untrusted upstream strings must be HTTP(S) URLs so a bare path
            // from upstream JSON can never reach InputFile::file().
            if !crate::send::is_http_url(url) {
                match key {
                    Some(key) => {
                        log::warn!("dropping media with a non-URL upstream path for [key={key}]")
                    }
                    None => log::warn!("dropping media with a non-URL upstream path"),
                }
                return None;
            }
            MediaRef::Source(url.clone())
        }
        x_media::media::MediaSource::Local { path, .. } => {
            let Some(path_str) = path.to_str() else {
                log::warn!("dropping local media with non-UTF-8 path");
                return None;
            };
            MediaRef::Source(path_str.to_string())
        }
    };
    let fallback_url = media
        .smaller_url()
        .filter(|url| crate::send::is_http_url(url))
        .map(str::to_string);
    Some(match media {
        Media::Illustration { .. } => MediaItemPayload::Photo {
            media: media_ref,
            has_spoiler: sensitive,
            fallback_url,
        },
        Media::Video { .. } => MediaItemPayload::Video {
            media: media_ref,
            has_spoiler: sensitive,
            // Remote HTTP(S) thumbnails are skipped by `input_media::media_from`
            // (Telegram Bot API only accepts multipart thumbnails), but kept on
            // the payload so `collect_file_ids` can persist them to `LinkCache`
            // for degraded inline answers.
            thumbnail: media
                .thumbnail_url()
                .filter(|u| crate::send::is_http_url(u))
                .map(str::to_string),
            fallback_url,
        },
        // Single animations route to SendAnimation in Task::from_items; when
        // grouped with other items, Task::from_items converts them to Video so
        // sendMediaGroup never receives an unsupported animation entry.
        Media::Animated { .. } => MediaItemPayload::Animation {
            media: media_ref,
            has_spoiler: sensitive,
        },
    })
}

/// Sends a task and handles the outcome: post-send actions on success, retry
/// enqueue on retryable failure, reply + link-cache invalidation on
/// permanent failure (a stale cached file id must not repeat forever).
async fn dispatch_send(
    ctx: &AppContext<'_>,
    chat_id: i64,
    reply_to: MessageId,
    task: &Task,
    key: &str,
    locale: Locale,
    started: std::time::Instant,
) {
    let result = match task {
        Task::SendAnimation { .. } => send::send_animation(ctx, task).await,
        Task::SendMediaSequence { .. } => send::send_media_sequence(ctx, task).await,
        Task::ForwardMessages { .. } => unreachable!(),
    };
    // Fetch + cache lookup + upload: the whole wait the user sat through.
    let ms = started.elapsed().as_millis();
    match result {
        Ok(message_ids) => {
            log::info!(
                "sent {} message(s) for [key={key}] chat={chat_id} in {ms}ms",
                message_ids.len(),
            );
            send::post_send_actions(ctx, task, message_ids).await;
            send::settle_task(ctx, task, send::Settled::Sent).await;
        }
        Err(send::SendError::Retryable {
            delay_seconds,
            task,
        }) => {
            log::warn!(
                "send for [key={key}] chat={chat_id} failed after {ms}ms, queued for retry in {delay_seconds:.1}s",
            );
            // Name the post and the wait: "queued for retry" alone left the
            // user guessing which link it was and how long the wait is. The
            // promise is made only when the retry was really persisted — an
            // enqueue that failed (DB write) would leave the user waiting for
            // a retry nothing can deliver.
            let promised = if send::enqueue_retry(ctx.task_queue, &task, delay_seconds).await {
                let seconds = format!("{delay_seconds:.0}");
                crate::tr!(locale, "send.retry_queued", key = key, seconds = seconds)
            } else {
                crate::tr!(locale, "send.retry_queue_failed", key = key)
            };
            let _ = reply(ctx.sender, chat_id, reply_to, promised).await;
        }
        Err(send::SendError::Permanent {
            message: err_message,
            task,
        }) => {
            crate::telemetry::record_send_error(&err_message);
            send::settle_task(ctx, &task, send::Settled::Failed).await;
            log::error!(
                "send for [key={key}] chat={chat_id} failed permanently after {ms}ms: {}",
                super::log_escape(&err_message)
            );
            let _ = reply(
                ctx.sender,
                chat_id,
                reply_to,
                crate::tr!(locale, "send.permanent_failed", reason = err_message),
            )
            .await;
        }
    }
}

/// A cached entry's item as a send payload: the Telegram file id when the entry
/// still has one, otherwise the source URL.
///
/// The URL case is a *degraded* entry — `send::post_send`'s `invalidate_cache`
/// drops the file ids of an entry whose cached send failed permanently, keeping
/// the URLs, because a stale file id says nothing about the media. Sending from
/// the URL costs Telegram a fetch (or the upload fallback a download) and saves
/// the whole source round trip, including a ugoira encode or an HLS remux.
fn cached_media_payload(media: &CachedMedia, sensitive: bool) -> MediaItemPayload {
    // The entry's file id when it has one, else its source URL (a permanently
    // failed send degrades the entry and clears the id).
    let source = if media.is_degraded() {
        MediaRef::Source(media.url.clone())
    } else {
        MediaRef::FileId(media.file_id.clone())
    };
    let fallback_url = media.fallback_url.clone();
    match media.kind {
        CachedMediaKind::Photo => MediaItemPayload::Photo {
            media: source,
            has_spoiler: sensitive,
            fallback_url,
        },
        CachedMediaKind::Video => MediaItemPayload::Video {
            media: source,
            has_spoiler: sensitive,
            thumbnail: media.thumbnail_url.clone(),
            fallback_url,
        },
        CachedMediaKind::Animation => MediaItemPayload::Animation {
            media: source,
            has_spoiler: sensitive,
        },
    }
}

/// Whether a send also runs the chat's post-send actions. `/test` sends with
/// them suppressed so a test can never forward to the channel or open the
/// edit-before-forward prompt; a normal link uses whatever the chat is
/// configured with.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum PostSend {
    /// Apply the chat's `forward_channel_id` / `edit_before_forward`.
    FromChat,
    /// Send only: no channel forward, no edit prompt.
    Suppressed,
}

/// Delivery target for one URL pipeline invocation.
#[derive(Clone, Copy)]
struct SendTarget<'a> {
    chat_id: i64,
    reply_to_message_id: i64,
    post_send: PostSend,
    user_lang: Option<&'a str>,
}

impl SendTarget<'_> {
    fn reply_to(self) -> MessageId {
        MessageId(self.reply_to_message_id as i32)
    }
}

/// Builds the send task from ready-made items, sharing the payload shape
/// between the fresh-fetch, link-cache and `/test` paths.
fn build_send_task(
    chat_data: &ChatData,
    target: SendTarget<'_>,
    source_url: String,
    caption: String,
    items: Vec<MediaItemPayload>,
    cache_data: Option<CachedPost>,
    locale: Locale,
) -> Task {
    // Notification ids stay set in both modes: a queued retry that
    // dead-letters should still tell the chat.
    let (edit_before_forward, forward_channel_id) = match target.post_send {
        PostSend::FromChat => (chat_data.edit_before_forward, chat_data.forward_channel_id),
        PostSend::Suppressed => (false, None),
    };
    Task::from_items(
        Delivery {
            chat_id: target.chat_id,
            reply_to_message_id: target.reply_to_message_id,
            edit_before_forward,
            forward_channel_id,
            notify_chat_id: Some(target.chat_id),
            notify_message_id: Some(target.reply_to_message_id),
            locale: Some(locale),
        },
        source_url,
        caption,
        items,
        cache_data,
    )
}

/// The per-URL pipeline: link cache → fetch → build → send → post-send.
///
/// `post_send` selects whether the chat's forward/edit settings apply: the URL
/// workers pass [`PostSend::FromChat`], the `/test` command
/// [`PostSend::Suppressed`]. Everything else (cache write, retry enqueue,
/// dead-letter notification) is identical.
///
/// Wraps [`url_media_inner`] with the chat-action keep-alive: Telegram expires
/// an action indicator after ~5s, while a fetch (ugoira encode, HLS remux) plus
/// a download-and-reupload fallback routinely takes longer — without the
/// refresh the chat shows nothing and the bot reads as stalled.
pub(crate) async fn url_media(
    ctx: &AppContext<'_>,
    chat_id: i64,
    reply_to_message_id: i64,
    url: &str,
    post_send: PostSend,
    user_lang: Option<&str>,
) {
    // Shared with the pipeline: once the media types are known the indicator
    // switches from "typing" to "sending photo/video".
    let hint = parking_lot::Mutex::new(ActionHint::Typing);
    let target = SendTarget {
        chat_id,
        reply_to_message_id,
        post_send,
        user_lang,
    };
    run_with_chat_action(
        ctx.sender,
        chat_id,
        &hint,
        url_media_inner(ctx, target, url, None, None, &hint),
    )
    .await;
}

/// Entry point for the bounded URL worker pool: reuses the cache key and any
/// cache hit already resolved by `handle_message` instead of repeating site
/// regexes or a second `link_cache` SQLite lookup.
pub(crate) async fn url_media_job(ctx: &AppContext<'_>, job: UrlJob) {
    let hint = parking_lot::Mutex::new(ActionHint::Typing);
    let target = SendTarget {
        chat_id: job.chat_id,
        reply_to_message_id: job.reply_to_message_id,
        post_send: PostSend::FromChat,
        user_lang: job.user_lang.as_deref(),
    };
    run_with_chat_action(
        ctx.sender,
        job.chat_id,
        &hint,
        url_media_inner(
            ctx,
            target,
            &job.url,
            Some(job.cache_key),
            job.cached,
            &hint,
        ),
    )
    .await;
}

/// Runs `pipeline` while keeping the chat's action indicator alive: Telegram
/// expires an action after ~5s, while a fetch (ugoira encode, HLS remux) plus a
/// download-and-reupload fallback routinely takes longer. The pipeline updates
/// `hint` when it knows what it is sending.
///
/// The first indicator is delayed by [`ACTION_INITIAL_DELAY`] so sub-second
/// link-cache hits (and ignored links) finish without spending an extra Bot API
/// request or global rate-limit token. Once armed, each in-flight send is
/// polled *beside* the pipeline rather than ahead of it, so a slow API can no
/// longer delay anything but the next indicator.
async fn run_with_chat_action<F: Future<Output = ()>>(
    sender: &dyn MediaSender,
    chat_id: i64,
    hint: &parking_lot::Mutex<ActionHint>,
    pipeline: F,
) {
    let warn = |e: RequestError| {
        // Cosmetic indicator: a failure degrades the experience, it does not
        // break the send (a group where the bot cannot send actions).
        log::warn!(
            "send_chat_action failed chat={chat_id}: {}",
            super::log_escape(&e.to_string())
        );
    };
    let mut action = None;
    let timer = tokio::time::sleep(ACTION_INITIAL_DELAY);
    tokio::pin!(timer);
    tokio::pin!(pipeline);
    loop {
        tokio::select! {
            // `biased` fixes the order below: a finished pipeline returns
            // immediately without arming or emitting a stray action, then any
            // in-flight action finishes before the next tick fires.
            biased;
            () = &mut pipeline => return,
            // `select!` evaluates every branch's future expression eagerly, so
            // the `None` case is an inert block: the guard is what keeps it
            // from being polled (and from unwrapping a `None`).
            result = async { action.as_mut().unwrap().await }, if action.is_some() => {
                action = None;
                if let Err(e) = result {
                    warn(e);
                }
            }
            () = &mut timer => {
                timer
                    .as_mut()
                    .reset(tokio::time::Instant::now() + ACTION_REFRESH);
                // One action in flight at a time: re-arming while the previous
                // send is still unanswered would drop it mid-request.
                // The guard is released before the await: a parking_lot guard
                // held across it makes the future !Send.
                if action.is_none() {
                    action = Some(sender.send_chat_action(ChatId(chat_id), hint.lock().action()));
                }
            }
        }
    }
}

/// Grace period before emitting the first `send_chat_action`: fast link-cache
/// hits finish within this window and skip the redundant API call + rate-limit
/// token; slower fetches/uploads also benefit because `hint` may already have
/// flipped from `Typing` to `UploadPhoto`/`UploadVideo`.
const ACTION_INITIAL_DELAY: std::time::Duration = std::time::Duration::from_millis(350);

/// How often the chat-action indicator is refreshed while a pipeline runs.
/// Telegram's indicator lasts ~5s; refreshing slightly inside that keeps it
/// on-screen continuously.
const ACTION_REFRESH: std::time::Duration = std::time::Duration::from_secs(4);

/// What the chat action should say. Unknown before the fetch, so the pipeline
/// starts with `Typing` and switches as soon as the media types are known.
#[derive(Clone, Copy)]
enum ActionHint {
    Typing,
    Photo,
    Video,
}

impl ActionHint {
    /// Photos make Telegram label the send "sending photo"; video/animation
    /// only payloads get "sending video". A mixed post takes the photo label
    /// (the group's first item is always a photo, see `photos_first`).
    fn for_items(items: &[MediaItemPayload]) -> Self {
        if items
            .iter()
            .any(|item| matches!(item, MediaItemPayload::Photo { .. }))
        {
            Self::Photo
        } else {
            Self::Video
        }
    }

    fn action(self) -> ChatAction {
        match self {
            Self::Typing => ChatAction::Typing,
            Self::Photo => ChatAction::UploadPhoto,
            Self::Video => ChatAction::UploadVideo,
        }
    }
}

/// Log severity for a failed fetch: expected content/configuration outcomes
/// (`NotFound`, `Sensitive`, `Disabled`) stay at `info` instead of paging on
/// `error`; transient upstream hiccups are `warn`; auth/parse/encode faults
/// stay `error`.
fn fetch_error_log_level(err: &x_media::site::FetchError) -> log::Level {
    use x_media::site::FetchError;
    match err {
        FetchError::NotFound | FetchError::Sensitive | FetchError::Disabled { .. } => {
            log::Level::Info
        }
        FetchError::RateLimited { .. }
        | FetchError::RiskControl { .. }
        | FetchError::Transient(_)
        | FetchError::Http(_)
        | FetchError::TooLarge => log::Level::Warn,
        FetchError::Blocked
        | FetchError::MediaPrep(_)
        | FetchError::Json(_)
        | FetchError::Site { .. }
        | FetchError::Io(_) => log::Level::Error,
    }
}

/// User-facing text for a failed fetch. The [`FetchError`] class is what tells
/// the user whether the post is gone, withheld or the source is refusing
/// requests; a single generic sentence threw that away.
fn fetch_error_message(locale: Locale, err: &x_media::site::FetchError) -> String {
    use x_media::site::FetchError;
    match err {
        FetchError::NotFound => crate::tr!(locale, "fetch_error.not_found"),
        FetchError::Sensitive => crate::tr!(locale, "fetch_error.sensitive"),
        FetchError::Blocked => crate::tr!(locale, "fetch_error.blocked"),
        FetchError::Disabled { site } => {
            crate::tr!(locale, "fetch_error.disabled", site = site_title(site))
        }
        FetchError::RateLimited { .. }
        | FetchError::RiskControl { .. }
        | FetchError::Transient(_)
        | FetchError::Http(_) => crate::tr!(locale, "fetch_error.unavailable"),
        FetchError::MediaPrep(_) => crate::tr!(locale, "fetch_error.media_prep"),
        // Parse/shape surprises, pixiv auth details, oversized media: nothing
        // actionable for the user beyond "this did not work".
        _ => crate::tr!(locale, "fetch_error.generic"),
    }
}

/// Site ids are lowercase ASCII (`pixiv`); user-facing text capitalizes the
/// first letter.
fn site_title(site: &str) -> String {
    let mut chars = site.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
        None => String::new(),
    }
}

/// The chat's settings, or `None` after telling the user the send was dropped
/// because they could not be read. Falling back to defaults silently dropped
/// the chat's channel forward / edit-before-forward, and wrote those defaults
/// into the retry payload the task carries.
async fn settings_or_report(
    ctx: &AppContext<'_>,
    chat_id: i64,
    reply_to: MessageId,
    user_lang: Option<&str>,
) -> Option<ChatData> {
    match ctx.chat_store.try_get(chat_id).await {
        Ok(data) => Some(data),
        Err(()) => {
            log::error!("chat settings read failed for chat={chat_id}; not sending");
            let locale = resolve_locale_from(None, user_lang, ctx.config.default_language);
            let _ = reply(
                ctx.sender,
                chat_id,
                reply_to,
                crate::tr!(locale, "common.chat_state_read_error"),
            )
            .await;
            None
        }
    }
}

async fn send_cached_post(
    ctx: &AppContext<'_>,
    target: SendTarget<'_>,
    key: &str,
    cached: CachedPost,
    hint: &parking_lot::Mutex<ActionHint>,
    started: std::time::Instant,
) {
    log::debug!("link cache hit for [key={key}] chat={}", target.chat_id);
    let reply_to = target.reply_to();
    let Some(chat_data) = settings_or_report(ctx, target.chat_id, reply_to, target.user_lang).await
    else {
        return;
    };
    let locale = resolve_locale_from(
        chat_data.language,
        target.user_lang,
        ctx.config.default_language,
    );
    // Cache keys are prefixed with the site id ("twitter:…"), matching the
    // value a fresh fetch would read from Fetched::site_id.
    let site = key.split(':').next().unwrap_or("");
    let format = chat_data.format_for(site);
    let caption = x_media::site::caption_from_fields(
        &format,
        &cached.caption,
        &cached.url,
        x_media::site::CaptionFields {
            author: &cached.author,
            author_url: &cached.author_url,
            title: &cached.title,
            content: &cached.content,
            tags: &cached.tags,
        },
    );
    let items: Vec<MediaItemPayload> = cached
        .media
        .iter()
        .map(|m| cached_media_payload(m, cached.sensitive))
        .collect();
    *hint.lock() = ActionHint::for_items(&items);
    let task = build_send_task(
        &chat_data,
        target,
        cached.url.clone(),
        caption,
        items,
        Some(cached),
        locale,
    );
    dispatch_send(ctx, target.chat_id, reply_to, &task, key, locale, started).await;
}

async fn send_fetched_post(
    ctx: &AppContext<'_>,
    target: SendTarget<'_>,
    cache_key: Option<&str>,
    fetched: &x_media::site::Fetched,
    hint: &parking_lot::Mutex<ActionHint>,
    started: std::time::Instant,
) {
    crate::telemetry::note_fetch_success(fetched.site_id);
    let reply_to = target.reply_to();
    let Some(chat_data) = settings_or_report(ctx, target.chat_id, reply_to, target.user_lang).await
    else {
        return;
    };
    let locale = resolve_locale_from(
        chat_data.language,
        target.user_lang,
        ctx.config.default_language,
    );
    let format = chat_data.format_for(fetched.site_id);
    let caption = fetched.caption_with(&format);
    let key = match cache_key {
        Some(key) => std::borrow::Cow::Borrowed(key),
        None => std::borrow::Cow::Owned(log_key(&fetched.source_url)),
    };
    let items: Vec<MediaItemPayload> = fetched
        .media
        .iter()
        .filter_map(|media| media_to_payload_with_key(media, fetched.sensitive, Some(&key)))
        .collect();
    if items.is_empty() {
        // A post with no sendable media is still a post: send its text through
        // the same caption pipeline the media path would attach.
        let text = fetched
            .render_fields()
            .map(|f| x_media::site::compose_text(f.title, f.content))
            .unwrap_or_default();
        let caption =
            send::quote_long_caption(&caption, &text, ctx.config.caption_quote_text_chars);
        send::send_text_post(
            ctx,
            target.chat_id,
            target.reply_to_message_id,
            caption.into_owned(),
            locale,
        )
        .await;
        return;
    }
    let cache_data = cached_snapshot(fetched);
    *hint.lock() = ActionHint::for_items(&items);
    let task = build_send_task(
        &chat_data,
        target,
        fetched.source_url.clone(),
        caption,
        items,
        cache_data,
        locale,
    );
    // Hand the keep-alive temp dirs (ugoira / bsky remux / misskey transcode)
    // to the retry registry so queued retries can still read the local files
    // after `fetched` drops. Shared (`Arc`), so concurrent duplicates hold
    // their own ref.
    let keep_alive = fetched.keep_alive_dirs();
    if !keep_alive.is_empty() {
        send::KEEP_ALIVE.lock().extend(keep_alive);
    }
    dispatch_send(ctx, target.chat_id, reply_to, &task, &key, locale, started).await;
}

async fn url_media_inner(
    ctx: &AppContext<'_>,
    target: SendTarget<'_>,
    url: &str,
    precomputed_key: Option<String>,
    prefetched_cache: Option<CachedPost>,
    hint: &parking_lot::Mutex<ActionHint>,
) {
    let reply_to = target.reply_to();
    // Whole-link timer for the result lines: fetch (ugoira encode, HLS remux
    // included) + cache lookup + upload — the wait the user actually had.
    let started = std::time::Instant::now();
    let cache_key = precomputed_key.or_else(|| x_media::site::cache_key(url));

    // Link cache: a post sent before is re-sent from Telegram file ids —
    // no source-site request, no download, no upload. Keyed by the
    // normalized post id so x.com / fxtwitter / /photo/N variants collide.
    // Reuse a cache hit already loaded by `handle_message` without hitting
    // SQLite a second time; on a miss we still check once in case an earlier
    // queued job for the same post populated the cache while this job waited.
    if let Some(key) = cache_key.as_deref() {
        let cached = match prefetched_cache {
            Some(cached) => Some(cached),
            None => ctx.link_cache.get(key, ctx.config.link_cache_ttl).await,
        };
        if let Some(cached) = cached {
            send_cached_post(ctx, target, key, cached, hint, started).await;
            return;
        }
    }

    let key_label = cache_key.as_deref().unwrap_or("<unsupported>");
    log::debug!("fetching [key={key_label}]");
    log::trace!("fetching {}", super::log_escape(url));
    // One fetch per post at a time: a concurrent duplicate of this link waits
    // for *this* fetch instead of running its own.
    let outcome = fetch_shared(url, cache_key.as_deref()).await;
    match &*outcome {
        // Unsupported links are ignored silently (Python parity).
        Ok(None) => {
            log::debug!("no site pattern matches the link; ignoring");
            log::trace!("no site pattern matches {}", super::log_escape(url));
        }
        // Retries exhausted: notify the user.
        Err(e) => {
            let err_text = e.to_string();
            let site = cache_key
                .as_deref()
                .and_then(|k| k.split(':').next())
                .unwrap_or("unknown");
            crate::telemetry::record_fetch_error(site, &err_text);
            if let Some(alert) = crate::telemetry::note_fetch_failure(site, e) {
                ctx.notify_admins(&alert).await;
            }
            log::log!(
                fetch_error_log_level(e),
                "fetch failed [key={key_label}] chat={}: {}",
                target.chat_id,
                super::log_escape(&err_text)
            );
            let locale = resolve_locale(ctx, target.chat_id, target.user_lang).await;
            let _ = reply(
                ctx.sender,
                target.chat_id,
                reply_to,
                fetch_error_message(locale, e),
            )
            .await;
        }
        Ok(Some(fetched)) => {
            send_fetched_post(ctx, target, cache_key.as_deref(), fetched, hint, started).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ctx::test_support::{TestStores, cached_photo, permanent_error};
    use crate::media_sender::test_support::{MockSender, Outcome};
    use std::time::Duration;

    #[tokio::test]
    async fn cache_hit_sends_file_ids_and_degrades_on_permanent_failure() {
        let stores = TestStores::new();
        let sender = MockSender::scripted(
            vec![Outcome::GroupErr, Outcome::MessageErr],
            permanent_error,
        );
        let ctx = stores.ctx(&sender);
        stores.link_cache().put("twitter:1", &cached_photo()).await;

        url_media(
            &ctx,
            1,
            2,
            "https://x.com/u/status/1",
            PostSend::FromChat,
            None,
        )
        .await;

        // The cached file id went out as a group send; the permanent failure
        // then triggered the fire-and-forget reply (its mock error is fine).
        assert_eq!(sender.calls(), vec!["send_media_group", "send_message"]);
        // The entry is degraded, not dropped: the next request re-sends from
        // the source URL without a fetch.
        let entry = stores
            .link_cache()
            .get("twitter:1", Duration::from_secs(3600))
            .await
            .expect("a stale file id must not cost the whole entry");
        assert!(entry.media[0].file_id.is_empty());
        assert_eq!(entry.media[0].url, "https://pbs.twimg.com/media/photo.jpg");
    }

    /// A degraded entry (see the test above) sends the source URL: no fetch,
    /// no download of the post's data, and no upload of our own — Telegram
    /// fetches the media it is pointed at. The absence of a `send_message`
    /// (which the fetch-error path would emit) is what proves no fetch ran.
    #[tokio::test]
    async fn a_degraded_entry_sends_by_url_without_fetching() {
        let stores = TestStores::new();
        let sender = MockSender::scripted(vec![Outcome::GroupOk], permanent_error);
        let ctx = stores.ctx(&sender);
        let mut cached = cached_photo();
        cached.media[0].file_id.clear();
        stores.link_cache().put("twitter:1", &cached).await;

        url_media(
            &ctx,
            1,
            2,
            "https://x.com/u/status/1",
            PostSend::FromChat,
            None,
        )
        .await;

        assert_eq!(sender.calls(), vec!["send_media_group"]);
        // Still cached, still degraded: a degraded entry keeps serving.
        let entry = stores
            .link_cache()
            .get("twitter:1", Duration::from_secs(3600))
            .await
            .expect("the entry must stay");
        assert!(entry.media[0].file_id.is_empty());
    }

    /// A settings read failure must drop the send, not fall back to defaults:
    /// sending anyway silently ignored the chat's channel forward and
    /// edit-before-forward, and wrote those defaults into the retry payload.
    #[tokio::test]
    async fn an_unreadable_settings_row_drops_the_send_and_tells_the_user() {
        let stores = TestStores::new();
        let sender = MockSender::scripted(vec![Outcome::MessageOk], permanent_error);
        let ctx = stores.ctx(&sender);
        stores.link_cache().put("twitter:1", &cached_photo()).await;
        // Force the read to fail (the missing-table shape `state.rs` uses).
        let raw = rusqlite::Connection::open(stores.db_path()).unwrap();
        raw.execute_batch("DROP TABLE chat_state").unwrap();

        url_media(
            &ctx,
            1,
            2,
            "https://x.com/u/status/1",
            PostSend::FromChat,
            None,
        )
        .await;

        assert_eq!(
            sender.calls(),
            vec!["send_message"],
            "no media may go out without the chat's settings; the user is told instead"
        );
    }

    /// A repeat request for a single-gif post re-sends the cached file id
    /// instead of failing: the animation path used to hand the id to
    /// `input_file_for`, which read it as a local path and answered "local
    /// media file missing" (permanent), so the second request of a gif link
    /// always failed and only the third — from the degraded entry — worked.
    #[tokio::test]
    async fn a_cached_animation_sends_by_file_id() {
        let stores = TestStores::new();
        let sender = MockSender::scripted(vec![Outcome::AnimationOk], permanent_error);
        let ctx = stores.ctx(&sender);
        let mut entry = cached_photo();
        entry.media = vec![CachedMedia::new(
            CachedMediaKind::Animation,
            "AgAC-gif",
            "https://p/1.gif",
        )];
        stores.link_cache().put("twitter:1", &entry).await;

        url_media(
            &ctx,
            1,
            2,
            "https://x.com/u/status/1",
            PostSend::FromChat,
            None,
        )
        .await;

        assert_eq!(sender.calls(), vec!["send_animation"]);
        assert_eq!(
            sender.animation_files(),
            vec!["AgAC-gif"],
            "a cached gif must go out as its file id, not as an upload"
        );
    }

    /// The two payload shapes a cached item can take, asserted directly: the
    /// file id when there is one, the source URL when the entry was degraded.
    #[test]
    fn cached_media_payload_prefers_the_file_id_over_the_url() {
        let with_id = CachedMedia::new(CachedMediaKind::Photo, "AgAC", "https://p/1.jpg");
        match cached_media_payload(&with_id, true) {
            MediaItemPayload::Photo {
                media: MediaRef::FileId(media),
                has_spoiler,
                ..
            } => {
                assert_eq!(media, "AgAC", "a cached send must go by file id");
                assert!(has_spoiler);
            }
            other => panic!("expected a photo payload by file id, got {other:?}"),
        }

        let mut degraded = CachedMedia::new(CachedMediaKind::Video, "", "https://v/1.mp4");
        degraded.fallback_url = Some("https://v/1_low.mp4".into());
        degraded.thumbnail_url = Some("https://v/1_thumb.jpg".into());
        match cached_media_payload(&degraded, false) {
            MediaItemPayload::Video {
                media: MediaRef::Source(media),
                fallback_url,
                thumbnail,
                ..
            } => {
                assert_eq!(media, "https://v/1.mp4", "a degraded send goes by URL");
                assert_eq!(fallback_url.as_deref(), Some("https://v/1_low.mp4"));
                assert_eq!(thumbnail.as_deref(), Some("https://v/1_thumb.jpg"));
            }
            other => panic!("expected a video payload by URL, got {other:?}"),
        }
    }

    #[test]
    fn media_to_payload_rejects_an_upstream_local_path() {
        let media = Media::Illustration {
            source: x_media::media::MediaSource::remote("/etc/passwd"),
            thumbnail_url: Some("/etc/passwd".into()),
            fallback_url: Some("https://safe.example/fallback.jpg".into()),
        };
        assert!(media_to_payload(&media, false).is_none());
    }

    /// Adapter output (bsky remux, pixiv ugoira, misskey transcode) arrives as
    /// `MediaSource::Local` carrying its `Arc<TempDir>` handle, so it passes
    /// directly without filesystem guessing.
    #[test]
    fn media_to_payload_accepts_an_adapter_temp_video() {
        let dir = tempfile::Builder::new()
            .prefix(x_media::TEMP_FILE_PREFIX)
            .tempdir()
            .unwrap();
        let path = dir.path().join("video.mp4");
        std::fs::write(&path, b"mp4").unwrap();
        let media = Media::Video {
            source: x_media::media::MediaSource::local(path, std::sync::Arc::new(dir)),
            thumbnail_url: None,
            fallback_url: None,
        };
        assert!(matches!(
            media_to_payload(&media, false),
            Some(MediaItemPayload::Video {
                media: MediaRef::Source(_),
                ..
            })
        ));
    }

    /// An upstream string naming a `tgxmb-` path still arrives as
    /// `MediaSource::Remote` and is rejected because it is not an HTTP(S) URL.
    #[test]
    fn media_to_payload_rejects_a_tgxmb_dir_outside_the_temp_root() {
        let media = Media::Video {
            source: x_media::media::MediaSource::remote("/tmp/tgxmb-fake/video.mp4"),
            thumbnail_url: None,
            fallback_url: None,
        };
        assert!(media_to_payload(&media, false).is_none());
    }

    /// The caption-quote threshold matches the post's text inside the caption,
    /// so a long-text cache hit is quoted and a short-text one is not.
    #[tokio::test]
    async fn cache_hit_quotes_a_long_text_caption() {
        let mut stores = TestStores::new();
        stores.config_mut().caption_quote_text_chars = 3;
        let prefix = "https://x.com/u/status/1\n<a href=\"au\">a</a>: ";

        for (text, expected) in [
            (
                "abc",
                format!("{prefix}<blockquote expandable>abc</blockquote>"),
            ),
            ("ab", format!("{prefix}ab")),
        ] {
            let sender = MockSender::scripted(vec![Outcome::GroupOk], permanent_error);
            let ctx = stores.ctx(&sender);
            let mut entry = cached_photo();
            entry.caption = format!("{prefix}{text}");
            entry.title = String::new();
            entry.content = text.into();
            stores.link_cache().put("twitter:1", &entry).await;

            url_media(
                &ctx,
                1,
                2,
                "https://x.com/u/status/1",
                PostSend::FromChat,
                None,
            )
            .await;

            assert_eq!(sender.captions(), vec![expected], "text {text:?}");
        }
    }

    /// A post with no media of its own is delivered as its text instead of
    /// "No media found" (live: reaching the branch needs a real fetch, since
    /// `Fetched` cannot be built outside x-media). Run with
    /// `cargo test -p xmedia-bot -- --ignored live`.
    #[tokio::test]
    #[ignore = "live network: fetches the post from its site"]
    async fn live_a_text_only_link_is_sent_as_text() {
        let stores = TestStores::new();
        let sender = MockSender::scripted(vec![Outcome::MessageOk], permanent_error);
        let ctx = stores.ctx(&sender);

        url_media(
            &ctx,
            1,
            2,
            "https://x.com/i/status/1992471125734142256",
            PostSend::FromChat,
            None,
        )
        .await;

        let non_action_calls: Vec<&'static str> = sender
            .calls()
            .into_iter()
            .filter(|call| *call != "send_chat_action")
            .collect();
        assert_eq!(
            non_action_calls,
            vec!["send_html_message"],
            "a media-less post is one HTML message, not a media send"
        );
        let text = &sender.messages()[0];
        assert!(text.contains("https://x.com/"), "{text}");
        assert!(text.contains("1992471125734142256"), "{text}");
    }

    #[tokio::test]
    async fn unsupported_url_is_ignored_silently() {
        let stores = TestStores::new();
        let sender = MockSender::scripted(vec![], permanent_error);
        let ctx = stores.ctx(&sender);

        // No cache key → the fetch dispatcher returns Ok(None) without any
        // network; nothing is sent or replied.
        url_media(
            &ctx,
            1,
            2,
            "https://example.com/not-a-post",
            PostSend::FromChat,
            None,
        )
        .await;
        assert!(
            sender.calls().is_empty(),
            "unsupported URL finishes before ACTION_INITIAL_DELAY and emits nothing"
        );
    }

    // ── One fetch per post ───────────────────────────────────────────────

    /// Two callers asking for the same post while its fetch is in flight run
    /// one fetch between them: the duplicate (a second chat, a batch forward
    /// and a retry) waits for that result instead of paying for its own.
    #[tokio::test]
    async fn concurrent_callers_share_one_fetch() {
        let map = parking_lot::Mutex::new(HashMap::new());
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let fetch = || async {
            calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(50)).await;
            7u32
        };

        let (first, second) = tokio::join!(
            shared_fetch(&map, "twitter:1", fetch),
            shared_fetch(&map, "twitter:1", fetch)
        );

        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(*first, 7);
        assert!(std::sync::Arc::ptr_eq(&first, &second), "one shared result");
        assert!(
            map.lock().is_empty(),
            "the entry must not outlive the fetch"
        );
    }

    /// The dedup is *concurrent* only. A caller arriving after the fetch
    /// settled fetches again: the source may have changed, and a failure is
    /// deliberately not cached (the user is told to try again).
    #[tokio::test]
    async fn a_later_call_fetches_again() {
        let map = parking_lot::Mutex::new(HashMap::new());
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let counting = |value: u32| {
            let calls = &calls;
            async move {
                calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                value
            }
        };

        let first = shared_fetch(&map, "twitter:1", || counting(1)).await;
        let second = shared_fetch(&map, "twitter:1", || counting(2)).await;

        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);
        assert_eq!((*first, *second), (1, 2));
        assert!(!std::sync::Arc::ptr_eq(&first, &second));
    }

    /// A cancelled fetch must not strand the callers that joined it: a live
    /// entry whose sharer is gone holds a sender, and the waiters would wait
    /// for a value that can never come. They fetch for themselves.
    #[tokio::test]
    async fn a_cancelled_fetch_does_not_strand_waiters() {
        let map = parking_lot::Mutex::new(HashMap::new());
        let calls = std::sync::atomic::AtomicUsize::new(0);

        // A fetch that never finishes, cancelled by the timeout below once it
        // has installed its entry.
        let slow = shared_fetch(&map, "twitter:1", || async {
            calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            std::future::pending::<()>().await;
            0u32
        });
        assert!(
            tokio::time::timeout(Duration::from_millis(50), slow)
                .await
                .is_err(),
            "the sharer must still be waiting when it is cancelled"
        );

        // Its entry is gone, and the next caller fetches its own value.
        let value = shared_fetch(&map, "twitter:1", || async {
            calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            5u32
        })
        .await;
        assert_eq!(*value, 5);
        assert!(map.lock().is_empty());
    }

    /// When a leader is cancelled while multiple waiters are subscribed, the
    /// surviving waiters re-elect a *single* new leader instead of all running
    /// `fetch` concurrently (no thundering herd).
    #[tokio::test]
    async fn cancelled_leader_elects_single_replacement_without_thundering_herd() {
        let map: std::sync::Arc<parking_lot::Mutex<HashMap<String, SharedFetch<u32>>>> =
            std::sync::Arc::new(parking_lot::Mutex::new(HashMap::new()));
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let leader_started = std::sync::Arc::new(tokio::sync::Notify::new());

        let leader = {
            let map = std::sync::Arc::clone(&map);
            let calls = std::sync::Arc::clone(&calls);
            let leader_started = std::sync::Arc::clone(&leader_started);
            tokio::spawn(async move {
                shared_fetch(&map, "twitter:1", || async move {
                    calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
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
            let map = std::sync::Arc::clone(&map);
            let calls = std::sync::Arc::clone(&calls);
            waiters.push(tokio::spawn(async move {
                shared_fetch(&map, "twitter:1", || async move {
                    calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(40)).await;
                    42u32
                })
                .await
            }));
        }

        // Wait deterministically until all 3 waiters have subscribed to the
        // initial leader inside the lock.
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
            calls.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "1 cancelled leader + 1 newly elected leader (not 1 + 3)"
        );
        assert!(results.iter().all(|v| **v == 42));
        assert!(std::sync::Arc::ptr_eq(&results[0], &results[1]));
        assert!(std::sync::Arc::ptr_eq(&results[0], &results[2]));
        assert!(map.lock().is_empty());
    }

    // ── Send modes: the URL flow vs `/test` ─────────────────────────────

    /// A chat that has both post-send actions configured.
    async fn seed_post_send_settings(ctx: &AppContext<'_>) {
        ctx.chat_store
            .update(1, |data| {
                data.forward_channel_id = Some(2);
                data.edit_before_forward = true;
            })
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn chat_settings_apply_to_the_normal_link_flow() {
        let stores = TestStores::new();
        let sender =
            MockSender::scripted(vec![Outcome::GroupOk, Outcome::MessageOk], permanent_error);
        let ctx = stores.ctx(&sender);
        stores.link_cache().put("twitter:1", &cached_photo()).await;
        seed_post_send_settings(&ctx).await;

        url_media(
            &ctx,
            1,
            2,
            "https://x.com/u/status/1",
            PostSend::FromChat,
            None,
        )
        .await;

        // Media group, then the edit prompt (edit-before-forward wins over the
        // channel forward, which only runs once the prompt is confirmed).
        assert_eq!(sender.calls(), vec!["send_media_group", "send_message"]);
    }

    #[tokio::test]
    async fn test_mode_sends_the_media_without_forwarding_or_editing() {
        let stores = TestStores::new();
        // Only the group send is scripted: any forward (copy_messages) or edit
        // prompt (send_message) would panic with "unexpected outcome".
        let sender = MockSender::scripted(vec![Outcome::GroupOk], permanent_error);
        let ctx = stores.ctx(&sender);
        stores.link_cache().put("twitter:1", &cached_photo()).await;
        seed_post_send_settings(&ctx).await;

        url_media(
            &ctx,
            1,
            2,
            "https://x.com/u/status/1",
            PostSend::Suppressed,
            None,
        )
        .await;

        assert_eq!(sender.calls(), vec!["send_media_group"]);
        // The send is otherwise ordinary: the post stays cached (this is also
        // the retention control for the eviction case above).
        assert!(
            stores
                .link_cache()
                .get("twitter:1", Duration::from_secs(3600))
                .await
                .is_some()
        );
    }

    #[test]
    fn send_mode_decides_whether_chat_actions_ride_along() {
        let chat = ChatData {
            forward_channel_id: Some(2),
            edit_before_forward: true,
            ..ChatData::default()
        };

        let with_chat = build_send_task(
            &chat,
            SendTarget {
                chat_id: 1,
                reply_to_message_id: 2,
                post_send: PostSend::FromChat,
                user_lang: None,
            },
            "https://x.com/u/status/1".into(),
            "cap".into(),
            vec![],
            None,
            Locale::En,
        );
        let Task::SendMediaSequence { meta, .. } = with_chat else {
            panic!("expected a media sequence task");
        };
        assert!(meta.edit_before_forward);
        assert_eq!(meta.forward_channel_id, Some(2));

        let suppressed = build_send_task(
            &chat,
            SendTarget {
                chat_id: 1,
                reply_to_message_id: 2,
                post_send: PostSend::Suppressed,
                user_lang: None,
            },
            "https://x.com/u/status/1".into(),
            "cap".into(),
            vec![],
            None,
            Locale::En,
        );
        let Task::SendMediaSequence { meta, .. } = suppressed else {
            panic!("expected a media sequence task");
        };
        assert!(
            !meta.edit_before_forward,
            "`/test` must not open an edit prompt"
        );
        assert_eq!(meta.forward_channel_id, None, "`/test` must not forward");
        // Dead-letter notification still reaches the chat that asked.
        assert_eq!(meta.notify_chat_id, Some(1));
    }

    #[test]
    fn only_url_carrying_entities_yield_a_link() {
        use teloxide::types::MessageEntityKind;
        let post = "https://x.com/u/status/1";
        assert_eq!(
            url_of(&MessageEntityKind::Url, post),
            Some(post.to_string())
        );
        // A text link keeps its target, not the words the user sees.
        assert_eq!(
            url_of(
                &MessageEntityKind::TextLink {
                    url: url::Url::parse(post).unwrap()
                },
                "the post"
            ),
            Some(post.to_string())
        );
        for kind in [
            MessageEntityKind::Bold,
            MessageEntityKind::Code,
            MessageEntityKind::Hashtag,
            MessageEntityKind::Mention,
        ] {
            assert_eq!(url_of(&kind, "#nope"), None, "{kind:?}");
        }
        // Plain text that is no URL still comes back when it is a `Url` entity
        // (the fetch layer ignores what no site claims, and the user gets the
        // one explanatory reply it produces).
        assert_eq!(
            url_of(&MessageEntityKind::Url, "https://example.com/x"),
            Some("https://example.com/x".to_string())
        );
    }

    #[test]
    fn dedupe_supported_urls_normalizes_and_filters() {
        // Two variants of one post, and a text link to the same post: one entry,
        // the first one seen, paired with its normalized cache key.
        assert_eq!(
            dedupe_supported_urls([
                "https://x.com/u/status/1".into(),
                "https://x.com/u/status/1/photo/1".into(),
                "https://x.com/u/status/1".into(),
            ]),
            vec![("https://x.com/u/status/1".into(), "twitter:1".into())]
        );
        // Different posts both survive, in order; unsupported URLs are dropped.
        assert_eq!(
            dedupe_supported_urls([
                "https://example.com/a".into(),
                "https://x.com/a/status/1".into(),
                "https://x.com/b/status/2".into(),
                "https://example.com/b".into(),
            ]),
            vec![
                ("https://x.com/a/status/1".into(), "twitter:1".into()),
                ("https://x.com/b/status/2".into(), "twitter:2".into()),
            ]
        );
        assert!(dedupe_supported_urls(Vec::<String>::new()).is_empty());
    }

    #[tokio::test]
    async fn url_media_job_uses_prefetched_cache_without_re_querying_link_cache() {
        let stores = TestStores::new();
        // Drop link_cache table to prove url_media_job never touches SQLite
        // when `UrlJob::cached` already carries the hit from `handle_message`.
        let raw = rusqlite::Connection::open(stores.db_path()).unwrap();
        raw.execute_batch("DROP TABLE link_cache").unwrap();
        let sender = MockSender::scripted(vec![Outcome::GroupOk], permanent_error);
        let ctx = stores.ctx(&sender);

        url_media_job(
            &ctx,
            UrlJob {
                chat_id: 1,
                reply_to_message_id: 2,
                url: "https://x.com/u/status/1".into(),
                cache_key: "twitter:1".into(),
                cached: Some(cached_photo()),
                user_lang: None,
            },
        )
        .await;

        assert_eq!(sender.calls(), vec!["send_media_group"]);
    }

    #[test]
    fn fetch_errors_map_to_distinct_user_messages() {
        use x_media::site::FetchError;

        let disabled = fetch_error_message(Locale::En, &FetchError::Disabled { site: "pixiv" });
        assert_eq!(disabled, "Pixiv support is disabled on this bot.");
        assert_eq!(
            fetch_error_message(Locale::En, &FetchError::NotFound),
            "Post not found (deleted, private or unavailable)."
        );
        let sensitive = fetch_error_message(Locale::En, &FetchError::Sensitive);
        assert!(sensitive.contains("TWITTER_AUTH_TOKEN"), "{sensitive}");
        let blocked = fetch_error_message(Locale::En, &FetchError::Blocked);
        assert!(blocked.contains("refused"), "{blocked}");
    }

    #[test]
    fn action_hint_follows_the_media_kind() {
        use MediaItemPayload::{Animation, Photo, Video};

        let photo = || Photo {
            media: MediaRef::Source("https://p/1.jpg".into()),
            has_spoiler: false,
            fallback_url: None,
        };
        let video = || Video {
            media: MediaRef::Source("https://v/1.mp4".into()),
            has_spoiler: false,
            thumbnail: None,
            fallback_url: None,
        };

        // Unknown before the fetch: the pipeline starts on "typing".
        assert!(matches!(ActionHint::Typing.action(), ChatAction::Typing));
        assert!(matches!(
            ActionHint::for_items(&[photo()]).action(),
            ChatAction::UploadPhoto
        ));
        assert!(matches!(
            ActionHint::for_items(&[
                video(),
                Animation {
                    media: MediaRef::Source("https://v/2.mp4".into()),
                    has_spoiler: false,
                }
            ])
            .action(),
            ChatAction::UploadVideo
        ));
        // A mixed post takes the photo label: `photos_first` always leads with
        // a photo, which is what Telegram shows.
        assert!(matches!(
            ActionHint::for_items(&[video(), photo()]).action(),
            ChatAction::UploadPhoto
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn a_long_pipeline_keeps_the_chat_action_alive() {
        let sender = MockSender::scripted(vec![], permanent_error);
        let hint = parking_lot::Mutex::new(ActionHint::Typing);
        // Three refresh windows of work: Telegram would have dropped the
        // indicator twice without the keep-alive.
        let pipeline = async { tokio::time::sleep(ACTION_REFRESH * 3).await };

        run_with_chat_action(&sender, 1, &hint, pipeline).await;

        let actions = sender
            .calls()
            .iter()
            .filter(|call| **call == "send_chat_action")
            .count();
        assert_eq!(actions, 3, "expected the initial action plus two refreshes");
    }

    #[tokio::test(start_paused = true)]
    async fn fast_pipeline_skips_chat_action_and_slow_pipeline_sends_after_delay() {
        let fast_sender = MockSender::scripted(vec![], permanent_error);
        let hint = parking_lot::Mutex::new(ActionHint::Typing);
        run_with_chat_action(&fast_sender, 1, &hint, async {
            tokio::time::sleep(ACTION_INITIAL_DELAY - Duration::from_millis(1)).await;
        })
        .await;
        assert!(
            fast_sender.calls().is_empty(),
            "a fast pipeline must not spend a send_chat_action request"
        );

        let slow_sender = MockSender::scripted(vec![], permanent_error);
        run_with_chat_action(&slow_sender, 1, &hint, async {
            tokio::time::sleep(ACTION_INITIAL_DELAY + Duration::from_millis(50)).await;
        })
        .await;
        assert_eq!(
            slow_sender.calls(),
            vec!["send_chat_action"],
            "a pipeline lasting past ACTION_INITIAL_DELAY must emit the initial indicator"
        );
    }

    #[test]
    fn single_animated_media_routes_to_send_animation() {
        let media = Media::Animated {
            source: x_media::media::MediaSource::remote("https://video.twimg.com/g.mp4"),
            thumbnail_url: Some("https://pbs.twimg.com/g.jpg".into()),
        };
        let payload = media_to_payload(&media, true).expect("animated media payload");
        assert!(
            matches!(
                &payload,
                MediaItemPayload::Animation {
                    media: MediaRef::Source(url),
                    has_spoiler: true,
                } if url == "https://video.twimg.com/g.mp4"
            ),
            "expected Animation payload, got {payload:?}"
        );

        let task = build_send_task(
            &ChatData::default(),
            SendTarget {
                chat_id: 1,
                reply_to_message_id: 2,
                post_send: PostSend::FromChat,
                user_lang: None,
            },
            "https://x.com/u/status/1".into(),
            "cap".into(),
            vec![payload],
            None,
            Locale::En,
        );
        assert!(
            matches!(task, Task::SendAnimation { .. }),
            "single animated item must build Task::SendAnimation, got {task:?}"
        );
    }

    #[tokio::test]
    async fn repeated_auth_or_risk_control_alerts_are_delivered_to_admins() {
        let mut stores = TestStores::new();
        stores.config_mut().admin_ids = vec![1001, 1002];
        let sender = MockSender::scripted(
            vec![Outcome::MessageOk, Outcome::MessageOk],
            permanent_error,
        );
        let ctx = stores.ctx(&sender);

        let mut tracker = crate::telemetry::AlertTracker::default();
        let err = x_media::site::FetchError::RiskControl {
            site: "bilibili",
            code: "-352".into(),
        };
        for i in 0..2 {
            assert!(
                tracker
                    .note_failure("bilibili", &err, 1_000 + i, false, false)
                    .is_none()
            );
        }
        let alert = tracker
            .note_failure("bilibili", &err, 1_003, false, false)
            .expect("3rd failure produces admin alert");
        ctx.notify_admins(&alert).await;

        assert_eq!(sender.messages().len(), 2);
        assert!(
            sender
                .messages()
                .iter()
                .all(|text| text.contains("Bilibili risk control"))
        );
    }

    #[test]
    fn fetch_error_log_level_separates_expected_transient_and_fault_classes() {
        use x_media::site::FetchError;

        assert_eq!(
            fetch_error_log_level(&FetchError::NotFound),
            log::Level::Info
        );
        assert_eq!(
            fetch_error_log_level(&FetchError::Sensitive),
            log::Level::Info
        );
        assert_eq!(
            fetch_error_log_level(&FetchError::Disabled { site: "pixiv" }),
            log::Level::Info
        );
        assert_eq!(
            fetch_error_log_level(&FetchError::RateLimited {
                site: "twitter",
                retry_after_secs: 15,
            }),
            log::Level::Warn
        );
        assert_eq!(
            fetch_error_log_level(&FetchError::RiskControl {
                site: "bilibili",
                code: "-352".into(),
            }),
            log::Level::Warn
        );
        assert_eq!(
            fetch_error_log_level(&FetchError::Transient("timeout".into())),
            log::Level::Warn
        );
        assert_eq!(
            fetch_error_log_level(&FetchError::TooLarge),
            log::Level::Warn
        );
        assert_eq!(
            fetch_error_log_level(&FetchError::Blocked),
            log::Level::Error
        );
        assert_eq!(
            fetch_error_log_level(&FetchError::MediaPrep("ffmpeg".into())),
            log::Level::Error
        );
    }
}
