//! Inline query handling with a keystroke debounce: only a query stable for
//! [`INLINE_DEBOUNCE`] triggers a fetch, and repeats are served by Telegram's
//! inline cache instead of re-fetching.

use crate::ctx::AppContext;
use crate::link_cache::{CachedMediaKind, CachedPost};
use std::collections::HashMap;
use std::sync::LazyLock;
use teloxide::RequestError;
use teloxide::prelude::*;
use teloxide::types::{
    FileId, InlineQuery, InlineQueryResult, InlineQueryResultCachedMpeg4Gif,
    InlineQueryResultCachedPhoto, InlineQueryResultCachedVideo, InlineQueryResultGif,
    InlineQueryResultMpeg4Gif, InlineQueryResultPhoto, InlineQueryResultVideo, ParseMode,
};
use x_media::media::Media;

/// Debounce window for inline queries: Telegram fires an inline query on
/// every keystroke, and each prefix of a pasted URL (e.g. `.../status/12`,
/// `.../status/123`, ...) already matches the site patterns. Without a
/// debounce every keystroke triggers a fetch (3 attempts!) of a half-typed
/// post id. Only answer once the query has been stable for this long.
const INLINE_DEBOUNCE: std::time::Duration = std::time::Duration::from_millis(800);

/// Cache window Telegram holds non-empty inline results for.
const INLINE_CACHE_SECS: u32 = 300;

/// How long a debounce entry is worth keeping: the window Telegram caches a
/// non-empty inline answer for (`answer_inline_query` asks for
/// [`INLINE_CACHE_SECS`]). Past it a repeat is sent to the bot again and has to
/// be answered fresh, so the entry would only suppress a fetch the user is
/// waiting for.
const INLINE_STATE_TTL: std::time::Duration =
    std::time::Duration::from_secs(INLINE_CACHE_SECS as u64);

/// Last seen inline query per user and whether it was already answered.
/// Guards the debounce timer: a repeat of an answered query is served by
/// Telegram's inline cache (see `cache_time`), not by another fetch. Keyed by
/// user id — a single shared slot would let one user's typing burst (or a
/// different user's query) cancel another user's pending answer.
struct InlineDebounceState {
    query: String,
    generation: u64,
    answered: bool,
    last_seen: std::time::Instant,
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
struct DebounceStates {
    entries: HashMap<u64, InlineDebounceState>,
    generation: u64,
}

impl DebounceStates {
    /// Records `query` as the user's newest query. Returns false when it is a
    /// live repeat whose non-empty answer already went out (Telegram's inline
    /// cache serves it; re-fetching would only hit the source site again).
    fn note(&mut self, user_id: u64, query: &str) -> (bool, u64) {
        self.note_at(user_id, query, std::time::Instant::now())
    }

    fn note_at(&mut self, user_id: u64, query: &str, now: std::time::Instant) -> (bool, u64) {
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
                answered: false,
                last_seen: now,
                pending_task: None,
            },
        );
        (true, generation)
    }

    /// Associates a spawned debounce sleep task with `(user_id, generation)` so
    /// a newer keystroke, cache hit, or idle prune aborts it immediately instead
    /// of keeping superseded sleep tasks alive until [`INLINE_DEBOUNCE`] elapses.
    /// If the entry was already replaced or cancelled before the handle could be
    /// attached, the handle is aborted immediately.
    fn attach_handle(&mut self, user_id: u64, generation: u64, handle: tokio::task::AbortHandle) {
        let Some(state) = self.entries.get_mut(&user_id) else {
            handle.abort();
            return;
        };
        if state.generation != generation {
            handle.abort();
            return;
        }
        // If `claim` already ran for this generation, let the in-flight answer
        // finish rather than storing a handle that a later keystroke would abort.
        if !state.answered
            && let Some(prev) = state.pending_task.replace(handle)
        {
            prev.abort();
        }
    }

    /// Cancels any pending or remembered debounce state for `user_id` so an
    /// earlier prefix's sleep task cannot claim and overwrite a direct hit.
    fn cancel(&mut self, user_id: u64) {
        self.generation = self.generation.wrapping_add(1);
        self.entries.remove(&user_id);
    }

    /// Drops entries no query has touched for `idle_for`. Split from the clock
    /// so the boundary is testable without ageing a monotonic instant.
    fn prune_idle_at(&mut self, now: std::time::Instant, idle_for: std::time::Duration) -> usize {
        let before = self.entries.len();
        self.entries
            .retain(|_, state| now.saturating_duration_since(state.last_seen) < idle_for);
        before - self.entries.len()
    }
    fn claim(&mut self, user_id: u64, query: &str, generation: u64) -> bool {
        let Some(state) = self.entries.get_mut(&user_id) else {
            return false;
        };
        if state.query != query || state.generation != generation || state.answered {
            return false;
        }
        state.answered = true;
        state.pending_task = None;
        state.last_seen = std::time::Instant::now();
        true
    }

    fn release(&mut self, user_id: u64, query: &str, generation: u64) {
        if let Some(state) = self.entries.get_mut(&user_id)
            && state.query == query
            && state.generation == generation
        {
            state.answered = false;
            state.last_seen = std::time::Instant::now();
        }
    }
}

/// Drops debounce entries idle for [`INLINE_STATE_TTL`]; the 300 s sweep calls
/// this next to the rate limiter's prune. Returns how many were dropped.
pub(crate) fn prune_idle_states() -> usize {
    INLINE_DEBOUNCE_STATE
        .lock()
        .prune_idle_at(std::time::Instant::now(), INLINE_STATE_TTL)
}

pub(crate) fn state_count() -> usize {
    INLINE_DEBOUNCE_STATE.lock().entries.len()
}

static INLINE_DEBOUNCE_STATE: LazyLock<parking_lot::Mutex<DebounceStates>> =
    LazyLock::new(|| parking_lot::Mutex::new(DebounceStates::default()));

pub async fn inline_query_handler(bot: Bot, query: InlineQuery) -> Result<(), RequestError> {
    let ctx = AppContext::from_statics(&bot);
    if !ctx.config.is_allowed(None, Some(query.from.id.0 as i64)) {
        log::debug!(
            "ignoring inline query from unauthorized user={}",
            query.from.id.0
        );
        return answer(ctx.sender, query.id, Vec::new()).await;
    }
    let user_id = query.from.id.0;
    let trimmed = query.query.trim();
    if trimmed.is_empty() {
        INLINE_DEBOUNCE_STATE.lock().cancel(user_id);
        return answer_inline_query(&ctx, query).await.map(|_| ());
    }
    let Some(key) = x_media::site::cache_key(trimmed) else {
        INLINE_DEBOUNCE_STATE.lock().cancel(user_id);
        return answer_inline_query(&ctx, query).await.map(|_| ());
    };
    // Link-cache hits require no remote fetch: answer immediately without
    // debounce suppression and cancel any older typing-prefix sleep task.
    if let Some(cached) = ctx.link_cache.get(&key, ctx.config.link_cache_ttl).await {
        log::debug!("inline link cache hit for [key={key}] user={user_id}");
        INLINE_DEBOUNCE_STATE.lock().cancel(user_id);
        if let Err(e) = answer_cached(&ctx, query.id, &cached).await {
            log::error!(
                "inline cached answer failed for [key={key}]: {}",
                super::log_escape(&e.to_string())
            );
            return Err(e);
        }
        return respond(());
    }
    // Key debounce by the raw query so whitespace variants (which Telegram
    // treats as distinct uncached queries) are not suppressed prematurely.
    let debounce_key = query.query.clone();
    let key_label = key;
    let (should_answer, generation) = INLINE_DEBOUNCE_STATE.lock().note(user_id, &debounce_key);
    if !should_answer {
        return respond(());
    }
    let handle = tokio::spawn(async move {
        tokio::time::sleep(INLINE_DEBOUNCE).await;
        if !INLINE_DEBOUNCE_STATE
            .lock()
            .claim(user_id, &debounce_key, generation)
        {
            return;
        }
        let ctx = AppContext::from_statics(&bot);
        match answer_inline_query(&ctx, query).await {
            Ok(true) => {}
            Ok(false) => {
                INLINE_DEBOUNCE_STATE
                    .lock()
                    .release(user_id, &debounce_key, generation);
            }
            Err(e) => {
                log::error!(
                    "inline answer failed for [key={key_label}]: {}",
                    super::log_escape(&e.to_string())
                );
                INLINE_DEBOUNCE_STATE
                    .lock()
                    .release(user_id, &debounce_key, generation);
            }
        }
    });
    INLINE_DEBOUNCE_STATE
        .lock()
        .attach_handle(user_id, generation, handle.abort_handle());
    respond(())
}

async fn answer_cached(
    ctx: &AppContext<'_>,
    query_id: teloxide::types::InlineQueryId,
    cached: &CachedPost,
) -> Result<bool, RequestError> {
    let caption = inline_caption(cached, ctx.config.caption_quote_text_chars);
    let results = cached_inline_results(cached, &caption);
    let non_empty = !results.is_empty();
    answer(ctx.sender, query_id, results).await?;
    Ok(non_empty)
}

/// Answers the inline query behind a post URL. Returns `Ok(true)` when a
/// non-empty answer was sent (cached by Telegram for [`INLINE_CACHE_SECS`]), or
/// `Ok(false)` when an empty answer was sent (`cache_time = 0`, must not
/// suppress future repeats).
async fn answer_inline_query(
    ctx: &AppContext<'_>,
    query: InlineQuery,
) -> Result<bool, RequestError> {
    let query_text = query.query.trim();
    let key = x_media::site::cache_key(query_text);
    // The query is user input: `debug` keeps only its normalized key, the
    // text itself is `trace` (same split as the message handler).
    log::debug!(
        "inline query [key={}]",
        key.as_deref().unwrap_or("<unsupported>")
    );
    log::trace!("inline query: {}", super::log_escape(query_text));
    let Some(key) = key else {
        answer(ctx.sender, query.id, Vec::new()).await?;
        return Ok(false);
    };
    // A post that was already sent to some chat is answered from the link
    // cache: its Telegram file ids make the answer instant, and — unlike a URL
    // result, which Telegram must fetch itself — they carry media that a
    // hotlink-protected host (pixiv's pximg.net) or a locally encoded file
    // (ugoira MP4, bsky remux) can never serve inline. That media used to be
    // skipped outright, so a pixiv link answered empty.
    if let Some(cached) = ctx.link_cache.get(&key, ctx.config.link_cache_ttl).await {
        return answer_cached(ctx, query.id, &cached).await;
    }
    let uid = query.from.id.0 as i64;
    if x_media::site::supports_inline_fetch(query_text)
        && !ctx.config.admin_ids.contains(&uid)
        && crate::rate_limit::try_acquire_user_fetch(uid).is_some()
    {
        log::debug!("inline fetch throttled for user={uid}");
        answer(ctx.sender, query.id, Vec::new()).await?;
        return Ok(false);
    }
    // No retries: the debounce plus a 1s/2s backoff would outlast the inline
    // query the answer belongs to. Skip sites/embeds that only yield local or
    // header-protected media.
    match x_media::site::fetch_inline(query_text).await {
        Ok(Some(fetched)) => {
            // Inline results have the same 1024-char caption limit as regular
            // messages; truncate once here for all items, then apply the same
            // long-post quoting as the send paths. The built-in caption is what
            // an inline answer can use: there is no chat whose per-site format
            // could apply, so the render fields come from the fetch itself.
            let caption = x_media::site::truncate_caption(&fetched.caption);
            let text = fetched
                .render_fields()
                .map(|f| x_media::site::compose_text(f.title, f.content))
                .unwrap_or_default();
            let caption = crate::send::quote_long_caption(
                &caption,
                &text,
                ctx.config.caption_quote_text_chars,
            );
            let video_title =
                inline_video_title(&fetched.title, &fetched.content, &fetched.source_url);
            let results = fetched_inline_results(&fetched.media, &video_title, &caption);
            let non_empty = !results.is_empty();
            answer(ctx.sender, query.id, results).await?;
            Ok(non_empty)
        }
        Ok(None) => {
            log::debug!("inline: no site match for [key={key}] user={uid}");
            if let Err(e) = answer(ctx.sender, query.id, Vec::new()).await {
                log::error!(
                    "inline empty answer failed for [key={key}]: {}",
                    super::log_escape(&e.to_string())
                );
                return Err(e);
            }
            Ok(false)
        }
        Err(err) => {
            log::warn!(
                "inline fetch failed for [key={key}] user={uid}: {}",
                super::log_escape(&err.to_string())
            );
            if let Err(e) = answer(ctx.sender, query.id, Vec::new()).await {
                log::error!(
                    "inline empty answer failed for [key={key}]: {}",
                    super::log_escape(&e.to_string())
                );
                return Err(e);
            }
            Ok(false)
        }
    }
}

fn cap_inline_title(s: &str) -> String {
    const MAX_INLINE_TITLE_CHARS: usize = 64;
    if s.chars().count() <= MAX_INLINE_TITLE_CHARS {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(MAX_INLINE_TITLE_CHARS - 1).collect();
        out.push('…');
        out
    }
}

/// Telegram rejects `InlineQueryResultVideo` / `CachedVideo` with an empty
/// `title`, so platforms without a title (X/Twitter, Bluesky, Misskey) fall
/// back to the first non-empty line of text, then the post URL, then `"Video"`.
fn inline_video_title(title: &str, content: &str, url: &str) -> String {
    let title = title.trim();
    if !title.is_empty() {
        return cap_inline_title(title);
    }
    if let Some(line) = content.lines().map(str::trim).find(|l| !l.is_empty()) {
        return cap_inline_title(line);
    }
    let url = url.trim();
    if !url.is_empty() {
        return cap_inline_title(url);
    }
    "Video".to_string()
}

fn is_gif_url(url: &url::Url) -> bool {
    url.path().to_ascii_lowercase().ends_with(".gif")
}

fn fetched_inline_results(
    media_list: &[Media],
    video_title: &str,
    caption: &str,
) -> Vec<InlineQueryResult> {
    let mut results = Vec::new();
    for (i, media) in media_list.iter().enumerate() {
        // Locally produced media (ugoira MP4, bsky remux, misskey transcode)
        // has no remote URL Telegram can fetch.
        let Some(raw_url) = media.remote_url() else {
            continue;
        };
        // Telegram fetches an inline result's URL itself and cannot
        // send site-specific headers, so hotlink-protected media
        // (pixiv's pximg.net) would render as a broken file there.
        if x_media::site::needs_media_headers(raw_url) {
            log::debug!("inline: skipping hotlink-protected media {i}");
            continue;
        }
        let Some(url) = url::Url::parse(raw_url).ok() else {
            continue;
        };
        let valid_thumb = media
            .thumbnail_url()
            .map(str::trim)
            .filter(|t| !t.is_empty() && !x_media::site::needs_media_headers(t))
            .and_then(|t| url::Url::parse(t).ok())
            .filter(|u| matches!(u.scheme(), "http" | "https"));
        let thumbnail = match media {
            Media::Illustration { .. } => valid_thumb.unwrap_or_else(|| url.clone()),
            Media::Video { .. } | Media::Animated { .. } => match valid_thumb {
                Some(t) => t,
                None => {
                    log::debug!("inline: skipping video/animation without usable thumbnail {i}");
                    continue;
                }
            },
        };
        // Inline photo results have their own (smaller) size cap; use
        // the reduced variant when one exists.
        let url = media
            .smaller_url()
            .filter(|u| !x_media::site::needs_media_headers(u))
            .and_then(|u| url::Url::parse(u).ok())
            .unwrap_or(url);
        results.push(url_result(
            i.to_string(),
            match media {
                Media::Illustration { .. } => CachedMediaKind::Photo,
                Media::Video { .. } => CachedMediaKind::Video,
                Media::Animated { .. } => CachedMediaKind::Animation,
            },
            url,
            thumbnail,
            video_title.to_string(),
            caption.to_string(),
        ));
    }
    results
}

/// The caption of an inline answer, from a cached post: the caption that was
/// sent (the site's built-in one, truncated) plus the long-post quoting the
/// send paths apply.
fn inline_caption(cached: &CachedPost, quote_chars: usize) -> String {
    let text = x_media::site::compose_text(&cached.title, &cached.content);
    crate::send::quote_long_caption(
        &x_media::site::truncate_caption(&cached.caption),
        &text,
        quote_chars,
    )
    .into_owned()
}

/// One inline result pointing Telegram at a URL it fetches itself.
fn url_result(
    id: String,
    kind: CachedMediaKind,
    url: url::Url,
    thumbnail: url::Url,
    title: String,
    caption: String,
) -> InlineQueryResult {
    let parse_mode = ParseMode::Html;
    match kind {
        CachedMediaKind::Photo => InlineQueryResult::Photo(
            InlineQueryResultPhoto::new(id, url, thumbnail)
                .caption(caption)
                .parse_mode(parse_mode),
        ),
        CachedMediaKind::Video => InlineQueryResult::Video(
            InlineQueryResultVideo::new(
                id,
                url,
                "video/mp4".parse().expect("valid mime"),
                thumbnail,
                title,
            )
            .caption(caption)
            .parse_mode(parse_mode),
        ),
        CachedMediaKind::Animation => {
            if is_gif_url(&url) {
                InlineQueryResult::Gif(
                    InlineQueryResultGif::new(id, url, thumbnail)
                        .caption(caption)
                        .parse_mode(parse_mode),
                )
            } else {
                InlineQueryResult::Mpeg4Gif(
                    InlineQueryResultMpeg4Gif::new(id, url, thumbnail)
                        .caption(caption)
                        .parse_mode(parse_mode),
                )
            }
        }
    }
}

/// One inline result served from a Telegram file id.
fn cached_result(
    id: String,
    kind: CachedMediaKind,
    file_id: String,
    title: String,
    caption: String,
) -> InlineQueryResult {
    let parse_mode = ParseMode::Html;
    let file_id = FileId(file_id);
    match kind {
        CachedMediaKind::Photo => InlineQueryResult::CachedPhoto(
            InlineQueryResultCachedPhoto::new(id, file_id)
                .caption(caption)
                .parse_mode(parse_mode),
        ),
        CachedMediaKind::Video => InlineQueryResult::CachedVideo(
            InlineQueryResultCachedVideo::new(id, file_id, title)
                .caption(caption)
                .parse_mode(parse_mode),
        ),
        CachedMediaKind::Animation => InlineQueryResult::CachedMpeg4Gif(
            InlineQueryResultCachedMpeg4Gif::new(id, file_id)
                .caption(caption)
                .parse_mode(parse_mode),
        ),
    }
}

/// The inline results a cached post answers with, one per media item: from the
/// file id when the entry has one, else from the source URL (a degraded entry
/// keeps only URLs). A URL item that needs site headers is skipped as in the
/// fetch path; a *file id* needs no headers, which is what makes a pixiv post
/// answerable inline.
fn cached_inline_results(cached: &CachedPost, caption: &str) -> Vec<InlineQueryResult> {
    let decoded_title = html_escape::decode_html_entities(&cached.title);
    let decoded_content = html_escape::decode_html_entities(&cached.content);
    let video_title = inline_video_title(&decoded_title, &decoded_content, &cached.url);
    cached
        .media
        .iter()
        .enumerate()
        .filter_map(|(i, media)| {
            let id = i.to_string();
            let caption = || caption.to_string();
            if media.has_file_id() {
                return Some(cached_result(
                    id,
                    media.kind,
                    media.file_id.clone(),
                    video_title.clone(),
                    caption(),
                ));
            }
            if x_media::site::needs_media_headers(&media.url) {
                log::debug!("inline: skipping hotlink-protected cached media {i}");
                return None;
            }
            let url = url::Url::parse(&media.url).ok()?;
            let valid_thumb = media
                .thumbnail_url
                .as_deref()
                .map(str::trim)
                .filter(|t| !t.is_empty() && !x_media::site::needs_media_headers(t))
                .and_then(|t| url::Url::parse(t).ok())
                .filter(|u| matches!(u.scheme(), "http" | "https"));
            let thumbnail = match media.kind {
                CachedMediaKind::Photo => valid_thumb.unwrap_or_else(|| url.clone()),
                CachedMediaKind::Animation if is_gif_url(&url) => {
                    valid_thumb.unwrap_or_else(|| url.clone())
                }
                CachedMediaKind::Video | CachedMediaKind::Animation => match valid_thumb {
                    Some(t) => t,
                    None => {
                        log::debug!(
                            "inline: skipping a cached video/mp4-gif with no thumbnail {i}"
                        );
                        return None;
                    }
                },
            };
            let url = media
                .fallback_url
                .as_deref()
                .filter(|u| !x_media::site::needs_media_headers(u))
                .and_then(|u| url::Url::parse(u).ok())
                .unwrap_or(url);
            Some(url_result(
                id,
                media.kind,
                url,
                thumbnail,
                video_title.clone(),
                caption(),
            ))
        })
        .collect()
}

/// Answers with `results` (an empty vec uses `cache_time = 0` so caching the
/// post shortly afterward works immediately; non-empty answers use
/// [`INLINE_CACHE_SECS`]).
async fn answer(
    sender: &dyn crate::media_sender::MediaSender,
    id: teloxide::types::InlineQueryId,
    mut results: Vec<InlineQueryResult>,
) -> Result<(), RequestError> {
    results.truncate(50);
    let cache_time = if results.is_empty() {
        log::debug!("inline: nothing Telegram can serve for the query; answering empty");
        0
    } else {
        INLINE_CACHE_SECS
    };
    sender.answer_inline_query(id, results, cache_time).await
}

#[cfg(test)]
mod tests {
    use super::{DebounceStates, INLINE_STATE_TTL, answer_inline_query, cached_inline_results};
    use crate::ctx::test_support::{TestStores, api_error, cached_photo};
    use crate::link_cache::{CachedMedia, CachedMediaKind};
    use crate::media_sender::test_support::MockSender;
    use teloxide::types::InlineQuery;

    const URL_A: &str = "https://x.com/a/status/1";
    const URL_B: &str = "https://x.com/b/status/2";

    fn inline_query(url: &str) -> InlineQuery {
        serde_json::from_value(serde_json::json!({
            "id": "42",
            "from": { "id": 5, "is_bot": false, "first_name": "u" },
            "query": url,
            "offset": "",
        }))
        .expect("a minimal inline query deserializes")
    }

    /// A post already in the link cache is answered from its file ids: no
    /// fetch, and — unlike a URL result — media Telegram could never fetch
    /// itself (a pixiv pximg URL) can be served.
    #[tokio::test]
    async fn a_cached_post_answers_from_its_file_ids() {
        let sender = MockSender::scripted(vec![], || api_error("boom"));
        let stores = TestStores::new();
        let ctx = stores.ctx(&sender);
        let mut entry = cached_photo();
        entry.media = vec![
            CachedMedia::new(
                CachedMediaKind::Photo,
                "AgAC-photo",
                "https://i.pximg.net/img-original/img/1.jpg",
            ),
            CachedMedia::new(
                CachedMediaKind::Animation,
                "AgAC-gif",
                "https://i.pximg.net/img-original/img/1.gif",
            ),
        ];
        stores.link_cache().put("twitter:1", &entry).await;

        let answered = answer_inline_query(&ctx, inline_query("https://x.com/u/status/1"))
            .await
            .unwrap();

        assert!(answered);
        assert_eq!(
            sender.inline_answers(),
            vec![vec!["cached_photo:AgAC-photo", "cached_gif:AgAC-gif"]],
            "every item goes out as its cached file id, hotlink protection and all"
        );
    }

    /// A degraded entry has no file ids left, so its URLs are used — and an
    /// item Telegram must not fetch (needs site headers) or cannot render (a
    /// video with no poster) is skipped. Nothing left means an *empty* answer:
    /// leaving the query unanswered makes the client spin and re-fetch on every
    /// keystroke.
    #[tokio::test]
    async fn a_degraded_cached_post_answers_with_urls_or_empty() {
        let sender = MockSender::scripted(vec![], || api_error("boom"));
        let stores = TestStores::new();
        let ctx = stores.ctx(&sender);

        let mut entry = cached_photo();
        let mut video_with_thumb = CachedMedia::new(CachedMediaKind::Video, "", "https://v/2.mp4");
        video_with_thumb.thumbnail_url = Some("https://v/2.jpg".into());
        entry.media = vec![
            CachedMedia::new(CachedMediaKind::Photo, "", "https://p/1.jpg"),
            CachedMedia::new(CachedMediaKind::Video, "", "https://v/1.mp4"),
            video_with_thumb,
        ];
        stores.link_cache().put("twitter:1", &entry).await;
        answer_inline_query(&ctx, inline_query("https://x.com/u/status/1"))
            .await
            .unwrap();
        assert_eq!(
            sender.inline_answers(),
            vec![vec!["photo:https://p/1.jpg", "video:https://v/2.mp4"]],
            "the photo and thumbnailed video go out by URL; the poster-less video is skipped"
        );

        // Nothing servable: a pixiv original needs a Referer Telegram does not
        // send.
        stores.link_cache().remove("twitter:1").await;
        let mut entry = cached_photo();
        entry.media = vec![CachedMedia::new(
            CachedMediaKind::Photo,
            "",
            "https://i.pximg.net/img-original/img/1.jpg",
        )];
        stores.link_cache().put("twitter:1", &entry).await;
        answer_inline_query(&ctx, inline_query("https://x.com/u/status/1"))
            .await
            .unwrap();
        assert_eq!(
            sender.inline_answers(),
            vec![
                vec![
                    "photo:https://p/1.jpg".to_string(),
                    "video:https://v/2.mp4".to_string()
                ],
                Vec::new()
            ],
            "a query with nothing servable is still answered, with no results"
        );
    }

    #[tokio::test]
    async fn unsupported_inline_query_answers_empty() {
        let sender = MockSender::scripted(vec![], || api_error("boom"));
        let stores = TestStores::new();
        let ctx = stores.ctx(&sender);
        let answered = answer_inline_query(&ctx, inline_query("not a supported post"))
            .await
            .unwrap();
        assert!(!answered);
        assert_eq!(sender.inline_answers(), vec![Vec::<String>::new()]);
        assert_eq!(sender.inline_cache_times(), vec![0]);
    }

    #[tokio::test]
    async fn answer_caps_cached_results_at_telegram_limit() {
        let sender = MockSender::scripted(vec![], || api_error("boom"));
        let mut entry = cached_photo();
        entry.media = (0..51)
            .map(|i| {
                CachedMedia::new(
                    CachedMediaKind::Photo,
                    format!("id-{i}"),
                    format!("https://p/{i}.jpg"),
                )
            })
            .collect();
        let results = cached_inline_results(&entry, "caption");
        assert!(results.len() > 50, "the builder itself may keep all items");
        super::answer(
            &sender,
            inline_query("https://x.com/u/status/1").id,
            results,
        )
        .await
        .unwrap();
        assert_eq!(sender.inline_answers()[0].len(), 50);
    }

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
        assert!(!states.note(1, URL_A).0);
        assert!(states.note(2, URL_A).0);
        let (_, generation) = states.note(2, URL_A);
        assert!(states.claim(2, URL_A, generation));
    }

    #[test]
    fn idle_states_are_pruned_and_live_ones_kept() {
        let mut states = DebounceStates::default();
        assert!(states.note(1, URL_A).0);
        let first = states.entries[&1].last_seen;
        std::thread::sleep(std::time::Duration::from_millis(2));
        assert!(states.note(2, URL_B).0);

        assert_eq!(
            states.prune_idle_at(first + INLINE_STATE_TTL, INLINE_STATE_TTL),
            1
        );
        assert!(!states.entries.contains_key(&1));
        assert!(states.entries.contains_key(&2));
        assert!(states.note(1, URL_A).0);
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

    #[tokio::test]
    async fn inline_fixes_empty_video_title_gif_kind_thumbnails_and_whitespace() {
        use super::Media;
        use teloxide::types::InlineQueryResult;

        // 1. Cached video with empty title falls back to non-empty title.
        let mut entry = cached_photo();
        entry.title = String::new();
        entry.content = "First line &amp; more\nSecond line".into();
        entry.media = vec![CachedMedia::new(
            CachedMediaKind::Video,
            "BAAC-vid",
            "https://video.twimg.com/v.mp4",
        )];
        let results = cached_inline_results(&entry, "caption");
        match &results[0] {
            InlineQueryResult::CachedVideo(v) => {
                assert!(
                    !v.title.trim().is_empty(),
                    "cached video title must not be empty"
                );
                assert_eq!(v.title, "First line & more");
            }
            other => panic!("expected CachedVideo, got {other:?}"),
        }

        // 2. Degraded .gif animation uses InlineQueryResult::Gif, while
        //    degraded .mp4 animation without thumbnail is skipped.
        let mut gif_entry = cached_photo();
        gif_entry.media = vec![
            CachedMedia::new(CachedMediaKind::Animation, "", "https://m.example/a.gif"),
            CachedMedia::new(
                CachedMediaKind::Animation,
                "",
                "https://video.twimg.com/g.mp4",
            ),
        ];
        let gif_results = cached_inline_results(&gif_entry, "caption");
        assert_eq!(
            gif_results.len(),
            1,
            "mp4 without thumbnail must be skipped"
        );
        assert!(
            matches!(&gif_results[0], InlineQueryResult::Gif(g) if g.gif_url.as_str() == "https://m.example/a.gif"),
            "expected InlineQueryResult::Gif, got {:?}",
            gif_results[0]
        );

        // 3. Query with leading/trailing whitespace still hits link cache.
        let sender = MockSender::scripted(vec![], || api_error("boom"));
        let stores = TestStores::new();
        let ctx = stores.ctx(&sender);
        stores.link_cache().put("twitter:1", &cached_photo()).await;
        answer_inline_query(&ctx, inline_query("  https://x.com/u/status/1  "))
            .await
            .unwrap();
        assert_eq!(
            sender.inline_answers(),
            vec![vec!["cached_photo:AgAC-file-id"]],
            "trimmed query must hit link cache"
        );

        // 4. URL results: video without usable thumbnail is skipped, video
        //    with thumbnail uses fallback title, .gif vs .mp4 animations map
        //    to Gif vs Mpeg4Gif.
        let built = super::fetched_inline_results(
            &[
                Media::Video {
                    source: x_media::media::MediaSource::remote(
                        "https://video.twimg.com/no-thumb.mp4",
                    ),
                    thumbnail_url: None,
                    fallback_url: None,
                },
                Media::Video {
                    source: x_media::media::MediaSource::remote("https://video.twimg.com/ok.mp4"),
                    thumbnail_url: Some("https://pbs.twimg.com/thumb.jpg".into()),
                    fallback_url: None,
                },
                Media::Animated {
                    source: x_media::media::MediaSource::remote("https://i0.hdslb.com/bfs/a.gif"),
                    thumbnail_url: Some("https://i0.hdslb.com/bfs/a.gif".into()),
                },
                Media::Animated {
                    source: x_media::media::MediaSource::remote("https://video.twimg.com/a.mp4"),
                    thumbnail_url: Some("https://pbs.twimg.com/a.jpg".into()),
                },
            ],
            &super::inline_video_title("", "Hello world", "https://x.com/u/status/1"),
            "caption",
        );
        assert_eq!(built.len(), 3);
        assert!(matches!(
            &built[0],
            InlineQueryResult::Video(v) if v.title == "Hello world" && v.thumbnail_url.as_str() == "https://pbs.twimg.com/thumb.jpg"
        ));
        assert!(matches!(&built[1], InlineQueryResult::Gif(_)));
        assert!(matches!(&built[2], InlineQueryResult::Mpeg4Gif(_)));
    }

    #[tokio::test]
    async fn uncached_pixiv_empty_answer_does_not_cache_or_block_later_cached_hit() {
        let sender = MockSender::scripted(vec![], || api_error("boom"));
        let stores = TestStores::new();
        let ctx = stores.ctx(&sender);

        // 1. Uncached Pixiv link: returns Ok(false) and answers empty with cache_time = 0.
        let answered = answer_inline_query(
            &ctx,
            inline_query("https://www.pixiv.net/artworks/152282656"),
        )
        .await
        .unwrap();
        assert!(
            !answered,
            "empty answer must return Ok(false) so debounce does not suppress future repeats"
        );
        assert_eq!(sender.inline_answers(), vec![Vec::<String>::new()]);
        assert_eq!(sender.inline_cache_times(), vec![0]);

        // 2. Link gets cached (e.g. sent in private chat).
        let mut entry = cached_photo();
        entry.url = "https://www.pixiv.net/artworks/152282656".into();
        entry.media = vec![CachedMedia::new(
            CachedMediaKind::Photo,
            "AgAC-pixiv",
            "https://i.pximg.net/img-original/img/2026/11/20/20/00/23/152282656_p0.png",
        )];
        stores.link_cache().put("pixiv:152282656", &entry).await;

        // 3. Same Pixiv link queried again now serves the cached file_id with cache_time = 300.
        let answered = answer_inline_query(
            &ctx,
            inline_query("https://www.pixiv.net/artworks/152282656"),
        )
        .await
        .unwrap();
        assert!(answered);
        assert_eq!(
            sender.inline_answers(),
            vec![Vec::new(), vec!["cached_photo:AgAC-pixiv".to_string()]]
        );
        assert_eq!(sender.inline_cache_times(), vec![0, 300]);
    }

    #[test]
    fn debounce_expires_in_note_and_cancel_invalidates_pending_generation() {
        let mut states = DebounceStates::default();
        let (should_answer, generation) = states.note(1, URL_A);
        assert!(should_answer);
        assert!(states.claim(1, URL_A, generation));
        let claimed_at = states.entries[&1].last_seen;

        // Still inside TTL -> suppressed.
        assert!(
            !states
                .note_at(1, URL_A, claimed_at + std::time::Duration::from_secs(10))
                .0
        );
        // Past TTL without running prune_idle_at -> allowed again.
        assert!(states.note_at(1, URL_A, claimed_at + INLINE_STATE_TTL).0);

        // cancel invalidates a pending un-claimed generation.
        let (should_answer, pending_gen) = states.note(1, URL_B);
        assert!(should_answer);
        states.cancel(1);
        assert!(!states.claim(1, URL_B, pending_gen));
    }

    #[tokio::test]
    async fn superseded_and_cancelled_debounce_tasks_are_aborted_immediately() {
        let mut states = DebounceStates::default();

        // 1. A newer query for the same user aborts the earlier sleeping task.
        let (_, gen_a) = states.note(1, URL_A);
        let task_a = tokio::spawn(std::future::pending::<()>());
        states.attach_handle(1, gen_a, task_a.abort_handle());

        let (_, gen_b) = states.note(1, URL_B);
        assert!(
            task_a.await.unwrap_err().is_cancelled(),
            "replacing a pending entry must abort the old sleep task"
        );

        // 2. Attaching a stale generation handle aborts it immediately.
        let stale_task = tokio::spawn(std::future::pending::<()>());
        states.attach_handle(1, gen_a, stale_task.abort_handle());
        assert!(
            stale_task.await.unwrap_err().is_cancelled(),
            "stale handle arriving after supersession must be aborted"
        );

        // 3. `cancel` aborts the user's current sleeping task.
        let task_b = tokio::spawn(std::future::pending::<()>());
        states.attach_handle(1, gen_b, task_b.abort_handle());
        states.cancel(1);
        assert!(
            task_b.await.unwrap_err().is_cancelled(),
            "cancel must abort the pending sleep task"
        );

        // 4. Once claimed, the task is no longer aborted by a subsequent note.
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
