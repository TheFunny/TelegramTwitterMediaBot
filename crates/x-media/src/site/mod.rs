//! Site fetching dispatcher and unified result types.
//!
//! Dispatch order: twitter → bsky → misskey → pixiv → bilibili. Each site
//! module exports a `PATTERN`, `enabled()` and `fetch_from_url()`; a future
//! site plugs in by adding one guarded entry in `SITES`.

use std::future::Future;
use std::pin::Pin;
use std::sync::LazyLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use regex::Regex;
use thiserror::Error;

pub mod bilibili;
pub mod bsky;
mod download;
pub mod misskey;
pub mod pixiv;
pub mod twitter;

pub use pixiv::PixivError;

pub(crate) use download::{CLIENT, DOWNLOAD_TOTAL_TIMEOUT};
pub use download::{download_media_limited, download_media_to_file};

/// The result of fetching a post: canonical URL, HTML caption, the post's
/// title and body, media list and spoiler flag. Produced by [`fetch`].
#[derive(Debug)]
pub struct Fetched {
    /// Canonical URL: `x.com/{author}/status/{id}` |
    /// `https://www.pixiv.net/artworks/{id}` |
    /// `https://bsky.app/profile/{handle}/post/{rkey}` |
    /// `https://www.bilibili.com/opus/{id}`
    pub source_url: String,
    /// The exact HTML produced by the site's caption().
    pub caption: String,
    /// The post's own title, where the platform has one: a pixiv artwork's
    /// title, the headline of a bilibili opus post or the title of the video
    /// an AV dynamic attaches. Empty on the platforms whose posts are text
    /// only (x/twitter, bsky, misskey) and on bilibili posts without a
    /// headline.
    pub title: String,
    /// The post's body text, as the platform exposes it: a tweet, a bsky or
    /// misskey post, a bilibili dynamic's text, a pixiv artwork's description
    /// (HTML flattened). Empty when the post has no text at all.
    pub content: String,
    pub media: Vec<crate::media::Media>,
    /// Spoiler flag for all media of this post.
    pub sensitive: bool,
    /// Site id (`"twitter"` / `"bsky"` / `"pixiv"` / `"bilibili"`): the single source of
    /// truth for site identity — caption-format lookup, cache-key prefix and
    /// the SetFormat whitelist all derive from it. Set by the producing site.
    pub site_id: &'static str,
    /// Raw values (pre-escaped) for user-customizable caption formats.
    pub(crate) render_data: Option<RenderData>,
    /// Keeps temp files (e.g. an encoded ugoira MP4) alive until the caller
    /// finishes uploading; not part of the public contract. Shared rather than
    /// owned because one fetched post can serve several sends — the bot shares
    /// one in-flight fetch between concurrent duplicates of the same link — and
    /// the files have to outlive every one of them.
    pub(crate) _keep_alive: Option<std::sync::Arc<tempfile::TempDir>>,
    /// Additional normalized cache keys (for example, a Bluesky post's
    /// `bsky:<did>/<rkey>` alongside its canonical `bsky:<handle>/<rkey>`).
    pub(crate) alias_cache_keys: Vec<String>,
}

/// Values for the `{url} {author} {author_url} {title} {content} {tags}`
/// placeholders in user-supplied caption formats, substituted by
/// [`caption_from_fields`] as HTML text (never as an attribute value).
///
/// `author`, `title`, `content` and `tags` come from the site API (post
/// text, display names, descriptions) and are HTML-escaped at construction.
/// `author_url` stays raw: it is a canonical URL the adapter builds from
/// numeric ids and API-constrained handles/DIDs, so it carries no escapable
/// character — the bot's `/test` report relies on that when it embeds it.
/// `{url}` needs no copy here: [`Fetched::source_url`] is the same canonical
/// URL every adapter would have handed this struct, and `caption_with` reads
/// it from there.
#[derive(Debug)]
pub(crate) struct RenderData {
    pub author: String,
    pub author_url: String,
    pub title: String,
    pub content: String,
    pub tags: String,
}

/// The built-in caption for a post that has no user-supplied format: the
/// canonical URL, the author as a link, then the post's text after a colon.
/// The two URLs are escaped for an HTML attribute and the text as HTML text,
/// so site-supplied content cannot inject markup. Shared by the adapters whose
/// captions have exactly this shape (bilibili, misskey).
pub fn caption(url: &str, author_url: &str, author: &str, text: &str) -> String {
    let url = html_escape::encode_double_quoted_attribute(url);
    let author_url = html_escape::encode_double_quoted_attribute(author_url);
    let author = html_escape::encode_text(author);
    if text.is_empty() {
        return format!("{url}\n<a href=\"{author_url}\">{author}</a>");
    }
    format!(
        "{url}\n<a href=\"{author_url}\">{author}</a>: {}",
        html_escape::encode_text(text)
    )
}

/// The post's text as one string: title and content joined by a line break,
/// each only when it is non-empty. This is what the sites' built-in captions
/// show after the author line, and what the bot quotes when it is long.
pub fn compose_text(title: &str, content: &str) -> String {
    match (title.is_empty(), content.is_empty()) {
        (false, false) => format!("{title}\n{content}"),
        (false, true) => title.to_string(),
        (true, false) => content.to_string(),
        (true, true) => String::new(),
    }
}

impl Fetched {
    /// Renders a user-supplied caption format. The format string is
    /// HTML-escaped in full, then the (already-escaped) placeholder values
    /// are substituted — users can structure text but never inject raw HTML
    /// or attributes. An empty/unknown format falls back to the built-in
    /// caption. The result is truncated to [`MAX_CAPTION_CHARS`] (Telegram's
    /// caption limit for HTML parse mode).
    pub fn caption_with(&self, format: &str) -> String {
        match (&self.render_data, format.is_empty()) {
            (Some(data), false) => caption_from_fields(
                format,
                "",
                &self.source_url,
                &data.author,
                &data.author_url,
                &data.title,
                &data.content,
                &data.tags,
            ),
            _ => truncate_caption(&self.caption),
        }
    }

    /// The pre-escaped placeholder values (author, author_url, title,
    /// content, tags) a caller needs to rebuild a caption later, e.g. for a
    /// cached post where the [`Fetched`] is no longer available.
    pub fn render_fields(&self) -> Option<(&str, &str, &str, &str, &str)> {
        self.render_data.as_ref().map(|d| {
            (
                d.author.as_str(),
                d.author_url.as_str(),
                d.title.as_str(),
                d.content.as_str(),
                d.tags.as_str(),
            )
        })
    }

    /// A reference to the temp dir keeping locally produced media (ugoira MP4,
    /// bsky remux MP4) alive. The bot keeps it while its task may still be
    /// retried by the queue, which runs after this [`Fetched`] is dropped and
    /// its temp files would otherwise be gone. `None` when no such dir exists;
    /// each clone keeps the directory alive for as long as it lives, so two
    /// sends of one post can each hold the same files.
    pub fn keep_alive(&self) -> Option<std::sync::Arc<tempfile::TempDir>> {
        self._keep_alive.clone()
    }

    /// Additional normalized cache keys pointing to the same post (e.g.
    /// `bsky:did:plc:…/<rkey>` alongside the canonical handle key).
    pub fn alias_cache_keys(&self) -> &[String] {
        &self.alias_cache_keys
    }
}

/// Telegram's caption length limit (UTF-16 code units) for HTML parse mode;
/// longer captions are rejected with a 400.
pub const MAX_CAPTION_CHARS: usize = 1024;

/// Parses the tag name and kind of an HTML tag slice (`<...>`), returning
/// `(lowercased_name, is_closing, is_self_closing)`. Returns `None` if `raw`
/// does not have a valid ASCII tag name.
fn parse_html_tag(raw: &str) -> Option<(String, bool, bool)> {
    let inner = raw.strip_prefix('<')?.strip_suffix('>')?.trim();
    let (is_close, rest) = match inner.strip_prefix('/') {
        Some(rest) => (true, rest.trim_start()),
        None => (false, inner),
    };
    let name_end = rest
        .find(|c: char| !c.is_ascii_alphanumeric())
        .unwrap_or(rest.len());
    let name = &rest[..name_end];
    if name.is_empty() {
        return None;
    }
    let name = name.to_ascii_lowercase();
    let self_closing = !is_close && (inner.ends_with('/') || name == "br");
    Some((name, is_close, self_closing))
}

/// Scans an atomic HTML character entity (`&...;`) starting at `html` (`&`).
/// Returns the byte length of the entity if valid.
fn scan_html_entity(html: &str) -> Option<usize> {
    let after = html.strip_prefix('&')?;
    for (idx, ch) in after.char_indices() {
        if idx > 12 {
            return None;
        }
        if ch == ';' {
            return (idx > 0).then_some(1 + idx + 1);
        }
        if !ch.is_ascii_alphanumeric() && ch != '#' {
            return None;
        }
    }
    None
}

/// Truncates HTML to at most `max_utf16` UTF-16 code units, appending `'…'` when
/// cut. Keeps `<...>` tags and `&...;` entities atomic and closes any open
/// tags in reverse order so Telegram never rejects malformed HTML.
pub fn truncate_html(html: &str, max_utf16: usize) -> String {
    if max_utf16 == 0 {
        return String::new();
    }
    if html.encode_utf16().count() <= max_utf16 {
        return html.to_string();
    }
    let budget = max_utf16 - 1;
    let mut out = String::with_capacity(html.len().min(max_utf16 * 3));
    let mut open_tags: Vec<String> = Vec::new();
    let mut closing_utf16: usize = 0;
    let mut used_utf16: usize = 0;
    let mut pos: usize = 0;
    let bytes = html.as_bytes();

    while pos < html.len() {
        if bytes[pos] == b'<'
            && bytes
                .get(pos + 1)
                .is_some_and(|b| *b == b'/' || b.is_ascii_alphabetic())
            && let Some(rel_gt) = html[pos + 1..].find('>')
        {
            let end = pos + 1 + rel_gt + 1;
            let raw_tag = &html[pos..end];
            if let Some((name, is_close, self_closing)) = parse_html_tag(raw_tag) {
                let tok_utf16 = raw_tag.encode_utf16().count();
                if is_close {
                    if let Some(match_idx) = open_tags.iter().rposition(|t| t == &name) {
                        let popped_cost: usize =
                            open_tags[match_idx..].iter().map(|t| t.len() + 3).sum();
                        let new_closing = closing_utf16 - popped_cost;
                        if used_utf16 + tok_utf16 + new_closing <= budget {
                            out.push_str(raw_tag);
                            used_utf16 += tok_utf16;
                            closing_utf16 = new_closing;
                            open_tags.truncate(match_idx);
                            pos = end;
                            continue;
                        }
                        break;
                    }
                    if used_utf16 + tok_utf16 + closing_utf16 <= budget {
                        out.push_str(raw_tag);
                        used_utf16 += tok_utf16;
                        pos = end;
                        continue;
                    }
                    break;
                } else if self_closing {
                    if used_utf16 + tok_utf16 + closing_utf16 <= budget {
                        out.push_str(raw_tag);
                        used_utf16 += tok_utf16;
                        pos = end;
                        continue;
                    }
                    break;
                } else {
                    let close_cost = name.len() + 3;
                    if used_utf16 + tok_utf16 + closing_utf16 + close_cost <= budget {
                        out.push_str(raw_tag);
                        used_utf16 += tok_utf16;
                        closing_utf16 += close_cost;
                        open_tags.push(name);
                        pos = end;
                        continue;
                    }
                    break;
                }
            }
        }

        if bytes[pos] == b'&'
            && let Some(ent_len) = scan_html_entity(&html[pos..])
        {
            let tok = &html[pos..pos + ent_len];
            let tok_utf16 = tok.encode_utf16().count();
            if used_utf16 + tok_utf16 + closing_utf16 <= budget {
                out.push_str(tok);
                used_utf16 += tok_utf16;
                pos += ent_len;
                continue;
            }
            break;
        }

        let ch = html[pos..].chars().next().expect("non-empty tail");
        let ch_utf16 = ch.len_utf16();
        if used_utf16 + ch_utf16 + closing_utf16 <= budget {
            out.push(ch);
            used_utf16 += ch_utf16;
            pos += ch.len_utf8();
        } else {
            break;
        }
    }

    if pos < html.len() {
        out.push('…');
        for tag in open_tags.into_iter().rev() {
            out.push_str("</");
            out.push_str(&tag);
            out.push('>');
        }
    }
    out
}

/// Truncates a caption to at most [`MAX_CAPTION_CHARS`] UTF-16 code units,
/// appending an ellipsis when cut without splitting HTML tags or entities.
pub fn truncate_caption(caption: &str) -> String {
    truncate_html(caption, MAX_CAPTION_CHARS)
}

/// Renders a user-supplied caption format from raw (already-escaped) field
/// values with the same escaping/substitution rules as
/// [`Fetched::caption_with`]. An empty format returns `built_in` unchanged.
/// The result is truncated to [`MAX_CAPTION_CHARS`] (Telegram's caption
/// limit for HTML parse mode).
///
/// One flat argument per placeholder keeps the two callers (the fresh and the
/// cached caption path) mirroring each other; the same shape as the bot's
/// `debug_report`.
#[allow(clippy::too_many_arguments)]
pub fn caption_from_fields(
    format: &str,
    built_in: &str,
    url: &str,
    author: &str,
    author_url: &str,
    title: &str,
    content: &str,
    tags: &str,
) -> String {
    if format.is_empty() {
        return truncate_caption(built_in);
    }
    let escaped = html_escape::encode_text(format);
    let url = html_escape::encode_text(url);
    let author_url = html_escape::encode_text(author_url);
    let mut rendered = String::with_capacity(escaped.len());
    let mut rest = escaped.as_ref();
    while let Some(open) = rest.find('{') {
        rendered.push_str(&rest[..open]);
        let after = &rest[open + 1..];
        let Some(close) = after.find('}') else {
            rendered.push('{');
            rest = after;
            continue;
        };
        let token = &after[..close];
        let replacement = match token {
            "url" => Some(url.as_ref()),
            "author" => Some(author),
            "author_url" => Some(author_url.as_ref()),
            "title" => Some(title),
            "content" => Some(content),
            "tags" => Some(tags),
            _ => None,
        };
        match replacement {
            Some(value) => rendered.push_str(value),
            None => {
                rendered.push('{');
                rendered.push_str(token);
                rendered.push('}');
            }
        }
        rest = &after[close + 1..];
    }
    rendered.push_str(rest);
    truncate_caption(&rendered)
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

#[derive(Debug, Error)]
pub enum FetchError {
    #[error("http error: {0}")]
    Http(#[from] reqwest::Error),
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("pixiv error: {0}")]
    Pixiv(#[from] PixivError),
    /// A site-specific error from a site that keeps its own error type.
    /// Permanent by default (sites that need retryable site errors convert
    /// them to [`FetchError::Http`] / [`FetchError::Transient`] before
    /// returning). Pixiv predates this and keeps the dedicated
    /// [`FetchError::Pixiv`] variant.
    #[error("{site} error: {error}")]
    Site {
        site: &'static str,
        #[source]
        error: Box<dyn std::error::Error + Send + Sync>,
    },
    #[error("not found")]
    NotFound,
    #[error("blocked")]
    Blocked,
    /// The URL matches a registered site that is disabled right now (pixiv
    /// without `PIXIV_REFRESH_TOKEN`, or after a failed login). Distinct from
    /// `Ok(None)` — an unsupported link — so the bot can tell the user why
    /// the link was not handled instead of silently ignoring it.
    #[error("{site} support is disabled")]
    Disabled { site: &'static str },
    /// The post exists but its content is withheld (twitter NSFW /
    /// age-restricted tweets come back as an empty `{}` from syndication).
    #[error("content withheld (sensitive)")]
    Sensitive,
    /// A download exceeded the caller's size cap (see [`download_media_limited`]).
    #[error("media too large")]
    TooLarge,
    /// The post was fetched, but its media could not be prepared locally — a
    /// download or encode step that runs *after* the site's own response
    /// (bsky's HLS remux, say). Deliberately not retryable: the retry would
    /// replay the whole fetch, redoing the download work that just failed
    /// instead of the request that failed.
    #[error("media could not be prepared: {0}")]
    MediaPrep(String),
    /// A transient server-side failure (429 / 5xx); [`fetch`] retries these.
    #[error("transient: {0}")]
    Transient(String),
    /// The source answered 429 *with* a `Retry-After` and named its own
    /// delay: [`fetch`] sleeps at least that long instead of guessing one
    /// (capped by [`MAX_RETRY_AFTER_SECS`] — the header is server-supplied
    /// and must not park one of the fetch slots).
    #[error("{site} rate limited, retry after {retry_after_secs}s")]
    RateLimited {
        site: &'static str,
        retry_after_secs: u64,
    },
    /// A local I/O failure while streaming a download to disk
    /// (see [`download_media_to_file`]).
    #[error("io error: {0}")]
    Io(std::io::Error),
}

/// Cap on a server-supplied `Retry-After`: honored so a retry stops hammering
/// a source that asked for air, bounded so the same untrusted header cannot
/// park a fetch slot for an hour.
pub const MAX_RETRY_AFTER_SECS: u64 = 60;

/// The error class for a non-success HTTP status, shared by the site
/// adapters, the media downloads and twitter's auth fallback: 404/410 mean
/// the post is gone (permanent), any other client error the source answers
/// on sight is a refusal (permanent too — three retries only delay the same
/// answer), 408/429/5xx are a bad moment retried by [`fetch`], and a 429
/// that carries `Retry-After` keeps the delay the source asked for (the
/// seconds form only — a HTTP-date value parses to `None` and falls back to
/// the plain transient path).
/// `site` only names the adapter in the message (`"media"` for downloads);
/// a site whose statuses mean something else (bilibili's 412 risk control,
/// misskey's 400 with `NO_SUCH_NOTE`) maps those before falling back here.
pub fn status_error(site: &'static str, response: &reqwest::Response) -> FetchError {
    let retry_after = response
        .headers()
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<u64>().ok());
    classify_status(site, response.status(), retry_after)
}

/// [`status_error`]'s table, split out so tests reach it without building an
/// HTTP response — the retry delay only ever shapes the 429 arm.
pub(crate) fn classify_status(
    site: &'static str,
    status: reqwest::StatusCode,
    retry_after: Option<u64>,
) -> FetchError {
    match status.as_u16() {
        404 | 410 => FetchError::NotFound,
        code if status.is_client_error() && !matches!(code, 408 | 429) => FetchError::Blocked,
        429 => match retry_after {
            Some(retry_after_secs) => FetchError::RateLimited {
                site,
                retry_after_secs: retry_after_secs.min(MAX_RETRY_AFTER_SECS),
            },
            None => FetchError::Transient(format!("{site} status {status}")),
        },
        _ => FetchError::Transient(format!("{site} status {status}")),
    }
}

/// Whether a usable `ffmpeg` binary is on PATH (probed once). Shared by the
/// pixiv ugoira encoder, the bsky HLS remuxer, and the misskey WebM transcoder.
static FFMPEG_AVAILABLE: LazyLock<bool> = LazyLock::new(|| {
    std::process::Command::new("ffmpeg")
        .arg("-version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
});

static FFMPEG_MISSING_LOGGED: AtomicBool = AtomicBool::new(false);

/// Telegram's 50 MiB multipart upload limit for videos (`RequestEntityTooLarge`
/// above 50 MB). Local encodes/remuxes target staying within this cap.
pub(crate) const MAX_TELEGRAM_VIDEO_BYTES: u64 = 50 * 1024 * 1024;

/// Runs `ffmpeg` with stdout/stderr discarded and enforces a hard `timeout`.
pub(crate) fn run_ffmpeg(args: &[&str], timeout: Duration) -> Result<(), String> {
    let mut child = std::process::Command::new("ffmpeg")
        .args(args)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|e| format!("ffmpeg spawn failed: {e}"))?;
    let deadline = std::time::Instant::now() + timeout;
    loop {
        match child
            .try_wait()
            .map_err(|e| format!("ffmpeg wait failed: {e}"))?
        {
            Some(status) => {
                if !status.success() {
                    return Err(format!("ffmpeg exited with {status}"));
                }
                return Ok(());
            }
            None if std::time::Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("ffmpeg exceeded {}s", timeout.as_secs()));
            }
            None => std::thread::sleep(Duration::from_millis(50)),
        }
    }
}

/// Probes the media duration (seconds) using `ffmpeg -nostdin -i <path>`.
/// `Dockerfile` ships only `ffmpeg` (not `ffprobe`), so we parse `Duration:`
/// from `ffmpeg`'s stderr directly.
pub(crate) fn probe_duration_secs_ffmpeg(path: &std::path::Path) -> Option<f64> {
    use std::io::Read;
    let mut child = std::process::Command::new("ffmpeg")
        .args(["-nostdin", "-i", &path.to_string_lossy()])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .ok()?;
    let stderr = child.stderr.take()?;
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        match child.try_wait().ok()? {
            Some(_) => break,
            None if std::time::Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
            None => std::thread::sleep(Duration::from_millis(20)),
        }
    }
    let mut buf = Vec::new();
    stderr.take(65_536).read_to_end(&mut buf).ok()?;
    parse_ffmpeg_duration_secs(&String::from_utf8_lossy(&buf))
}

fn parse_ffmpeg_duration_secs(stderr: &str) -> Option<f64> {
    let (_, after) = stderr.split_once("Duration:")?;
    let token = after
        .trim_start()
        .split(|c: char| c == ',' || c.is_whitespace())
        .next()?;
    let mut parts = token.split(':');
    let hours: f64 = parts.next()?.parse().ok()?;
    let mins: f64 = parts.next()?.parse().ok()?;
    let secs: f64 = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    let total = hours * 3600.0 + mins * 60.0 + secs;
    (total.is_finite() && total > 0.0).then_some(total)
}

/// Whether the encode step must be skipped: no ffmpeg on PATH, logged once
/// per process. The one gate the encoders check — the probe and the
/// log-once used to be two functions that only ever appeared together.
pub(crate) fn ffmpeg_missing() -> bool {
    if *FFMPEG_AVAILABLE {
        return false;
    }
    if !FFMPEG_MISSING_LOGGED.swap(true, Ordering::Relaxed) {
        log::warn!("ffmpeg not found; ugoira, bsky video, and misskey webm posts stay unsupported");
    }
    true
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
            FetchError::Http(_) | FetchError::Transient(_) | FetchError::RateLimited { .. }
        )
    }
    /// Extra headers for downloading this site's media (hotlink protection,
    /// e.g. pixiv's Referer for pximg.net). Matched on the media URL, not
    /// the site pattern.
    fn media_headers(&self, _url: &str) -> Option<Vec<(&'static str, String)>> {
        None
    }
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
    ]
});

/// The first site whose pattern matches `url`, in dispatch order — enabled
/// or not. The caller decides what a disabled match means; no match at all is
/// the "unsupported link" case.
fn matching_site(url: &str) -> Option<&'static dyn Site> {
    SITES
        .iter()
        .find(|site| site.pattern().is_match(url))
        .map(|site| site.as_ref())
}

/// Every supported site id, in dispatch order. The bot's SetFormat whitelist
/// derives from this list.
pub fn site_ids() -> Vec<&'static str> {
    SITES.iter().map(|site| site.id()).collect()
}

/// `(site_id, enabled)` for every registered site in dispatch order.
pub fn site_statuses() -> Vec<(&'static str, bool)> {
    SITES
        .iter()
        .map(|site| (site.id(), site.enabled()))
        .collect()
}

pub fn twitter_auth_enabled() -> bool {
    twitter::auth_enabled()
}

pub fn bilibili_cookie_configured() -> bool {
    bilibili::cookie_configured()
}

pub fn pixiv_configured() -> bool {
    pixiv::is_configured()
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

/// A small admission gate for `/test` and `/debug`, which run directly in
/// dispatcher handlers instead of the URL worker pool.
pub async fn acquire_command_fetch_slot() -> tokio::sync::OwnedSemaphorePermit {
    std::sync::Arc::clone(&COMMAND_FETCH_SLOTS)
        .acquire_owned()
        .await
        .expect("command fetch gate closed")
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
/// keeps its full width. A retry's backoff (1s, then 2s) holds its permit —
/// deliberately simple: the wait is bounded by the same retries.
static FETCH_SLOTS: LazyLock<tokio::sync::Semaphore> =
    LazyLock::new(|| tokio::sync::Semaphore::new(8));
static COMMAND_FETCH_SLOTS: LazyLock<std::sync::Arc<tokio::sync::Semaphore>> =
    LazyLock::new(|| std::sync::Arc::new(tokio::sync::Semaphore::new(2)));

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
    if inline && !site.supports_inline_fetch() {
        return Ok(None);
    }
    // A registered-but-disabled site (pixiv without a token) is not an
    // unsupported link: report it, so the bot answers the user instead of
    // ignoring the message. One match is the whole lookup — the site patterns
    // are disjoint (one domain each), so "first enabled match" and "first
    // match, then check" never disagree.
    if !site.enabled() {
        return Err(FetchError::Disabled { site: site.id() });
    }
    // Gate every network attempt process-wide (see FETCH_SLOTS).
    let _permit = FETCH_SLOTS.acquire().await.expect("fetch gate closed");
    let fetch = async {
        // One hard ceiling for the whole fetch, backoff naps included (the
        // timeout below): the idle timeouts restart on every chunk, so a
        // drip-feeding URL could otherwise pin one fetch slot effectively
        // forever. Generous for a genuinely large ugoira zip on a slow link
        // — minutes, not hours — and the deadline the audit's low finding
        // asked for.
        for attempt in 0..attempts.max(1) {
            let result = if inline {
                site.fetch_inline_from_url(url).await
            } else {
                site.fetch_from_url(url).await
            };
            match result {
                Ok(fetched) => {
                    // Per-request detail: debug only, keyed by the post id.
                    log::debug!(
                        "fetched [key={}]: site {} returned {} media in {}ms",
                        cache_key(url).unwrap_or_else(|| "?".into()),
                        fetched.site_id,
                        fetched.media.len(),
                        started.elapsed().as_millis()
                    );
                    return Ok(Some(fetched));
                }
                Err(err) => {
                    if site.is_retryable(&err) && attempt + 1 < attempts {
                        tokio::time::sleep(retry_wait(attempt, rand::random::<u64>(), &err)).await;
                    } else {
                        return Err(err);
                    }
                }
            }
        }
        unreachable!("retry loop always returns")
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
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("media.mp4");
        std::fs::write(&file, b"mp4").unwrap();
        let fetched = Fetched {
            source_url: "https://x.com/u/status/1".into(),
            caption: String::new(),
            title: String::new(),
            content: String::new(),
            media: Vec::new(),
            sensitive: false,
            site_id: "twitter",
            render_data: None,
            _keep_alive: Some(std::sync::Arc::new(dir)),
            alias_cache_keys: Vec::new(),
        };

        let shared = fetched.keep_alive().expect("a temp dir to share");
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
        assert_eq!(cache_key("https://example.com/not-a-post"), None);
    }

    #[test]
    fn registry_lists_all_sites_in_dispatch_order() {
        assert_eq!(
            site_ids(),
            vec!["twitter", "bsky", "misskey", "pixiv", "bilibili"]
        );
        // Patterns dispatch; unsupported URLs never match.
        assert!(matching_site("https://x.com/u/status/1").is_some());
        assert!(matching_site("https://misskey.io/notes/abc").is_some());
        assert!(matching_site("https://t.bilibili.com/1245284537985925159").is_some());
        assert!(matching_site("https://example.com/x").is_none());
        // Cache keys are pattern-driven, independent of the enabled() gate
        // (pixiv is disabled in tests without PIXIV_REFRESH_TOKEN).
        assert_eq!(
            cache_key("https://www.pixiv.net/artworks/1"),
            Some("pixiv:1".into())
        );
    }

    #[test]
    fn site_error_variant_displays_and_sources() {
        use std::error::Error as _;
        let err = FetchError::Site {
            site: "example",
            error: Box::new(std::io::Error::other("boom")),
        };
        assert_eq!(err.to_string(), "example error: boom");
        assert!(err.source().is_some());
        // Permanent by default: no site's is_retryable matches it (the trait
        // default is the policy for every site that does not override it).
        assert!(!twitter::TwitterSite.is_retryable(&err));
        assert!(twitter::TwitterSite.is_retryable(&FetchError::Transient("429".into())));
    }

    #[test]
    fn caption_from_fields_substitutes_and_escapes() {
        // The format string is escaped, the field values are substituted
        // verbatim (callers pass the already-escaped render data).
        let out = caption_from_fields(
            "see {author} at {url} — {title}: {content}",
            "",
            "https://x.com/u/status/1",
            "A &amp; B",
            "https://x.com/u",
            "hello <world>",
            "the body",
            "",
        );
        assert_eq!(
            out,
            "see A &amp; B at https://x.com/u/status/1 — hello <world>: the body"
        );
        // Empty format keeps the built-in caption untouched.
        assert_eq!(
            caption_from_fields("", "built-in", "u", "a", "au", "t", "c", "g"),
            "built-in"
        );
    }

    #[test]
    fn compose_text_joins_title_and_content() {
        assert_eq!(compose_text("标题", "正文"), "标题\n正文");
        assert_eq!(compose_text("标题", ""), "标题");
        assert_eq!(compose_text("", "正文"), "正文");
        assert_eq!(compose_text("", ""), "");
    }

    #[test]
    fn truncate_caption_keeps_short_text() {
        assert_eq!(truncate_caption("short"), "short");
        // Exactly at the limit: untouched.
        let exact = "x".repeat(MAX_CAPTION_CHARS);
        assert_eq!(truncate_caption(&exact), exact);
    }

    #[test]
    fn truncate_caption_cuts_long_text_with_ellipsis() {
        let long = "x".repeat(MAX_CAPTION_CHARS + 100);
        let out = truncate_caption(&long);
        assert!(
            out.chars().count() <= MAX_CAPTION_CHARS,
            "len {}",
            out.chars().count()
        );
        assert!(out.ends_with('…'));
    }

    #[test]
    fn truncate_caption_does_not_split_an_html_entity() {
        // The exact output is what pins the guard: a cut that keeps `&am` (no
        // `;`) leaves a half-open entity that `!contains("&amp")` cannot see,
        // so the old assertions stayed green with the guard deleted. Both
        // directions matter — an entity the cut falls inside is dropped whole,
        // one the cut falls after is kept whole.
        for (long, expected) in [
            (
                "a".repeat(MAX_CAPTION_CHARS - 4) + "&amp;bbbb",
                "a".repeat(MAX_CAPTION_CHARS - 4) + "…",
            ),
            (
                "a".repeat(MAX_CAPTION_CHARS - 6) + "&amp;bbbb",
                "a".repeat(MAX_CAPTION_CHARS - 6) + "&amp;…",
            ),
        ] {
            let out = truncate_caption(&long);
            assert_eq!(out, expected);
            assert!(out.chars().count() <= MAX_CAPTION_CHARS, "{out:?}");
        }
    }

    #[test]
    fn truncate_caption_handles_multibyte_boundary() {
        // Multi-byte chars near the cut must not panic (char-boundary cut).
        let long = "界".repeat(MAX_CAPTION_CHARS + 10);
        let out = truncate_caption(&long);
        assert!(out.chars().count() <= MAX_CAPTION_CHARS);
    }

    #[tokio::test]
    async fn unsupported_urls_return_none() {
        // Neither a URL no site pattern matches nor a string that is no URL at
        // all is an error: both answer `Ok(None)`, which is what keeps the bot
        // silent on links it cannot handle (only a registered-but-disabled site
        // gets a reply).
        for url in ["https://example.com/some/article", "not a url at all"] {
            let result = fetch(url).await;
            assert!(matches!(result, Ok(None)), "{url}: got {result:?}");
        }
    }

    #[test]
    fn media_headers_are_reported_only_where_telegram_would_fail() {
        // pixiv's CDN needs a Referer, which only the bot can send: an inline
        // result pointing at it renders broken, so callers skip it.
        assert!(needs_media_headers(
            "https://i.pximg.net/img-original/img/2024/01/01/00/00/00/1_p0.jpg"
        ));
        // The rest serve direct requests (verified per site in their modules).
        for url in [
            "https://pbs.twimg.com/media/1.jpg",
            "https://cdn.bsky.app/img/1.jpg",
            "https://media.misskeyusercontent.jp/io/1.webp",
            "https://i0.hdslb.com/bfs/1.jpg",
        ] {
            assert!(!needs_media_headers(url), "{url}");
        }
    }

    #[test]
    fn persistent_client_statuses_are_permanent() {
        use reqwest::StatusCode;
        // The one table every caller shares now: only 408, 429 and 5xx can
        // answer differently on a retry. A 400 used to be Transient here and
        // in two local fallbacks — twitter syndication's broken-token 400, for
        // one, burned three retries per link before saying the same thing.
        assert!(matches!(
            classify_status("x", StatusCode::NOT_FOUND, None),
            FetchError::NotFound
        ));
        assert!(matches!(
            classify_status("x", StatusCode::BAD_REQUEST, None),
            FetchError::Blocked
        ));
        assert!(matches!(
            classify_status("x", StatusCode::PAYLOAD_TOO_LARGE, None),
            FetchError::Blocked
        ));
        assert!(matches!(
            classify_status("x", StatusCode::REQUEST_TIMEOUT, None),
            FetchError::Transient(_)
        ));
        assert!(matches!(
            classify_status("x", StatusCode::TOO_MANY_REQUESTS, None),
            FetchError::Transient(_)
        ));
        assert!(matches!(
            classify_status("x", StatusCode::INTERNAL_SERVER_ERROR, None),
            FetchError::Transient(_)
        ));
        // The download path delegates under its own name, same classes.
        assert!(matches!(
            classify_status("media", StatusCode::BAD_REQUEST, None),
            FetchError::Blocked
        ));
        // A 429 that named its delay keeps it — and the cap means the
        // (server-supplied) header cannot park a fetch slot for an hour.
        assert!(matches!(
            classify_status("x", StatusCode::TOO_MANY_REQUESTS, Some(12)),
            FetchError::RateLimited {
                retry_after_secs: 12,
                ..
            }
        ));
        assert!(matches!(
            classify_status("x", StatusCode::TOO_MANY_REQUESTS, Some(9999)),
            FetchError::RateLimited {
                retry_after_secs: crate::site::MAX_RETRY_AFTER_SECS,
                ..
            }
        ));
    }

    #[test]
    fn retry_wait_jitters_and_respects_a_named_delay() {
        // Doubling base plus a random slice: attempt 0 → exactly 1 s (any
        // slice of 1 is 0), attempt 2 with roll 3 → 4 + 3 s.
        assert_eq!(
            retry_wait(0, 0, &FetchError::Transient("x".into())),
            Duration::from_secs(1)
        );
        assert_eq!(
            retry_wait(2, 3, &FetchError::Transient("x".into())),
            Duration::from_secs(7)
        );
        // A named delay floors the wait: roll 0 would sleep 1 s, the source said 60.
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
    }

    #[tokio::test]
    async fn disabled_site_is_reported_not_ignored() {
        // pixiv is the only token-gated site; with PIXIV_REFRESH_TOKEN set it
        // is enabled and this link would hit the network, so skip then.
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
        // The cache key still resolves: the bot keys the reply and the link
        // cache off it even when the site is off.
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
        assert!(matches!(
            fetch_inline("https://www.pixiv.net/artworks/1").await,
            Ok(None)
        ));
    }

    #[test]
    fn truncate_caption_counts_utf16_and_preserves_html_tags() {
        // 1. CJK: 1030 chars must keep 1023 + '…' (1024 chars), not ~341.
        let cjk = "界".repeat(MAX_CAPTION_CHARS + 10);
        let out = truncate_caption(&cjk);
        assert_eq!(out.chars().count(), MAX_CAPTION_CHARS);
        assert_eq!(out, format!("{}…", "界".repeat(MAX_CAPTION_CHARS - 1)));

        // 2. Surrogate-pair emojis: 600 emojis = 1200 UTF-16 code units -> must
        //    truncate to <= 1024 UTF-16 units (511 emojis + '…').
        let emojis = "🩷".repeat(600);
        let out = truncate_caption(&emojis);
        assert!(
            out.encode_utf16().count() <= MAX_CAPTION_CHARS,
            "utf16 len: {}",
            out.encode_utf16().count()
        );
        assert_eq!(out, format!("{}…", "🩷".repeat(511)));

        // 3. Cut inside an open HTML tag closes the tag cleanly instead of
        //    slicing `<a href="...">` or leaving it unclosed.
        let link_prefix = format!("<a href=\"{}\">", "x".repeat(MAX_CAPTION_CHARS - 30));
        let linked = format!("{link_prefix}{}</a>", "y".repeat(40));
        let out = truncate_caption(&linked);
        assert!(out.starts_with(&link_prefix), "{out}");
        assert!(out.ends_with("…</a>"), "{out}");
        assert_eq!(out.matches("<a ").count(), out.matches("</a>").count());

        // 4. Cut inside `<blockquote expandable>...</blockquote>` closes it.
        let quoted = format!("<blockquote expandable>{}</blockquote>", "z".repeat(1050));
        let out = truncate_caption(&quoted);
        assert!(out.ends_with("…</blockquote>"), "{out}");
        assert_eq!(
            out.matches("<blockquote").count(),
            out.matches("</blockquote>").count()
        );
    }

    #[test]
    fn caption_from_fields_substitutes_in_single_pass() {
        let out = caption_from_fields(
            "{author}: {title} | {content} | {tags}",
            "",
            "https://x.com/u/status/1",
            "literal {title}",
            "https://x.com/u",
            "literal {content}",
            "body",
            "#tag",
        );
        assert_eq!(out, "literal {title}: literal {content} | body | #tag");
    }

    #[test]
    fn parses_ffmpeg_duration_from_stderr() {
        let stderr = "  Duration: 00:01:23.45, start: 0.000000, bitrate: 1500 kb/s";
        let d = parse_ffmpeg_duration_secs(stderr).unwrap();
        assert!((d - 83.45).abs() < 1e-6);

        let long = "  Duration: 01:02:03.50, bitrate: N/A";
        let d_long = parse_ffmpeg_duration_secs(long).unwrap();
        assert!((d_long - 3723.5).abs() < 1e-6);

        assert_eq!(parse_ffmpeg_duration_secs("  Duration: N/A"), None);
        assert_eq!(parse_ffmpeg_duration_secs("  Duration: 00:00:00.00"), None);
    }
}
