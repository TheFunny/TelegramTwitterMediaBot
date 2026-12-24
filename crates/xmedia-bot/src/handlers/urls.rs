//! Per-URL media delivery pipeline: link-cache fast path, coalesced fetch,
//! task build, send dispatch, and user-facing fetch error mapping.

use super::chat_action::{ActionHint, run_with_chat_action};
use super::page_select::{PagePlan, PageSelection, resolve_page_plan};
use super::url_workers::UrlJob;
use super::{log_key, reply};
use crate::ctx::AppContext;
use crate::i18n::{Locale, resolve_locale, resolve_locale_from};
use crate::link_cache::{CachedMedia, CachedMediaKind, CachedPost};
use crate::send::{self, Delivery, MediaItemPayload, MediaRef, Task};
use crate::state::ChatData;
use teloxide::types::MessageId;
use x_media::media::Media;

/// The link-cache snapshot of a freshly fetched post: its caption and raw
/// metadata, with no media yet — the send fills in the Telegram file ids and
/// persists the entry.
pub(super) fn cached_snapshot(fetched: &x_media::site::Fetched) -> CachedPost {
    let fields = fetched.fields();
    CachedPost {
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
        pre_escaped: false,
    }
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
        Task::ForwardMessages { .. }
        | Task::ForwardMedia { .. }
        | Task::ForwardOriginals { .. } => unreachable!(),
    };
    // Fetch + cache lookup + upload: the whole wait the user sat through.
    let ms = started.elapsed().as_millis();
    match result {
        Ok(outcome) => {
            log::info!(
                "sent {} message(s) for [key={key}] chat={chat_id} in {ms}ms",
                outcome.message_ids.len(),
            );
            send::post_send_actions(ctx, task, outcome).await;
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
            let promised = if send::enqueue_retry(ctx, &task, delay_seconds).await {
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
            ctx.telemetry.record_send_error(&err_message);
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

/// Builds a degraded [`CachedPost`] snapshot containing every page's replayable
/// URLs (with empty `file_id`s) so a partial send (`#p...` or `max_pages`)
/// persists the full page list and merges `file_id`s by index without hiding
/// unsent pages from future requests.
fn cached_snapshot_with_media(
    fetched: &x_media::site::Fetched,
    all_items: &[MediaItemPayload],
) -> CachedPost {
    let mut post = cached_snapshot(fetched);
    post.media = all_items
        .iter()
        .map(|item| {
            let (kind, url, fallback_url, thumbnail_url) = match item {
                MediaItemPayload::Photo {
                    media,
                    fallback_url,
                    ..
                } => (
                    CachedMediaKind::Photo,
                    match media {
                        MediaRef::Source(u) if crate::send::is_http_url(u) => u.clone(),
                        _ => String::new(),
                    },
                    fallback_url.clone(),
                    None,
                ),
                MediaItemPayload::Video {
                    media,
                    thumbnail,
                    fallback_url,
                    ..
                } => (
                    CachedMediaKind::Video,
                    match media {
                        MediaRef::Source(u) if crate::send::is_http_url(u) => u.clone(),
                        _ => String::new(),
                    },
                    fallback_url.clone(),
                    thumbnail.clone(),
                ),
                MediaItemPayload::Animation { media, .. } => (
                    CachedMediaKind::Animation,
                    match media {
                        MediaRef::Source(u) if crate::send::is_http_url(u) => u.clone(),
                        _ => String::new(),
                    },
                    None,
                    None,
                ),
                MediaItemPayload::Document { media } => (
                    CachedMediaKind::Photo,
                    match media {
                        MediaRef::Source(u) if crate::send::is_http_url(u) => u.clone(),
                        _ => String::new(),
                    },
                    None,
                    None,
                ),
            };
            CachedMedia {
                kind,
                file_id: String::new(),
                url,
                fallback_url,
                thumbnail_url,
            }
        })
        .collect();
    post
}

/// Builds the send task from ready-made items, sharing the payload shape
/// between the fresh-fetch, link-cache and `/test` paths.
#[allow(clippy::too_many_arguments)]
fn build_send_task(
    chat_data: &ChatData,
    target: SendTarget<'_>,
    site_id: &str,
    sensitive: bool,
    source_url: String,
    caption: String,
    items: Vec<MediaItemPayload>,
    cache_data: Option<CachedPost>,
    selected_indices: Option<Vec<usize>>,
    page_truncation: Option<(usize, usize)>,
    locale: Locale,
) -> Task {
    // Notification ids stay set in both modes: a queued retry that
    // dead-letters should still tell the chat.
    let (
        edit_before_forward,
        forward_channel_id,
        forward_target,
        forward_target_name,
        forward_route_reason,
        silent_forward,
        original_file_mode,
    ) = match target.post_send {
        PostSend::FromChat => {
            let resolved = chat_data.resolve_route(site_id, sensitive);
            let (name, ft, reason) = match resolved {
                Some((name, ft, matched)) => (Some(name), Some(ft), Some(matched.code())),
                None => (None, None, None),
            };
            (
                chat_data.edit_before_forward,
                ft.as_ref().map(|t| t.chat_id),
                ft,
                name,
                reason,
                chat_data.silent_forward,
                chat_data.original_file_mode,
            )
        }
        PostSend::Suppressed => (
            false,
            None,
            None,
            None,
            None,
            false,
            crate::state::OriginalFileMode::Off,
        ),
    };
    Task::from_items(
        Delivery {
            chat_id: target.chat_id,
            reply_to_message_id: target.reply_to_message_id,
            edit_before_forward,
            forward_channel_id,
            forward_target,
            forward_target_name,
            forward_route_reason,
            silent_forward,
            original_file_mode,
            site_id: site_id.to_string(),
            sensitive,
            notify_chat_id: Some(target.chat_id),
            notify_message_id: Some(target.reply_to_message_id),
            locale: Some(locale),
            selected_indices,
            page_truncation,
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
#[cfg(test)]
pub(crate) async fn url_media(
    ctx: &AppContext<'_>,
    chat_id: i64,
    reply_to_message_id: i64,
    url: &str,
    post_send: PostSend,
    user_lang: Option<&str>,
) {
    url_media_with_cache(
        ctx,
        chat_id,
        reply_to_message_id,
        url,
        None,
        None,
        None,
        post_send,
        user_lang,
    )
    .await;
}

/// Variant of the URL pipeline accepting an already-resolved cache key,
/// optional cache hit, and optional `#p...` page selection.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn url_media_with_cache(
    ctx: &AppContext<'_>,
    chat_id: i64,
    reply_to_message_id: i64,
    url: &str,
    precomputed_key: Option<String>,
    prefetched_cache: Option<CachedPost>,
    pages: Option<&PageSelection>,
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
        url_media_inner(
            ctx,
            target,
            url,
            precomputed_key,
            prefetched_cache,
            pages,
            &hint,
        ),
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
            job.pages.as_ref(),
            &hint,
        ),
    )
    .await;
}

/// Log severity for a failed fetch: expected content/configuration outcomes
/// (`NotFound`, `Sensitive`, `Disabled`) stay at `info` instead of paging on
/// `error`; transient upstream hiccups are `warn`; auth/parse/encode faults
/// stay `error`.
fn fetch_error_log_level(err: &x_media::site::FetchError) -> log::Level {
    use x_media::site::FetchError;
    match err {
        FetchError::NotFound
        | FetchError::Sensitive
        | FetchError::Restricted { .. }
        | FetchError::Disabled { .. } => log::Level::Info,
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
        FetchError::Restricted { site } => {
            crate::tr!(locale, "fetch_error.restricted", site = site_title(site))
        }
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

/// Site ids are lowercase ASCII (`pixiv`, `yandere`); user-facing text
/// formats proper display names.
fn site_title(site: &str) -> String {
    if site == "yandere" {
        return "Yande.re".to_string();
    }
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
    pages: Option<&PageSelection>,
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
    let caption = cached.render_caption(&format);
    let all_items: Vec<MediaItemPayload> = cached
        .media
        .iter()
        .map(|m| cached_media_payload(m, cached.sensitive))
        .collect();
    let (items, selected_indices, page_truncation) =
        match resolve_page_plan(all_items.len(), pages, chat_data.max_pages) {
            PagePlan::All => (all_items, None, None),
            PagePlan::OutOfRange { total } => {
                let _ = reply(
                    ctx.sender,
                    target.chat_id,
                    reply_to,
                    crate::tr!(locale, "pages.out_of_range", total = total),
                )
                .await;
                return;
            }
            PagePlan::Subset {
                indices,
                total,
                truncated_by_limit,
            } => {
                let sliced: Vec<MediaItemPayload> =
                    indices.iter().map(|&i| all_items[i].clone()).collect();
                let truncation = truncated_by_limit.then_some((sliced.len(), total));
                (sliced, Some(indices), truncation)
            }
        };
    *hint.lock() = ActionHint::for_items(&items);
    let task = build_send_task(
        &chat_data,
        target,
        site,
        cached.sensitive,
        cached.url.clone(),
        caption,
        items,
        Some(cached),
        selected_indices,
        page_truncation,
        locale,
    );
    dispatch_send(ctx, target.chat_id, reply_to, &task, key, locale, started).await;
}

async fn send_fetched_post(
    ctx: &AppContext<'_>,
    target: SendTarget<'_>,
    cache_key: Option<&str>,
    fetched: &x_media::site::Fetched,
    pages: Option<&PageSelection>,
    hint: &parking_lot::Mutex<ActionHint>,
    started: std::time::Instant,
) {
    ctx.telemetry.note_fetch_success(fetched.site_id);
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
    let key = match cache_key {
        Some(key) => std::borrow::Cow::Borrowed(key),
        None => std::borrow::Cow::Owned(log_key(&fetched.source_url)),
    };
    let all_items: Vec<MediaItemPayload> = fetched
        .media
        .iter()
        .filter_map(|media| media_to_payload_with_key(media, fetched.sensitive, Some(&key)))
        .collect();
    if all_items.is_empty() {
        // A post with no sendable media is still a post: send its text through
        // the same caption pipeline the media path would attach.
        let caption =
            send::render_fetched_caption(fetched, &format, ctx.config.caption_quote_text_chars);
        send::send_text_post(
            ctx,
            target.chat_id,
            target.reply_to_message_id,
            caption,
            locale,
        )
        .await;
        return;
    }
    let (items, cache_data, selected_indices, page_truncation) =
        match resolve_page_plan(all_items.len(), pages, chat_data.max_pages) {
            PagePlan::All => (all_items, Some(cached_snapshot(fetched)), None, None),
            PagePlan::OutOfRange { total } => {
                let _ = reply(
                    ctx.sender,
                    target.chat_id,
                    reply_to,
                    crate::tr!(locale, "pages.out_of_range", total = total),
                )
                .await;
                return;
            }
            PagePlan::Subset {
                indices,
                total,
                truncated_by_limit,
            } => {
                let snapshot = cached_snapshot_with_media(fetched, &all_items);
                let sliced: Vec<MediaItemPayload> =
                    indices.iter().map(|&i| all_items[i].clone()).collect();
                let truncation = truncated_by_limit.then_some((sliced.len(), total));
                (sliced, Some(snapshot), Some(indices), truncation)
            }
        };
    let caption = fetched.caption_with(&format);
    *hint.lock() = ActionHint::for_items(&items);
    let task = build_send_task(
        &chat_data,
        target,
        fetched.site_id,
        fetched.sensitive,
        fetched.source_url.clone(),
        caption,
        items,
        cache_data,
        selected_indices,
        page_truncation,
        locale,
    );
    // Hand the keep-alive temp dirs (ugoira / bsky remux / misskey transcode)
    // to the retry registry so queued retries can still read the local files
    // after `fetched` drops. Shared (`Arc`), so concurrent duplicates hold
    // their own ref.
    let keep_alive = fetched.keep_alive_dirs();
    if !keep_alive.is_empty() {
        ctx.keep_alive.extend(keep_alive);
    }
    dispatch_send(ctx, target.chat_id, reply_to, &task, &key, locale, started).await;
}

async fn url_media_inner(
    ctx: &AppContext<'_>,
    target: SendTarget<'_>,
    url: &str,
    precomputed_key: Option<String>,
    prefetched_cache: Option<CachedPost>,
    pages: Option<&PageSelection>,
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
            send_cached_post(ctx, target, key, cached, pages, hint, started).await;
            return;
        }
    }

    let key_label = cache_key.as_deref().unwrap_or("<unsupported>");
    log::debug!("fetching [key={key_label}]");
    log::trace!("fetching {}", super::log_escape(url));
    // One fetch per post at a time: a concurrent duplicate of this link waits
    // for *this* fetch instead of running its own.
    let outcome = ctx.singleflight.fetch(url, cache_key.as_deref()).await;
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
            ctx.telemetry.record_fetch_error(site, &err_text);
            if let Some(alert) = ctx.telemetry.note_fetch_failure(site, e) {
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
            send_fetched_post(
                ctx,
                target,
                cache_key.as_deref(),
                fetched,
                pages,
                hint,
                started,
            )
            .await;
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
        let sender = MockSender::ok(vec![Outcome::GroupOk]);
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

    fn media_to_payload(media: &Media, sensitive: bool) -> Option<MediaItemPayload> {
        media_to_payload_with_key(media, sensitive, None)
    }

    #[test]
    fn media_to_payload_rejects_non_http_remote_paths() {
        for media in [
            Media::Illustration {
                source: x_media::media::MediaSource::remote("/etc/passwd"),
                thumbnail_url: Some("/etc/passwd".into()),
                fallback_url: Some("https://safe.example/fallback.jpg".into()),
            },
            // Even a path naming `tgxmb-` arrives as `MediaSource::Remote` when
            // coming from upstream JSON and must be rejected.
            Media::Video {
                source: x_media::media::MediaSource::remote("/tmp/tgxmb-fake/video.mp4"),
                thumbnail_url: None,
                fallback_url: None,
            },
        ] {
            assert!(media_to_payload(&media, false).is_none(), "{media:?}");
        }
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
            let sender = MockSender::ok(vec![Outcome::GroupOk]);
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
        let sender = MockSender::empty();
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
        let sender = MockSender::ok(vec![Outcome::GroupOk, Outcome::MessageOk]);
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
        let sender = MockSender::ok(vec![Outcome::GroupOk]);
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
            "twitter",
            false,
            "https://x.com/u/status/1".into(),
            "cap".into(),
            vec![],
            None,
            None,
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
            "twitter",
            false,
            "https://x.com/u/status/1".into(),
            "cap".into(),
            vec![],
            None,
            None,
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

    #[tokio::test]
    async fn url_media_job_uses_prefetched_cache_without_re_querying_link_cache() {
        let stores = TestStores::new();
        // Drop link_cache table to prove url_media_job never touches SQLite
        // when `UrlJob::cached` already carries the hit from `handle_message`.
        let raw = rusqlite::Connection::open(stores.db_path()).unwrap();
        raw.execute_batch("DROP TABLE link_cache").unwrap();
        let sender = MockSender::ok(vec![Outcome::GroupOk]);
        let ctx = stores.ctx(&sender);

        url_media_job(
            &ctx,
            UrlJob {
                chat_id: 1,
                reply_to_message_id: 2,
                url: "https://x.com/u/status/1".into(),
                cache_key: "twitter:1".into(),
                cached: Some(cached_photo()),
                pages: None,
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
        let restricted =
            fetch_error_message(Locale::En, &FetchError::Restricted { site: "danbooru" });
        assert!(
            restricted.contains("Danbooru") && restricted.contains("restricted"),
            "{restricted}"
        );
        assert_eq!(
            fetch_error_message(Locale::En, &FetchError::Disabled { site: "yandere" }),
            "Yande.re support is disabled on this bot."
        );
        let blocked = fetch_error_message(Locale::En, &FetchError::Blocked);
        assert!(blocked.contains("refused"), "{blocked}");
        for transient in [
            FetchError::RateLimited {
                site: "x",
                retry_after_secs: 5,
            },
            FetchError::RiskControl {
                site: "bilibili",
                code: "-352".into(),
            },
            FetchError::Transient("503".into()),
        ] {
            assert!(
                fetch_error_message(Locale::En, &transient).contains("unavailable right now"),
                "{transient:?}"
            );
        }
        assert!(
            fetch_error_message(Locale::En, &FetchError::MediaPrep("encode".into()))
                .contains("media")
        );
        assert!(fetch_error_message(Locale::En, &FetchError::TooLarge).contains("Failed to fetch"));
        assert!(fetch_error_message(Locale::ZhCn, &FetchError::NotFound).contains("未找到该帖子"));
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
            "twitter",
            true,
            "https://x.com/u/status/1".into(),
            "cap".into(),
            vec![payload],
            None,
            None,
            None,
            Locale::En,
        );
        assert!(
            matches!(task, Task::SendAnimation { .. }),
            "single animated item must build Task::SendAnimation, got {task:?}"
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
            fetch_error_log_level(&FetchError::Restricted { site: "danbooru" }),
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

    #[tokio::test]
    async fn cache_hit_covers_retry_enqueue_auto_forward_custom_format_and_degraded_eviction() {
        use teloxide::types::Seconds;

        // 1. Retryable send enqueues retry and notifies chat.
        let stores = TestStores::new();
        stores.link_cache().put("twitter:1", &cached_photo()).await;
        let retry_sender =
            MockSender::scripted(vec![Outcome::GroupErr, Outcome::MessageOk], || {
                teloxide::RequestError::RetryAfter(Seconds::from_seconds(7))
            });
        let ctx = stores.ctx(&retry_sender);
        url_media(
            &ctx,
            1,
            2,
            "https://x.com/u/status/1",
            PostSend::FromChat,
            None,
        )
        .await;
        assert_eq!(stores.queued_tasks().await, 1);
        assert!(
            retry_sender.messages()[0].contains("retrying in"),
            "{:?}",
            retry_sender.messages()
        );

        // 2. When enqueue fails on DB error, chat gets the non-queued notice instead.
        ctx.db
            .with_conn(|conn| {
                conn.execute_batch(
                    "CREATE TRIGGER block_url_task_insert BEFORE INSERT ON tasks \
                     BEGIN SELECT RAISE(ABORT, 'disk full'); END;",
                )
            })
            .await
            .unwrap();
        let no_queue_sender =
            MockSender::scripted(vec![Outcome::GroupErr, Outcome::MessageOk], || {
                teloxide::RequestError::RetryAfter(Seconds::from_seconds(7))
            });
        let no_queue_ctx = stores.ctx(&no_queue_sender);
        url_media(
            &no_queue_ctx,
            1,
            2,
            "https://x.com/u/status/1",
            PostSend::FromChat,
            None,
        )
        .await;
        assert!(
            no_queue_sender.messages()[0].contains("could not be queued"),
            "{:?}",
            no_queue_sender.messages()
        );

        // 3. Auto-forward (channel set, edit_before_forward off) + custom per-site format on cache hit.
        //    Use a cached animation so MockSender returns a non-empty message id for copy_messages.
        let fwd_stores = TestStores::new();
        fwd_stores
            .chat_store()
            .update(1, |d| {
                d.forward_channel_id = Some(99);
                d.edit_before_forward = false;
                d.message_format
                    .insert("twitter".into(), "{author} | {content}".into());
            })
            .await
            .unwrap();
        let mut entry = cached_photo();
        entry.author = "Alice".into();
        entry.content = "Body".into();
        entry.media = vec![CachedMedia::new(
            CachedMediaKind::Animation,
            "CgAC-auto-fwd",
            "https://video.twimg.com/a.mp4",
        )];
        fwd_stores.link_cache().put("twitter:1", &entry).await;
        let fwd_sender = MockSender::ok(vec![Outcome::AnimationOk, Outcome::CopyOk]);
        let fwd_ctx = fwd_stores.ctx(&fwd_sender);
        url_media(
            &fwd_ctx,
            1,
            2,
            "https://x.com/u/status/1",
            PostSend::FromChat,
            None,
        )
        .await;
        assert_eq!(fwd_sender.calls(), vec!["send_animation", "copy_messages"]);
        assert_eq!(fwd_sender.captions(), vec!["Alice | Body"]);

        // 4. Degraded entry failing permanently is evicted completely from link_cache.
        let mut degraded = cached_photo();
        degraded.media[0].file_id.clear();
        fwd_stores.link_cache().put("twitter:1", &degraded).await;
        let evict_sender =
            MockSender::scripted(vec![Outcome::GroupErr, Outcome::MessageOk], permanent_error);
        let evict_ctx = fwd_stores.ctx(&evict_sender);
        url_media(
            &evict_ctx,
            1,
            2,
            "https://x.com/u/status/1",
            PostSend::FromChat,
            None,
        )
        .await;
        assert!(
            fwd_stores
                .link_cache()
                .get("twitter:1", Duration::from_secs(3600))
                .await
                .is_none()
        );

        // 5. cached_media_payload covers Animation with and without file_id.
        let anim_id = CachedMedia::new(CachedMediaKind::Animation, "CgAC", "https://v/a.mp4");
        assert!(matches!(
            cached_media_payload(&anim_id, true),
            MediaItemPayload::Animation {
                media: MediaRef::FileId(ref id),
                has_spoiler: true
            } if id == "CgAC"
        ));
        let anim_url = CachedMedia::new(CachedMediaKind::Animation, "", "https://v/a.mp4");
        assert!(matches!(
            cached_media_payload(&anim_url, false),
            MediaItemPayload::Animation {
                media: MediaRef::Source(ref url),
                has_spoiler: false
            } if url == "https://v/a.mp4"
        ));
    }

    #[tokio::test]
    async fn cached_post_applies_max_pages_truncation_notice_and_out_of_range_selection() {
        let stores = TestStores::new();
        stores
            .chat_store()
            .update(1, |data| {
                data.max_pages = Some(2);
            })
            .await
            .unwrap();
        let mut entry = cached_photo();
        entry.media = (0..5)
            .map(|i| {
                CachedMedia::new(
                    CachedMediaKind::Photo,
                    format!("AgAC-p{i}"),
                    format!("https://pbs.twimg.com/media/p{i}.jpg"),
                )
            })
            .collect();
        stores.link_cache().put("twitter:1", &entry).await;

        // 1. No explicit selection -> capped at 2 pages + separate truncation reply.
        let sender = MockSender::ok(vec![Outcome::GroupOk, Outcome::MessageOk]);
        let ctx = stores.ctx(&sender);
        url_media_with_cache(
            &ctx,
            1,
            2,
            "https://x.com/u/status/1",
            Some("twitter:1".into()),
            None,
            None,
            PostSend::FromChat,
            None,
        )
        .await;
        assert_eq!(sender.group_sizes(), vec![2]);
        assert_eq!(sender.messages().len(), 1);
        assert!(
            sender.messages()[0].contains("1–2")
                && sender.messages()[0].contains("5")
                && sender.messages()[0].contains("#p3-4"),
            "{:?}",
            sender.messages()
        );

        // 2. Explicit `#p3-5` overrides max_pages=2 and sends no truncation notice.
        let sel_sender = MockSender::ok(vec![Outcome::GroupOk]);
        let sel_ctx = stores.ctx(&sel_sender);
        let sel = PageSelection::parse("#p3-5").unwrap();
        url_media_with_cache(
            &sel_ctx,
            1,
            2,
            "https://x.com/u/status/1",
            Some("twitter:1".into()),
            None,
            Some(&sel),
            PostSend::FromChat,
            None,
        )
        .await;
        assert_eq!(sel_sender.group_sizes(), vec![3]);
        assert!(sel_sender.messages().is_empty());

        // 3. Out-of-range `#p10-12` replies with out_of_range and sends no media.
        let oob_sender = MockSender::ok(vec![Outcome::MessageOk]);
        let oob_ctx = stores.ctx(&oob_sender);
        let oob = PageSelection::parse("#p10-12").unwrap();
        url_media_with_cache(
            &oob_ctx,
            1,
            2,
            "https://x.com/u/status/1",
            Some("twitter:1".into()),
            None,
            Some(&oob),
            PostSend::FromChat,
            None,
        )
        .await;
        assert!(oob_sender.group_sizes().is_empty());
        assert!(
            oob_sender.messages()[0].contains("5 page"),
            "{:?}",
            oob_sender.messages()
        );
    }
}
