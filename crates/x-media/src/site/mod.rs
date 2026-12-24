//! Site fetching dispatcher and unified result types.
//!
//! Dispatch order: twitter → bsky → misskey → pixiv → bilibili. Each site
//! module exports a `PATTERN`, `enabled()` and `fetch_from_url()`; a future
//! site plugs in by adding one guarded entry in `SITES`.

use std::future::Future;
use std::pin::Pin;
use std::sync::LazyLock;
use std::time::Duration;

use regex::Regex;

pub mod bilibili;
pub mod booru;
pub mod bsky;
mod caption;
mod download;
mod error;
mod ffmpeg;
pub mod misskey;
pub mod pixiv;
mod token_cache;
pub mod twitter;

pub use caption::{
    CaptionFields, FORMAT_PLACEHOLDERS, MAX_CAPTION_CHARS, caption, caption_from_fields,
    compose_text, format_hashtags, sanitize_hashtag, truncate_caption, truncate_html,
};
pub(crate) use download::{
    CLIENT, DOWNLOAD_TOTAL_TIMEOUT, download_to_temp_file, map_media_download_error,
};
pub use download::{
    StreamedDownload, download_media_limited, download_media_to_file,
    download_media_to_file_with_timeout,
};
pub use error::{FetchError, MAX_RETRY_AFTER_SECS, status_error};
pub use ffmpeg::ffmpeg_available;
pub(crate) use ffmpeg::{
    EVEN_DIMENSIONS_VF, MAX_TELEGRAM_VIDEO_BYTES, bitrate_args, cleanup_tempdir, create_tempdir,
    encode_h264_mp4, escape_concat_path, ffmpeg_missing, run_ffmpeg, target_video_bitrate_kbps,
    transcode_videos_in_place, transcode_webm_to_mp4,
};
pub(crate) use token_cache::ExpiringToken;

/// Owned raw (unescaped) metadata for a fetched post. Passed into
/// [`Fetched::from_meta`] by site adapters so every adapter shares one
/// normalization contract.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PostMeta {
    pub author: String,
    pub author_url: String,
    pub title: String,
    pub content: String,
    pub tags: String,
}

/// The result of fetching a post: canonical URL, HTML caption, raw metadata
/// (`title`, `content`, `author`, `author_url`, `tags`), media list and
/// spoiler flag. Produced by [`fetch`].
#[derive(Debug)]
pub struct Fetched {
    /// Canonical URL: `x.com/{author}/status/{id}` |
    /// `https://www.pixiv.net/artworks/{id}` |
    /// `https://bsky.app/profile/{handle}/post/{rkey}` |
    /// `https://www.bilibili.com/opus/{id}`
    pub source_url: String,
    /// The exact HTML produced by the site's caption().
    pub caption: String,
    /// The post's own raw title, where the platform has one: a pixiv artwork's
    /// title, the headline of a bilibili opus post or the title of the video
    /// an AV dynamic attaches. Empty on platforms whose posts are text only
    /// (x/twitter, bsky, misskey) and on bilibili posts without a headline.
    pub title: String,
    /// The post's raw body text, as the platform exposes it: a tweet, a bsky or
    /// misskey post, a bilibili dynamic's text, a pixiv artwork's description
    /// (HTML flattened). Empty when the post has no text at all.
    pub content: String,
    /// Raw author display name.
    pub author: String,
    /// Canonical author profile URL.
    pub author_url: String,
    /// Raw space-separated tags (e.g. `#tag1 #tag2` on pixiv, topic on bilibili).
    pub tags: String,
    pub media: Vec<crate::media::Media>,
    /// Spoiler flag for all media of this post.
    pub sensitive: bool,
    /// Site id (`"twitter"` / `"bsky"` / `"misskey"` / `"pixiv"` / `"bilibili"`):
    /// the single source of truth for site identity — caption-format lookup,
    /// cache-key prefix and the SetFormat whitelist all derive from it.
    pub site_id: &'static str,
    /// Additional normalized cache keys (for example, a Bluesky post's
    /// `bsky:<did>/<rkey>` alongside its canonical `bsky:<handle>/<rkey>`).
    pub alias_cache_keys: Vec<String>,
    /// True when an inline cache-miss fetch stripped media that cannot be
    /// served by remote URL (e.g. Bluesky HLS playlists or Misskey/Booru WebM
    /// videos), distinguishing a media post with no inline-servable items from
    /// a genuinely text-only post.
    pub inline_media_omitted: bool,
}

impl Fetched {
    /// Builds a [`Fetched`] from its site id, canonical URL, built-in HTML
    /// caption, raw [`PostMeta`], media list, and spoiler flag.
    pub fn from_meta(
        site_id: &'static str,
        source_url: String,
        caption: String,
        meta: PostMeta,
        media: Vec<crate::media::Media>,
        sensitive: bool,
    ) -> Self {
        Self {
            source_url,
            caption,
            title: meta.title,
            content: meta.content,
            author: meta.author,
            author_url: meta.author_url,
            tags: meta.tags,
            media,
            sensitive,
            site_id,
            alias_cache_keys: Vec::new(),
            inline_media_omitted: false,
        }
    }

    pub fn with_alias_keys(mut self, alias_cache_keys: Vec<String>) -> Self {
        self.alias_cache_keys = alias_cache_keys;
        self
    }

    /// Borrowed view of this post's raw (unescaped) caption fields.
    pub fn fields(&self) -> CaptionFields<'_> {
        CaptionFields {
            author: &self.author,
            author_url: &self.author_url,
            title: &self.title,
            content: &self.content,
            tags: &self.tags,
        }
    }

    /// Renders a user-supplied caption format. Both the format string and raw
    /// placeholder values are HTML-escaped once in [`caption_from_fields`] so
    /// users can structure text without injecting HTML. An empty format falls
    /// back to the built-in caption. Truncated to [`MAX_CAPTION_CHARS`].
    pub fn caption_with(&self, format: &str) -> String {
        caption_from_fields(format, &self.caption, &self.source_url, self.fields())
    }

    /// Distinct temp dirs keeping this post's locally produced media (ugoira
    /// MP4, bsky remux MP4, misskey WebM transcode) alive. Deduplicated by
    /// `Arc::ptr_eq` because multiple local media items in one post share one
    /// output directory. The bot retains these handles while queued retries may
    /// still read the local files after `Fetched` is dropped.
    pub fn keep_alive_dirs(&self) -> Vec<std::sync::Arc<tempfile::TempDir>> {
        let mut dirs: Vec<std::sync::Arc<tempfile::TempDir>> = Vec::new();
        for item in &self.media {
            if let Some(dir) = item.source().keep_alive()
                && !dirs
                    .iter()
                    .any(|existing| std::sync::Arc::ptr_eq(existing, &dir))
            {
                dirs.push(dir);
            }
        }
        dirs
    }

    /// Additional normalized cache keys pointing to the same post (e.g.
    /// `bsky:did:plc:…/<rkey>` alongside the canonical handle key).
    pub fn alias_cache_keys(&self) -> &[String] {
        &self.alias_cache_keys
    }
}

/// Maximum decoded JSON response accepted from a site API. Metadata is
/// expected to be much smaller; this keeps a compromised or malformed API
/// from growing an unbounded `String` before serde gets a chance to reject it.
pub(crate) const MAX_SITE_JSON_BYTES: usize = 8 * 1024 * 1024;

/// Reads a successful site response as a bounded UTF-8 JSON value.
pub(crate) async fn response_json<T: serde::de::DeserializeOwned>(
    response: reqwest::Response,
    site: &'static str,
) -> Result<T, FetchError> {
    let body = crate::site::download::send_json_response(response, site).await?;
    serde_json::from_slice(&body).map_err(|e| FetchError::Site {
        site,
        error: Box::new(e),
    })
}

/// Same bounded response reader for endpoints that need a text body before
/// classification or parsing.
pub(crate) async fn response_text(
    response: reqwest::Response,
    site: &'static str,
) -> Result<String, FetchError> {
    let body = crate::site::download::send_json_response(response, site).await?;
    String::from_utf8(body.to_vec()).map_err(|e| FetchError::Site {
        site,
        error: Box::new(e),
    })
}

/// Stable per-post cache key derived from any supported URL, so variant
/// domains (x.com / twitter.com / fxtwitter.com, mobile, `/photo/N`
/// suffixes) map to the same post. Delegates to each registered site's
/// `cache_key` (in registry order).
pub fn cache_key(url: &str) -> Option<String> {
    SITES.iter().find_map(|site| site.cache_key(url))
}

/// Site adapter: one impl per supported site (twitter / bsky / misskey /
/// pixiv / bilibili), registered in `SITES`. All site-specific knowledge — URL pattern,
/// cache-key format, fetch, retry policy, media-host headers, startup
/// validation — lives in the site module; the central dispatcher only
/// iterates the registry.
///
/// Async methods return a boxed future (see `SiteFuture`): `async fn` /
/// RPITIT in traits are not dyn-compatible (verified on rustc 1.95), and
/// `+ Send` is required since URL/queue workers spawn these futures. The
/// site structs are stateless unit structs, so the boxed futures never
/// borrow from `self` beyond the call's scope.
pub trait Site: Send + Sync {
    /// Stable site id (`"twitter"` / `"bsky"` / `"misskey"` / `"pixiv"` /
    /// `"bilibili"`): caption-format lookup, cache-key prefixes and the
    /// SetFormat whitelist derive from it.
    fn id(&self) -> &'static str;
    /// URL pattern; the dispatcher's first match wins (dispatch order).
    fn pattern(&self) -> &'static Regex;
    /// Whether the site is usable (env token present, not disabled).
    fn enabled(&self) -> bool {
        true
    }
    /// Short status label shown in admin `/status` (e.g. `"on"`, `"on+auth"`,
    /// `"unconfigured"`, `"disabled"`).
    fn status_label(&self) -> String {
        if self.enabled() {
            "on".to_string()
        } else {
            "off".to_string()
        }
    }
    /// Normalized cache key for a URL of this site (`None` when the URL does
    /// not match this site).
    fn cache_key(&self, url: &str) -> Option<String>;
    /// Fetches and normalizes a post.
    fn fetch_from_url<'a>(&'a self, url: &'a str) -> SiteFuture<'a, Fetched>;
    /// Retry policy for fetch errors: transient classes only (a 429's
    /// named `Retry-After` included — it is a bad moment, just a louder one).
    fn is_retryable(&self, err: &FetchError) -> bool {
        matches!(
            err,
            FetchError::Http(_)
                | FetchError::Transient(_)
                | FetchError::RiskControl { .. }
                | FetchError::RateLimited { .. }
        )
    }
    /// Extra headers for downloading this site's media (hotlink protection,
    /// e.g. pixiv's Referer for pximg.net). Matched on the media URL, not
    /// the site pattern.
    fn media_headers(&self, _url: &str) -> Option<Vec<(&'static str, String)>> {
        None
    }
    /// Allowed CDN domain suffixes for downloading this site's media (exact
    /// host or subdomain match). Keeps downloads inside known site CDNs
    /// without hardcoding site knowledge in `download.rs`.
    fn media_host_suffixes(&self) -> &'static [&'static str];
    /// Whether an inline cache-miss query can fetch URLs Telegram can serve
    /// directly without site headers or local transcoding.
    fn supports_inline_fetch(&self) -> bool {
        true
    }
    /// Inline-specific fetch path on cache miss (single attempt, skipping
    /// local-only transcodes such as HLS remuxes that inline results cannot
    /// serve).
    fn fetch_inline_from_url<'a>(&'a self, url: &'a str) -> SiteFuture<'a, Fetched> {
        self.fetch_from_url(url)
    }
    /// Startup validation (token check etc.); failures are surfaced by
    /// [`validate_all`]. The default is a no-op.
    fn validate(&self) -> SiteFuture<'static, (), String> {
        Box::pin(async { Ok(()) })
    }
}

/// A boxed, `Send` future produced by a [`Site`] async method. Boxed so the
/// trait stays dyn-compatible; `Send` because URL/queue workers `tokio::spawn`
/// these futures.
type SiteFuture<'a, T, E = FetchError> = Pin<Box<dyn Future<Output = Result<T, E>> + Send + 'a>>;

/// The one registry of supported sites, in dispatch order (twitter → bsky →
/// misskey → pixiv → bilibili). Adding a site = new module + one
/// `Box::new(...)` entry here; the bot crate never lists sites itself.
pub(crate) static SITES: LazyLock<Vec<Box<dyn Site>>> = LazyLock::new(|| {
    vec![
        Box::new(twitter::TwitterSite),
        Box::new(bsky::BskySite),
        Box::new(misskey::MisskeySite),
        Box::new(pixiv::PixivSite),
        Box::new(bilibili::BilibiliSite),
        Box::new(booru::danbooru::DanbooruSite),
        Box::new(booru::gelbooru::GelbooruSite),
        Box::new(booru::moebooru::YandereSite),
        Box::new(booru::moebooru::KonachanSite),
    ]
});

/// The first site that claims `url` (via [`Site::cache_key`]), in dispatch
/// order — enabled or not. Using `cache_key` keeps dispatch in lockstep with
/// URL extraction and supports query-parameter sites (such as Gelbooru) whose
/// parameters can arrive in any order.
fn matching_site(url: &str) -> Option<&'static dyn Site> {
    SITES
        .iter()
        .find(|site| site.cache_key(url).is_some())
        .map(|site| site.as_ref())
}

/// Every supported site id, in dispatch order. The bot's SetFormat whitelist
/// derives from this list.
pub fn site_ids() -> Vec<&'static str> {
    SITES.iter().map(|site| site.id()).collect()
}

/// `(site_id, status_label)` for every registered site in dispatch order.
pub fn site_status_labels() -> Vec<(&'static str, String)> {
    SITES
        .iter()
        .map(|site| (site.id(), site.status_label()))
        .collect()
}

pub fn twitter_auth_enabled() -> bool {
    twitter::auth_enabled()
}

pub fn bilibili_cookie_configured() -> bool {
    bilibili::cookie_configured()
}

pub async fn recheck_pixiv() -> Result<(), String> {
    pixiv::recheck().await.map_err(|e| e.to_string())
}

/// Runs every enabled site's startup validation and returns the failures
/// (site id + message). The caller logs / notifies; failing sites disable
/// themselves (pixiv disables on a bad token).
pub async fn validate_all() -> Vec<(&'static str, String)> {
    let mut failures = Vec::new();
    for site in SITES.iter() {
        if !site.enabled() {
            continue;
        }
        if let Err(e) = site.validate().await {
            failures.push((site.id(), e));
        }
    }
    failures
}

/// Fetches a post from its URL. Returns `Ok(None)` when no site pattern
/// matches (unsupported links are silently ignored by the bot) and
/// [`FetchError::Disabled`] when the URL belongs to a registered site that is
/// switched off right now — the two are different answers for the user.
///
/// Transient failures are retried: 3 total attempts with 1s then 2s delays.
/// What counts as transient is the matched site's own policy (`is_retryable`
/// — e.g. pixiv retries only network errors and 429/5xx). Permanent classes
/// (not-found, blocked, sensitive, parse failures, pixiv 4xx/auth errors)
/// are returned immediately; retrying them only wastes attempts against the
/// source site.
pub async fn fetch(url: &str) -> Result<Option<Fetched>, FetchError> {
    fetch_with_attempts(url, MAX_FETCH_ATTEMPTS, false).await
}

/// [`fetch`] without the retry backoff (one attempt). For callers with a
/// short deadline: an inline query's answer window is measured in seconds, so
/// the 1s + 2s retry sleeps would outlast the query the answer belongs to.
pub async fn fetch_once(url: &str) -> Result<Option<Fetched>, FetchError> {
    fetch_with_attempts(url, 1, false).await
}

/// Whether `url` belongs to a registered site that is currently enabled.
pub fn is_enabled(url: &str) -> bool {
    matching_site(url).is_some_and(|site| site.enabled())
}

/// Whether `url` belongs to a site whose uncached posts can yield inline-servable
/// URLs without site headers or local transcoding.
pub fn supports_inline_fetch(url: &str) -> bool {
    matching_site(url).is_some_and(|site| site.supports_inline_fetch())
}

/// Cache-miss inline fetch: single attempt, skips sites with no inline-servable
/// URLs (such as Pixiv) and uses each site's inline hook (e.g. skipping HLS
/// remuxes).
pub async fn fetch_inline(url: &str) -> Result<Option<Fetched>, FetchError> {
    fetch_with_attempts(url, 1, true).await
}

/// Total attempts of the retried [`fetch`] (3: the initial try plus two).
const MAX_FETCH_ATTEMPTS: u32 = 3;

/// How many fetches may run at once, process-wide. The URL workers already
/// bound their own path (8 workers on a bounded channel), but inline queries,
/// `/debug` and `/test` reach [`fetch`]/[`fetch_once`] straight from handler
/// and debounce tasks with no limit at all — and the heavy part runs *inside*
/// the fetch: a ugoira encode is a 512 MiB download plus ffmpeg, a bsky video
/// an HLS remux, so N users meant N encodes. Every entry waits on this one
/// gate instead; the count matches `URL_WORKERS` so the bot's own pipeline
/// keeps its full width. Each attempt acquires a permit and drops it before
/// any retry backoff sleep (which can be up to [`MAX_RETRY_AFTER_SECS`] on a
/// 429), so a rate-limited site cannot starve other sites while sleeping.
static FETCH_SLOTS: LazyLock<tokio::sync::Semaphore> =
    LazyLock::new(|| tokio::sync::Semaphore::new(8));

/// Executes `attempt_fn` up to `attempts` times under `gate`, releasing the
/// semaphore permit before sleeping on retry backoff so a rate-limited or
/// retrying site cannot hold a slot idle and starve unrelated sites.
async fn run_with_retry_gate<T, F, Fut>(
    gate: &tokio::sync::Semaphore,
    attempts: u32,
    is_retryable: impl Fn(&FetchError) -> bool,
    wait_for: impl Fn(u32, &FetchError) -> Duration,
    on_retry: impl Fn(u32, Duration, &FetchError),
    mut attempt_fn: F,
) -> Result<T, FetchError>
where
    F: FnMut(u32) -> Fut,
    Fut: Future<Output = Result<T, FetchError>>,
{
    let total_attempts = attempts.max(1);
    for attempt in 0..total_attempts {
        let result = {
            let _permit = gate.acquire().await.expect("fetch gate closed");
            attempt_fn(attempt).await
        };
        match result {
            Ok(value) => return Ok(value),
            Err(err) => {
                if is_retryable(&err) && attempt + 1 < total_attempts {
                    let wait = wait_for(attempt, &err);
                    on_retry(attempt, wait, &err);
                    tokio::time::sleep(wait).await;
                } else {
                    return Err(err);
                }
            }
        }
    }
    unreachable!("retry loop always returns")
}

async fn fetch_with_attempts(
    url: &str,
    attempts: u32,
    inline: bool,
) -> Result<Option<Fetched>, FetchError> {
    // Wall time of the whole fetch, retry backoff included: the ugoira encode
    // and the HLS remux live inside it, so this is where a slow fetch shows.
    let started = std::time::Instant::now();
    let Some(site) = matching_site(url) else {
        return Ok(None); // unsupported link: silently ignored
    };
    // A registered-but-disabled site (pixiv without a token, gelbooru without
    // API credentials) is checked before the inline capability skip so callers
    // never prompt the user to cache a link whose site is switched off.
    if !site.enabled() {
        return Err(FetchError::Disabled { site: site.id() });
    }
    if inline && !site.supports_inline_fetch() {
        return Ok(None);
    }
    let total_attempts = attempts.max(1);
    let fetch = async {
        // One hard ceiling for the whole fetch, permit waits and backoff naps
        // included (the timeout below): the idle timeouts restart on every
        // chunk, so a drip-feeding URL could otherwise pin one fetch slot
        // effectively forever. Generous for a genuinely large ugoira zip on a
        // slow link — minutes, not hours — and the deadline the audit's low
        // finding asked for.
        let fetched = run_with_retry_gate(
            &FETCH_SLOTS,
            total_attempts,
            |err| site.is_retryable(err),
            |attempt, err| retry_wait(attempt, rand::random::<u64>(), err),
            |attempt, wait, err| {
                log::debug!(
                    "fetch attempt {}/{} failed for [key={}] (retrying in {:.1}s): {err}",
                    attempt + 1,
                    total_attempts,
                    cache_key(url).unwrap_or_else(|| "?".into()),
                    wait.as_secs_f64()
                );
            },
            move |_| async move {
                if inline {
                    site.fetch_inline_from_url(url).await
                } else {
                    site.fetch_from_url(url).await
                }
            },
        )
        .await?;
        // Per-request detail: debug only, keyed by the post id.
        log::debug!(
            "fetched [key={}]: site {} returned {} media in {}ms",
            cache_key(url).unwrap_or_else(|| "?".into()),
            fetched.site_id,
            fetched.media.len(),
            started.elapsed().as_millis()
        );
        Ok(Some(fetched))
    };
    match tokio::time::timeout(Duration::from_secs(900), fetch).await {
        Ok(result) => result,
        Err(_) => Err(FetchError::Transient(format!(
            "fetch exceeded its 900s total budget [key={}]",
            cache_key(url).unwrap_or_else(|| "?".into())
        ))),
    }
}

/// How long to sleep before retrying `attempt` (0-based) after `err`: the
/// doubling base plus a random slice of it (roll in [0, base) → [base, 2×base))
/// so workers that failed together do not recover together, floored at the
/// delay a 429's `Retry-After` named — already capped by the classifier at
/// [`MAX_RETRY_AFTER_SECS`], so an untrusted server cannot park a slot.
pub(crate) fn retry_wait(attempt: u32, roll: u64, err: &FetchError) -> Duration {
    let base = 1u64 << attempt.min(16);
    let mut secs = base + roll % base;
    if let FetchError::RateLimited {
        retry_after_secs, ..
    } = err
    {
        secs = secs.max(*retry_after_secs);
    }
    Duration::from_secs(secs)
}

/// Whether fetching `url` requires site-specific headers (pixiv's `Referer`
/// for `pximg.net` hotlink protection, see [`Site::media_headers`]). Telegram's
/// own fetch of a media URL sends none of them, so a URL that needs them fails
/// there — callers that hand a URL to Telegram (inline query results) must
/// skip such media instead of shipping a broken item.
pub fn needs_media_headers(url: &str) -> bool {
    SITES.iter().any(|site| site.media_headers(url).is_some())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Locally produced media (ugoira MP4, bsky remux MP4) lives in a temp dir
    /// whose lifetime is refcounted: one fetch result can serve several sends
    /// (the bot shares one in-flight fetch between concurrent duplicates), and
    /// the files must outlive all of them — but no longer than the last one.
    #[test]
    fn a_keep_alive_clone_outlives_the_fetched() {
        let dir = std::sync::Arc::new(tempfile::tempdir().unwrap());
        let file = dir.path().join("media.mp4");
        std::fs::write(&file, b"mp4").unwrap();
        let fetched = Fetched::from_meta(
            "twitter",
            "https://x.com/u/status/1".into(),
            String::new(),
            PostMeta::default(),
            vec![
                crate::media::Media::Video {
                    source: crate::media::MediaSource::local(
                        file.clone(),
                        std::sync::Arc::clone(&dir),
                    ),
                    thumbnail_url: None,
                    fallback_url: None,
                },
                crate::media::Media::Video {
                    source: crate::media::MediaSource::local(
                        file.clone(),
                        std::sync::Arc::clone(&dir),
                    ),
                    thumbnail_url: None,
                    fallback_url: None,
                },
            ],
            false,
        );
        drop(dir);

        let dirs = fetched.keep_alive_dirs();
        assert_eq!(dirs.len(), 1, "shared temp dir must be deduplicated");
        let shared = dirs.into_iter().next().unwrap();
        drop(fetched);
        assert!(file.exists(), "the file must survive the fetched post");

        let second = shared.clone();
        drop(shared);
        assert!(file.exists(), "another holder keeps it alive");
        drop(second);
        assert!(!file.exists(), "the last holder releases the directory");
    }

    #[test]
    fn cache_key_normalizes_domain_variants() {
        assert_eq!(
            cache_key("https://x.com/user/status/1234567890/photo/1"),
            Some("twitter:1234567890".into())
        );
        assert_eq!(
            cache_key("https://mobile.twitter.com/user/status/1234567890"),
            Some("twitter:1234567890".into())
        );
        assert_eq!(
            cache_key("https://fxtwitter.com/user/status/1234567890"),
            Some("twitter:1234567890".into())
        );
        assert_eq!(
            cache_key("https://www.pixiv.net/artworks/123456"),
            Some("pixiv:123456".into())
        );
        assert_eq!(
            cache_key("https://bsky.app/profile/handle.example/post/3lorem"),
            Some("bsky:handle.example/3lorem".into())
        );
        assert_eq!(
            cache_key("https://t.bilibili.com/1245284537985925159"),
            Some("bilibili:1245284537985925159".into())
        );
        assert_eq!(
            cache_key("https://safebooru.donmai.us/posts/7654321?q=1girl"),
            Some("danbooru:7654321".into())
        );
        assert_eq!(
            cache_key("https://gelbooru.com/index.php?s=view&id=9876543&page=post"),
            Some("gelbooru:9876543".into())
        );
        assert_eq!(
            cache_key("https://yande.re/post/show/123456/some-tag"),
            Some("yandere:123456".into())
        );
        assert_eq!(
            cache_key("https://konachan.net/post/show/345678"),
            Some("konachan:345678".into())
        );
        assert_eq!(cache_key("https://example.com/not-a-post"), None);
    }

    #[test]
    fn registry_lists_all_sites_in_dispatch_order() {
        assert_eq!(
            site_ids(),
            vec![
                "twitter", "bsky", "misskey", "pixiv", "bilibili", "danbooru", "gelbooru",
                "yandere", "konachan"
            ]
        );
        assert!(matching_site("https://x.com/u/status/1").is_some());
        assert!(matching_site("https://misskey.io/notes/abc").is_some());
        assert!(matching_site("https://t.bilibili.com/1245284537985925159").is_some());
        assert!(matching_site("https://danbooru.donmai.us/posts/1").is_some());
        assert!(matching_site("https://gelbooru.com/index.php?page=post&s=view&id=1").is_some());
        assert!(
            matching_site("https://gelbooru.com/index.php?page=post&s=list&tags=1girl").is_none()
        );
        assert!(matching_site("https://yande.re/post/show/1").is_some());
        assert!(matching_site("https://konachan.net/post/show/1").is_some());
        assert!(matching_site("https://example.com/x").is_none());
        assert_eq!(
            cache_key("https://www.pixiv.net/artworks/1"),
            Some("pixiv:1".into())
        );
    }

    #[tokio::test]
    async fn unsupported_urls_return_none() {
        for url in ["https://example.com/some/article", "not a url at all"] {
            let result = fetch(url).await;
            assert!(matches!(result, Ok(None)), "{url}: got {result:?}");
        }
    }

    #[test]
    fn media_headers_are_reported_only_where_telegram_would_fail() {
        assert!(needs_media_headers(
            "https://i.pximg.net/img-original/img/2024/01/01/00/00/00/1_p0.jpg"
        ));
        for url in [
            "https://pbs.twimg.com/media/1.jpg",
            "https://cdn.bsky.app/img/1.jpg",
            "https://media.misskeyusercontent.jp/io/1.webp",
            "https://i0.hdslb.com/bfs/1.jpg",
            "https://cdn.donmai.us/original/ab/cd/1.png",
            "https://img3.gelbooru.com/images/ab/cd/1.png",
            "https://files.yande.re/image/ab/1.png",
            "https://konachan.com/image/ab/1.png",
        ] {
            assert!(!needs_media_headers(url), "{url}");
        }
    }

    #[test]
    fn retry_wait_jitters_and_respects_a_named_delay() {
        assert_eq!(
            retry_wait(0, 0, &FetchError::Transient("x".into())),
            Duration::from_secs(1)
        );
        assert_eq!(
            retry_wait(2, 3, &FetchError::Transient("x".into())),
            Duration::from_secs(7)
        );
        assert_eq!(
            retry_wait(
                0,
                0,
                &FetchError::RateLimited {
                    site: "x",
                    retry_after_secs: 60
                }
            ),
            Duration::from_secs(60)
        );
        // Large attempt indices clamp the bit shift instead of overflowing.
        assert_eq!(
            retry_wait(100, 0, &FetchError::Transient("x".into())),
            Duration::from_secs(1 << 16)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn run_with_retry_gate_stops_on_permanent_error_and_exhaustion() {
        let gate = tokio::sync::Semaphore::new(1);

        // Permanent error exits on first attempt without sleeping or retrying.
        let mut perm_calls = 0u32;
        let err = run_with_retry_gate(
            &gate,
            3,
            |e| matches!(e, FetchError::Transient(_)),
            |_, _| Duration::from_secs(10),
            |_, _, _| panic!("permanent error must not trigger on_retry"),
            |_| {
                perm_calls += 1;
                async { Err::<(), _>(FetchError::NotFound) }
            },
        )
        .await
        .unwrap_err();
        assert!(matches!(err, FetchError::NotFound));
        assert_eq!(perm_calls, 1);

        // Retryable errors exhaust all attempts and return the final error.
        let mut transient_calls = 0u32;
        let retries_logged = std::sync::atomic::AtomicU32::new(0);
        let err = run_with_retry_gate(
            &gate,
            3,
            |e| matches!(e, FetchError::Transient(_)),
            |_, _| Duration::from_secs(1),
            |_, _, _| {
                retries_logged.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            },
            |attempt| {
                transient_calls += 1;
                async move { Err::<(), _>(FetchError::Transient(format!("attempt {attempt}"))) }
            },
        )
        .await
        .unwrap_err();
        assert!(matches!(err, FetchError::Transient(msg) if msg == "attempt 2"));
        assert_eq!(transient_calls, 3);
        assert_eq!(retries_logged.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn disabled_site_is_reported_not_ignored() {
        if std::env::var("PIXIV_REFRESH_TOKEN")
            .ok()
            .filter(|s| !s.is_empty())
            .is_some()
        {
            eprintln!("skipping: PIXIV_REFRESH_TOKEN is set");
            return;
        }
        let result = fetch("https://www.pixiv.net/artworks/1").await;
        assert!(
            matches!(result, Err(FetchError::Disabled { site: "pixiv" })),
            "got {result:?}"
        );
        assert_eq!(
            cache_key("https://www.pixiv.net/artworks/1"),
            Some("pixiv:1".into())
        );
    }

    #[tokio::test]
    async fn inline_fetch_skips_pixiv_without_network() {
        assert!(!supports_inline_fetch("https://www.pixiv.net/artworks/1"));
        assert!(supports_inline_fetch("https://x.com/u/status/1"));
        assert!(supports_inline_fetch("https://bsky.app/profile/u/post/1"));
        assert!(supports_inline_fetch("https://misskey.io/notes/abc"));
        assert!(supports_inline_fetch("https://t.bilibili.com/123"));
        assert!(supports_inline_fetch("https://danbooru.donmai.us/posts/1"));
        assert!(supports_inline_fetch(
            "https://gelbooru.com/index.php?page=post&s=view&id=1"
        ));
        assert!(supports_inline_fetch("https://yande.re/post/show/1"));
        assert!(supports_inline_fetch("https://konachan.com/post/show/1"));
        let pixiv_inline = fetch_inline("https://www.pixiv.net/artworks/1").await;
        if is_enabled("https://www.pixiv.net/artworks/1") {
            assert!(matches!(pixiv_inline, Ok(None)), "got {pixiv_inline:?}");
        } else {
            assert!(
                matches!(pixiv_inline, Err(FetchError::Disabled { site: "pixiv" })),
                "got {pixiv_inline:?}"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn retry_backoff_releases_fetch_slot_for_other_sites() {
        use std::sync::Arc;

        let gate = Arc::new(tokio::sync::Semaphore::new(1));
        let sleeping = Arc::new(tokio::sync::Notify::new());

        let retrying = {
            let gate = Arc::clone(&gate);
            let sleeping = Arc::clone(&sleeping);
            tokio::spawn(async move {
                run_with_retry_gate(
                    &gate,
                    2,
                    |err| matches!(err, FetchError::RateLimited { .. }),
                    |_, _| Duration::from_secs(10),
                    |_, _, _| {
                        sleeping.notify_one();
                    },
                    |attempt| async move {
                        if attempt == 0 {
                            Err(FetchError::RateLimited {
                                site: "x",
                                retry_after_secs: 60,
                            })
                        } else {
                            Ok("retried")
                        }
                    },
                )
                .await
            })
        };

        sleeping.notified().await;

        // While the rate-limited fetch is sleeping on its 10s backoff,
        // another fetch must acquire the sole permit immediately instead of
        // starving until the sleep ends.
        let other = tokio::time::timeout(
            Duration::from_millis(50),
            run_with_retry_gate(
                &gate,
                1,
                |_| false,
                |_, _| Duration::ZERO,
                |_, _, _| {},
                |_| async { Ok::<_, FetchError>("other") },
            ),
        )
        .await
        .expect("permit must be released during retry backoff sleep")
        .unwrap();
        assert_eq!(other, "other");

        assert_eq!(retrying.await.unwrap().unwrap(), "retried");
    }
}
