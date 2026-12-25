//! Inline query handling with a keystroke debounce: only a query stable for
//! [`super::inline_debounce::INLINE_DEBOUNCE`] triggers a fetch, and repeats
//! are served by Telegram's inline cache instead of re-fetching.

use super::inline_debounce::{INLINE_CACHE_SECS, INLINE_DEBOUNCE};
use super::page_select::{PageSelection, split_url_and_selection};
use crate::ctx::AppContext;
use crate::i18n::{Locale, resolve_locale_from};
use crate::link_cache::{CachedMediaKind, CachedPost};
use crate::media_sender::InlineAnswerOptions;
use teloxide::RequestError;
use teloxide::prelude::*;
use teloxide::types::{
    FileId, InlineQuery, InlineQueryResult, InlineQueryResultArticle,
    InlineQueryResultCachedMpeg4Gif, InlineQueryResultCachedPhoto, InlineQueryResultCachedVideo,
    InlineQueryResultGif, InlineQueryResultMpeg4Gif, InlineQueryResultPhoto,
    InlineQueryResultVideo, InlineQueryResultsButton, InlineQueryResultsButtonKind,
    InputMessageContent, InputMessageContentText, ParseMode,
};
use x_media::media::Media;
use x_media::site::Fetched;

/// Handles the synchronous / immediate inline paths (allowlist, empty or
/// unsupported query, link-cache hit). Returns `Ok(Some(key))` only when the
/// query is an authorized, supported cache miss that needs debounced fetching.
async fn preflight_inline_query(
    ctx: &AppContext<'_>,
    query: &InlineQuery,
) -> Result<Option<String>, RequestError> {
    if !ctx.config.is_allowed(None, Some(query.from.id.0 as i64)) {
        log::debug!(
            "ignoring inline query from unauthorized user={}",
            query.from.id.0
        );
        answer(ctx.sender, query.id.clone(), Vec::new()).await?;
        return Ok(None);
    }
    let user_id = query.from.id.0;
    let (url, pages) = split_url_and_selection(&query.query);
    let Some(key) = (!url.is_empty())
        .then(|| x_media::site::cache_key(url))
        .flatten()
    else {
        ctx.inline_debounce.cancel(user_id);
        answer(ctx.sender, query.id.clone(), Vec::new()).await?;
        return Ok(None);
    };
    // Link-cache hits require no remote fetch: answer immediately without
    // debounce suppression and cancel any older typing-prefix sleep task.
    if let Some(cached) = ctx.link_cache.get(&key, ctx.config.link_cache_ttl).await {
        log::debug!("inline link cache hit for [key={key}] user={user_id}");
        ctx.inline_debounce.cancel(user_id);
        if let Err(e) = answer_cached(ctx, query, &key, &cached, pages.as_ref()).await {
            log::error!(
                "inline cached answer failed for [key={key}]: {}",
                super::log_escape(&e.to_string())
            );
            return Err(e);
        }
        return Ok(None);
    }
    Ok(Some(key))
}

pub async fn inline_query_handler(bot: Bot, query: InlineQuery) -> Result<(), RequestError> {
    let ctx = AppContext::from_statics(&bot);
    let Some(key_label) = preflight_inline_query(&ctx, &query).await? else {
        return respond(());
    };
    let user_id = query.from.id.0;
    // Key debounce by the raw query so whitespace variants (which Telegram
    // treats as distinct uncached queries) are not suppressed prematurely.
    let debounce_key = query.query.clone();
    let (should_answer, generation) = ctx.inline_debounce.note(user_id, &debounce_key);
    if !should_answer {
        return respond(());
    }
    let spawn_bot = bot.clone();
    let handle = tokio::spawn(async move {
        let ctx = AppContext::from_statics(&spawn_bot);
        tokio::time::sleep(INLINE_DEBOUNCE).await;
        if !ctx
            .inline_debounce
            .claim(user_id, &debounce_key, generation)
        {
            return;
        }
        match answer_inline_query(&ctx, query).await {
            Ok(true) => {
                ctx.inline_debounce
                    .mark_answered(user_id, &debounce_key, generation);
            }
            Ok(false) => {
                ctx.inline_debounce
                    .release(user_id, &debounce_key, generation);
            }
            Err(e) => {
                log::error!(
                    "inline answer failed for [key={key_label}]: {}",
                    super::log_escape(&e.to_string())
                );
                ctx.inline_debounce
                    .release(user_id, &debounce_key, generation);
            }
        }
    });
    ctx.inline_debounce
        .attach_handle(user_id, generation, handle.abort_handle());
    respond(())
}

async fn answer_cached(
    ctx: &AppContext<'_>,
    query: &InlineQuery,
    key: &str,
    cached: &CachedPost,
    pages: Option<&PageSelection>,
) -> Result<bool, RequestError> {
    let uid = query.from.id.0 as i64;
    let chat_data = ctx.chat_store.get(uid).await;
    let locale = resolve_locale_from(
        chat_data.language,
        query.from.language_code.as_deref(),
        ctx.config.default_language,
    );
    let site = key.split(':').next().unwrap_or("");
    let format = chat_data.format_for(site);
    let caption =
        crate::send::render_cached_caption(cached, &format, ctx.config.caption_quote_text_chars);
    let results = cached_inline_results_selected(cached, &caption, pages);
    if results.is_empty() && !cached.media.is_empty() && x_media::site::is_enabled(&cached.url) {
        let selected_non_empty = pages
            .map(|sel| !sel.resolve(cached.media.len()).is_empty())
            .unwrap_or(true);
        if selected_non_empty {
            return answer_cache_prompt(
                ctx,
                query.id.clone(),
                query.from.id.0,
                &cached.url,
                key,
                pages.cloned(),
                locale,
            )
            .await;
        }
    }
    let non_empty = !results.is_empty();
    answer(ctx.sender, query.id.clone(), results).await?;
    Ok(non_empty)
}

/// Answers the inline query behind a post URL. Returns `Ok(true)` when a
/// non-empty answer was sent (cached by Telegram for [`INLINE_CACHE_SECS`]), or
/// `Ok(false)` when an empty answer (with or without a cache-in-PM button) was
/// sent (`cache_time = 0`, must not suppress future repeats).
async fn answer_inline_query(
    ctx: &AppContext<'_>,
    query: InlineQuery,
) -> Result<bool, RequestError> {
    let (query_url, pages) = split_url_and_selection(&query.query);
    let key = (!query_url.is_empty())
        .then(|| x_media::site::cache_key(query_url))
        .flatten();
    // The query is user input: `debug` keeps only its normalized key, the
    // text itself is `trace` (same split as the message handler).
    log::debug!(
        "inline query [key={}]",
        key.as_deref().unwrap_or("<unsupported>")
    );
    log::trace!("inline query: {}", super::log_escape(query.query.trim()));
    let Some(key) = key else {
        answer(ctx.sender, query.id, Vec::new()).await?;
        return Ok(false);
    };
    // A post that was already sent to some chat is answered from the link
    // cache: its Telegram file ids make the answer instant, and — unlike a URL
    // result, which Telegram must fetch itself — they carry media that a
    // hotlink-protected host (pixiv's pximg.net) or a locally encoded file
    // (ugoira MP4, bsky remux) can never serve inline.
    if let Some(cached) = ctx.link_cache.get(&key, ctx.config.link_cache_ttl).await {
        return answer_cached(ctx, &query, &key, &cached, pages.as_ref()).await;
    }
    let uid = query.from.id.0 as i64;
    if x_media::site::is_enabled(query_url)
        && x_media::site::supports_inline_fetch(query_url)
        && !ctx.config.admin_ids.contains(&uid)
        && ctx.rate_limiters.try_acquire_user_fetch(uid).is_some()
    {
        log::debug!("inline fetch throttled for user={uid}");
        answer(ctx.sender, query.id, Vec::new()).await?;
        return Ok(false);
    }
    // No retries: the debounce plus a 1s/2s backoff would outlast the inline
    // query the answer belongs to. Skip sites/embeds that only yield local or
    // header-protected media.
    match x_media::site::fetch_inline(query_url).await {
        Ok(Some(fetched)) => {
            let chat_data = ctx.chat_store.get(uid).await;
            let locale = resolve_locale_from(
                chat_data.language,
                query.from.language_code.as_deref(),
                ctx.config.default_language,
            );
            let format = chat_data.format_for(fetched.site_id);
            let caption = crate::send::render_fetched_caption(
                &fetched,
                &format,
                ctx.config.caption_quote_text_chars,
            );
            let (results, needs_private_cache) =
                build_fetched_inline_results(&fetched, &caption, pages.as_ref());
            if !results.is_empty() {
                answer(ctx.sender, query.id, results).await?;
                return Ok(true);
            }
            if needs_private_cache {
                return answer_cache_prompt(
                    ctx,
                    query.id,
                    query.from.id.0,
                    query_url,
                    &key,
                    pages,
                    locale,
                )
                .await;
            }
            answer_empty(ctx.sender, query.id, &key).await
        }
        Ok(None) => {
            // An enabled site whose uncached media cannot be fetched by
            // Telegram directly (e.g. Pixiv): offer a button to jump to private
            // chat, parse & cache the post, and return.
            if x_media::site::is_enabled(query_url) {
                let chat_data = ctx.chat_store.get(uid).await;
                let locale = resolve_locale_from(
                    chat_data.language,
                    query.from.language_code.as_deref(),
                    ctx.config.default_language,
                );
                return answer_cache_prompt(
                    ctx,
                    query.id,
                    query.from.id.0,
                    query_url,
                    &key,
                    pages,
                    locale,
                )
                .await;
            }
            log::debug!("inline: no enabled site match for [key={key}] user={uid}");
            answer_empty(ctx.sender, query.id, &key).await
        }
        Err(err) => {
            let err_text = err.to_string();
            let site = key.split(':').next().unwrap_or("unknown");
            ctx.telemetry.record_fetch_error(site, &err_text);
            log::warn!(
                "inline fetch failed for [key={key}] user={uid}: {}",
                super::log_escape(&err_text)
            );
            answer_empty(ctx.sender, query.id, &key).await
        }
    }
}

async fn answer_cache_prompt(
    ctx: &AppContext<'_>,
    id: teloxide::types::InlineQueryId,
    user_id: u64,
    url: &str,
    key: &str,
    pages: Option<PageSelection>,
    locale: Locale,
) -> Result<bool, RequestError> {
    let start_param = ctx.inline_cache_tokens.issue(user_id, url, key, pages);
    let button = InlineQueryResultsButton {
        text: crate::tr!(locale, "inline.cache_button"),
        kind: InlineQueryResultsButtonKind::StartParameter(start_param),
    };
    if let Err(e) = ctx
        .sender
        .answer_inline_query(
            id,
            Vec::new(),
            InlineAnswerOptions {
                cache_time: 0,
                is_personal: true,
                button: Some(button),
            },
        )
        .await
    {
        log::error!(
            "inline cache-prompt answer failed for [key={key}]: {}",
            super::log_escape(&e.to_string())
        );
        return Err(e);
    }
    Ok(false)
}

async fn answer_empty(
    sender: &dyn crate::media_sender::MediaSender,
    id: teloxide::types::InlineQueryId,
    key: &str,
) -> Result<bool, RequestError> {
    if let Err(e) = answer(sender, id, Vec::new()).await {
        log::error!(
            "inline empty answer failed for [key={key}]: {}",
            super::log_escape(&e.to_string())
        );
        return Err(e);
    }
    Ok(false)
}

fn cap_inline_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

fn cap_inline_title(s: &str) -> String {
    cap_inline_chars(s, 64)
}

fn inline_article_title(fetched: &Fetched) -> String {
    let author = fetched.author.trim();
    if !author.is_empty() {
        return cap_inline_title(author);
    }
    inline_video_title(&fetched.title, &fetched.content, &fetched.source_url)
}

fn inline_article_description(fetched: &Fetched) -> Option<String> {
    let text = x_media::site::compose_text(&fetched.title, &fetched.content);
    let single_line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    (!single_line.is_empty()).then(|| cap_inline_chars(&single_line, 120))
}

/// Builds inline results for a freshly fetched post and reports whether an
/// empty result set was caused by unservable media (meaning the user can tap
/// the private-chat cache button to process and cache it).
fn build_fetched_inline_results(
    fetched: &Fetched,
    caption: &str,
    pages: Option<&PageSelection>,
) -> (Vec<InlineQueryResult>, bool) {
    let video_title = inline_video_title(&fetched.title, &fetched.content, &fetched.source_url);
    let selected_media: Vec<Media>;
    let media_slice: &[Media] = match pages {
        Some(sel) if !fetched.media.is_empty() => {
            let indices = sel.resolve(fetched.media.len());
            if indices.is_empty() {
                return (Vec::new(), false);
            }
            selected_media = indices.iter().map(|&i| fetched.media[i].clone()).collect();
            &selected_media
        }
        _ => &fetched.media,
    };
    let results = fetched_inline_results(media_slice, &video_title, caption);
    if !results.is_empty() {
        return (results, false);
    }
    if !fetched.inline_media_omitted && fetched.media.is_empty() {
        if !caption.trim().is_empty() {
            let mut article = InlineQueryResultArticle::new(
                "text",
                inline_article_title(fetched),
                InputMessageContent::Text(
                    InputMessageContentText::new(caption).parse_mode(ParseMode::Html),
                ),
            );
            if let Some(desc) = inline_article_description(fetched) {
                article = article.description(desc);
            }
            return (vec![InlineQueryResult::Article(article)], false);
        }
        return (Vec::new(), false);
    }
    // The post has media (either stripped during inline fetch or skipped for
    // headers / missing thumbnails) that private chat can fetch and cache.
    (Vec::new(), true)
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
#[cfg(test)]
fn cached_inline_results(cached: &CachedPost, caption: &str) -> Vec<InlineQueryResult> {
    cached_inline_results_selected(cached, caption, None)
}

fn cached_inline_results_selected(
    cached: &CachedPost,
    caption: &str,
    pages: Option<&PageSelection>,
) -> Vec<InlineQueryResult> {
    let raw_title = cached.raw_title();
    let raw_content = cached.raw_content();
    let video_title = inline_video_title(&raw_title, &raw_content, &cached.url);
    let indices: Vec<usize> = match pages {
        Some(sel) => sel.resolve(cached.media.len()),
        None => (0..cached.media.len()).collect(),
    };
    indices
        .into_iter()
        .filter_map(|i| {
            let media = cached.media.get(i)?;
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
/// [`INLINE_CACHE_SECS`] with `is_personal = true` so per-user `/set_format`
/// customizations never leak across users).
async fn answer(
    sender: &dyn crate::media_sender::MediaSender,
    id: teloxide::types::InlineQueryId,
    mut results: Vec<InlineQueryResult>,
) -> Result<(), RequestError> {
    results.truncate(50);
    let opts = if results.is_empty() {
        log::debug!("inline: nothing Telegram can serve for the query; answering empty");
        InlineAnswerOptions {
            cache_time: 0,
            is_personal: false,
            button: None,
        }
    } else {
        InlineAnswerOptions {
            cache_time: INLINE_CACHE_SECS,
            is_personal: true,
            button: None,
        }
    };
    sender.answer_inline_query(id, results, opts).await
}

#[cfg(test)]
mod tests {
    use super::{answer_inline_query, cached_inline_results};
    use crate::ctx::test_support::{TestStores, cached_photo, inline_query};
    use crate::link_cache::{CachedMedia, CachedMediaKind};
    use crate::media_sender::test_support::MockSender;

    /// A post already in the link cache is answered from its file ids: no
    /// fetch, and — unlike a URL result — media Telegram could never fetch
    /// itself (a pixiv pximg URL) can be served.
    #[tokio::test]
    async fn a_cached_post_answers_from_its_file_ids() {
        let sender = MockSender::empty();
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
        let sender = MockSender::empty();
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
        let sender = MockSender::empty();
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
        let sender = MockSender::empty();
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

    #[tokio::test]
    async fn inline_fixes_empty_video_title_gif_kind_thumbnails_and_whitespace() {
        use super::Media;
        use teloxide::types::InlineQueryResult;

        // 1. Cached video with empty title falls back to non-empty title
        //    (including legacy pre_escaped rows decoded back to raw text).
        let mut entry = cached_photo();
        entry.pre_escaped = true;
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
        let sender = MockSender::empty();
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
        let sender = MockSender::empty();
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

    #[tokio::test]
    async fn preflight_handles_allowlist_empty_cancellation_and_cache_hit() {
        let sender = MockSender::empty();
        let mut stores = TestStores::new();
        stores.config_mut().allowed_users = vec![5];
        let ctx = stores.ctx(&sender);

        // 1. Unauthorized user gets an empty answer and returns Ok(None).
        let mut unauth = inline_query("https://x.com/u/status/1");
        unauth.from.id = teloxide::types::UserId(999);
        assert_eq!(
            super::preflight_inline_query(&ctx, &unauth).await.unwrap(),
            None
        );
        assert_eq!(sender.inline_answers(), vec![Vec::<String>::new()]);

        // 2. Empty/unsupported query cancels any pending debounce and answers empty.
        let (should_run, gen1) = ctx.inline_debounce.note(5, "https://x.com/u/status/1");
        assert!(should_run);
        assert_eq!(
            super::preflight_inline_query(&ctx, &inline_query("   "))
                .await
                .unwrap(),
            None
        );
        assert!(
            !ctx.inline_debounce
                .claim(5, "https://x.com/u/status/1", gen1),
            "empty query must cancel pending debounce"
        );

        // 3. Cache hit answers immediately and cancels pending debounce.
        stores.link_cache().put("twitter:1", &cached_photo()).await;
        let (_, gen2) = ctx.inline_debounce.note(5, "https://x.com/u/status/1");
        assert_eq!(
            super::preflight_inline_query(&ctx, &inline_query("https://x.com/u/status/1"))
                .await
                .unwrap(),
            None
        );
        assert!(
            !ctx.inline_debounce
                .claim(5, "https://x.com/u/status/1", gen2),
            "cache hit must cancel pending debounce"
        );
        assert_eq!(
            sender.inline_answers().last().unwrap(),
            &vec!["cached_photo:AgAC-file-id".to_string()]
        );

        // 4. Supported cache miss returns Some(key) for debounced fetch.
        assert_eq!(
            super::preflight_inline_query(&ctx, &inline_query("https://x.com/u/status/2"))
                .await
                .unwrap(),
            Some("twitter:2".to_string())
        );
    }

    #[tokio::test]
    async fn inline_rate_limit_blocks_uncached_non_admin_and_helpers_cover_fallbacks() {
        use super::Media;
        use teloxide::types::InlineQueryResult;

        // 1. Throttled non-admin gets empty answer without hitting the network.
        let sender = MockSender::empty();
        let stores = TestStores::new();
        let ctx = stores.ctx(&sender);
        for _ in 0..10 {
            assert!(ctx.rate_limiters.try_acquire_user_fetch(5).is_none());
        }
        let answered = answer_inline_query(&ctx, inline_query("https://x.com/u/status/999"))
            .await
            .unwrap();
        assert!(!answered);
        assert_eq!(sender.inline_answers(), vec![Vec::<String>::new()]);
        assert_eq!(sender.inline_cache_times(), vec![0]);

        // 2. inline_video_title fallback chain and 64-char truncation.
        assert_eq!(
            super::inline_video_title("  My Title  ", "body", "https://u"),
            "My Title"
        );
        assert_eq!(
            super::inline_video_title(" ", "\n  second line  \nthird", "https://u"),
            "second line"
        );
        assert_eq!(
            super::inline_video_title("", "   \n ", "https://x.com/u/status/1"),
            "https://x.com/u/status/1"
        );
        assert_eq!(super::inline_video_title("", "", "  "), "Video");
        let long_title = "a".repeat(80);
        let capped = super::inline_video_title(&long_title, "", "");
        assert_eq!(capped.chars().count(), 64);
        assert!(capped.ends_with('…'));

        // 3. fetched_inline_results skips Local and header-gated media, picks
        //    smaller_url, and rejects non-http(s) thumbnails.
        let dir = std::sync::Arc::new(tempfile::tempdir().unwrap());
        let built = super::fetched_inline_results(
            &[
                Media::Video {
                    source: x_media::media::MediaSource::local(dir.path().join("v.mp4"), dir),
                    thumbnail_url: Some("https://cdn/t.jpg".into()),
                    fallback_url: None,
                },
                Media::Illustration {
                    source: x_media::media::MediaSource::remote("https://i.pximg.net/orig.jpg"),
                    thumbnail_url: None,
                    fallback_url: None,
                },
                Media::Illustration {
                    source: x_media::media::MediaSource::remote("https://pbs.twimg.com/orig.jpg"),
                    thumbnail_url: Some("ftp://bad.example/t.jpg".into()),
                    fallback_url: Some("https://pbs.twimg.com/small.jpg".into()),
                },
            ],
            "Title",
            "cap",
        );
        assert_eq!(built.len(), 1);
        assert!(matches!(
            &built[0],
            InlineQueryResult::Photo(p)
                if p.photo_url.as_str() == "https://pbs.twimg.com/small.jpg"
                    && p.thumbnail_url.as_str() == "https://pbs.twimg.com/orig.jpg"
        ));
    }

    #[tokio::test]
    async fn private_chat_set_format_applies_to_cached_inline_results_and_marks_personal() {
        let sender = MockSender::empty();
        let stores = TestStores::new();
        // User 5 configured a custom Twitter caption format in their private chat (chat_id == 5).
        stores
            .chat_store()
            .update(5, |data| {
                data.message_format
                    .insert("twitter".into(), "[{author}] {content}".into());
            })
            .await
            .unwrap();
        let mut entry = cached_photo();
        entry.author = "Alice".into();
        entry.content = "Hello inline".into();
        stores.link_cache().put("twitter:1", &entry).await;

        let ctx = stores.ctx(&sender);
        let answered = answer_inline_query(&ctx, inline_query("https://x.com/u/status/1"))
            .await
            .unwrap();
        assert!(answered);
        assert_eq!(
            sender.inline_captions(),
            vec![vec!["[Alice] Hello inline".to_string()]]
        );
        let opts = &sender.inline_options()[0];
        assert_eq!(opts.cache_time, 300);
        assert!(opts.is_personal);
        assert!(opts.button.is_none());
    }

    #[test]
    fn text_only_post_builds_article_while_omitted_media_requests_private_cache() {
        use teloxide::types::{InlineQueryResult, InputMessageContent};
        use x_media::site::{Fetched, PostMeta};

        // 1. Genuinely text-only post -> InlineQueryResult::Article.
        let text_post = Fetched::from_meta(
            "twitter",
            "https://x.com/u/status/1".into(),
            "https://x.com/u/status/1\n<a href=\"https://x.com/u\">Alice</a>: Hello\nworld".into(),
            PostMeta {
                author: "Alice".into(),
                author_url: "https://x.com/u".into(),
                title: String::new(),
                content: "Hello\nworld".into(),
                tags: String::new(),
            },
            Vec::new(),
            false,
        );
        let (results, needs_cache) =
            super::build_fetched_inline_results(&text_post, "<b>Rendered</b>", None);
        assert!(!needs_cache);
        assert_eq!(results.len(), 1);
        match &results[0] {
            InlineQueryResult::Article(article) => {
                assert_eq!(article.title, "Alice");
                assert_eq!(article.description.as_deref(), Some("Hello world"));
                match &article.input_message_content {
                    InputMessageContent::Text(t) => assert_eq!(t.message_text, "<b>Rendered</b>"),
                    other => panic!("expected Text content, got {other:?}"),
                }
            }
            other => panic!("expected Article, got {other:?}"),
        }

        // 2. Video post whose HLS/WebM was stripped during fetch_inline -> needs private cache.
        let mut omitted_video = Fetched::from_meta(
            "bsky",
            "https://bsky.app/profile/u/post/1".into(),
            "https://bsky.app/profile/u/post/1\nAlice: clip".into(),
            PostMeta {
                author: "Alice".into(),
                content: "clip".into(),
                ..PostMeta::default()
            },
            Vec::new(),
            false,
        );
        omitted_video.inline_media_omitted = true;
        let (results, needs_cache) =
            super::build_fetched_inline_results(&omitted_video, "clip caption", None);
        assert!(results.is_empty());
        assert!(needs_cache);
    }

    #[tokio::test]
    async fn degraded_unservable_cached_post_offers_localized_pm_cache_button() {
        use crate::i18n::Locale;
        use teloxide::types::InlineQueryResultsButtonKind;

        let sender = MockSender::empty();
        let stores = TestStores::new();
        stores
            .chat_store()
            .update(5, |data| {
                data.language = Some(Locale::ZhCn);
            })
            .await
            .unwrap();
        let mut entry = cached_photo();
        entry.media = vec![CachedMedia::new(
            CachedMediaKind::Photo,
            "",
            "https://i.pximg.net/img-original/img/1.jpg",
        )];
        stores.link_cache().put("twitter:1", &entry).await;

        let ctx = stores.ctx(&sender);
        let answered = answer_inline_query(&ctx, inline_query("https://x.com/u/status/1"))
            .await
            .unwrap();
        assert!(!answered);
        let opts = &sender.inline_options()[0];
        assert_eq!(opts.cache_time, 0);
        assert!(opts.is_personal);
        let button = opts.button.as_ref().expect("expected PM cache button");
        assert!(button.text.contains("私聊"), "{}", button.text);
        match &button.kind {
            InlineQueryResultsButtonKind::StartParameter(param) => {
                assert!(param.starts_with("cache_"), "{param}");
                let pending = ctx
                    .inline_cache_tokens
                    .consume(5, param)
                    .expect("token must be stored for user 5");
                assert_eq!(pending.cache_key, "twitter:1");
                assert_eq!(pending.url, "https://x.com/u/status/1");
            }
            other => panic!("expected StartParameter, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn inline_query_supports_page_selection_on_cached_multi_media_post() {
        let sender = MockSender::empty();
        let stores = TestStores::new();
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

        let ctx = stores.ctx(&sender);
        let answered = answer_inline_query(&ctx, inline_query("https://x.com/u/status/1 #p2,4-5"))
            .await
            .unwrap();
        assert!(answered);
        assert_eq!(
            sender.inline_answers(),
            vec![vec![
                "cached_photo:AgAC-p1",
                "cached_photo:AgAC-p3",
                "cached_photo:AgAC-p4"
            ]]
        );
    }
}
