//! Shared helpers and normalization for booru-family imageboard adapters
//! (Danbooru v2, Gelbooru DAPI, and Moebooru: Yande.re / Konachan).

pub mod danbooru;
pub mod gelbooru;
pub mod moebooru;

use crate::media::{Media, MediaSource};
use crate::site::{FetchError, Fetched, PostMeta};
use html_escape::{encode_double_quoted_attribute, encode_text};

/// Descriptive User-Agent required by Danbooru and good practice across all
/// booru APIs (generic UAs like bare `Mozilla/5.0` are routinely throttled or
/// blocked by Danbooru).
pub(super) const BOORU_USER_AGENT: &str = concat!(
    "TelegramTwitterMediaBot/",
    env!("CARGO_PKG_VERSION"),
    " (+https://github.com/yoursfunny/TelegramTwitterMediaBot)"
);

/// Maximum number of `#tag` tokens emitted in a booru post's tags / built-in
/// caption so 80-tag posts stay readable and well within Telegram's 1024-char
/// caption budget.
pub(super) const MAX_CAPTION_TAGS: usize = 15;

/// Starts a metadata `GET` request to a booru JSON API with the descriptive
/// [`BOORU_USER_AGENT`] and `Accept: application/json`.
pub(super) fn booru_get(url: &str) -> reqwest::RequestBuilder {
    crate::site::CLIENT
        .get(url)
        .header(reqwest::header::USER_AGENT, BOORU_USER_AGENT)
        .header(reqwest::header::ACCEPT, "application/json")
}

/// Classifies a non-success booru HTTP status, surfacing Cloudflare managed
/// challenges as retryable [`FetchError::RiskControl`] before falling back to
/// [`crate::site::status_error`].
pub(super) fn classify_booru_status(
    site: &'static str,
    response: &reqwest::Response,
) -> FetchError {
    let status = response.status();
    let is_cf_mitigated = response.headers().contains_key("cf-mitigated");
    let is_cf_html = matches!(status.as_u16(), 403 | 503)
        && response
            .headers()
            .get(reqwest::header::SERVER)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|s| s.to_ascii_lowercase().contains("cloudflare"))
        && response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|ct| ct.to_ascii_lowercase().contains("text/html"));
    if is_cf_mitigated || is_cf_html {
        return FetchError::RiskControl {
            site,
            code: format!("cloudflare-{}", status.as_u16()),
        };
    }
    crate::site::status_error(site, response)
}

fn looks_like_html(body: &[u8]) -> bool {
    body.iter()
        .find(|b| !b.is_ascii_whitespace())
        .is_some_and(|&b| b == b'<')
}

/// Reads and deserializes a booru JSON response, detecting HTML challenge or
/// interstitial pages served with 200 OK as [`FetchError::RiskControl`].
pub(super) async fn parse_booru_json<T: serde::de::DeserializeOwned>(
    response: reqwest::Response,
    site: &'static str,
) -> Result<T, FetchError> {
    let body = crate::site::download::send_json_response(response, site).await?;
    if looks_like_html(&body) {
        return Err(FetchError::RiskControl {
            site,
            code: "html-response".into(),
        });
    }
    serde_json::from_slice(&body).map_err(|e| FetchError::Site {
        site,
        error: Box::new(e),
    })
}

/// Like [`parse_booru_json`], but treats an empty/whitespace-only body as
/// `Ok(None)` (older Gelbooru DAPI endpoints return an empty body for unknown
/// post IDs).
pub(super) async fn parse_booru_json_or_empty<T: serde::de::DeserializeOwned>(
    response: reqwest::Response,
    site: &'static str,
) -> Result<Option<T>, FetchError> {
    let body = crate::site::download::send_json_response(response, site).await?;
    if body.iter().all(u8::is_ascii_whitespace) {
        return Ok(None);
    }
    if looks_like_html(&body) {
        return Err(FetchError::RiskControl {
            site,
            code: "html-response".into(),
        });
    }
    serde_json::from_slice(&body)
        .map(Some)
        .map_err(|e| FetchError::Site {
            site,
            error: Box::new(e),
        })
}

/// Maps a booru rating string onto Telegram's spoiler (`sensitive`) flag.
///
/// Only `questionable` (`"q"`) and `explicit` (`"e"`) trigger a spoiler;
/// `general` (`"g"`), `safe` (`"s"` on Moebooru), and `sensitive` (`"s"` on
/// Danbooru / `"sensitive"` on Gelbooru) stay unmasked.
pub(super) fn rating_is_nsfw(rating: &str) -> bool {
    matches!(
        rating.trim().to_ascii_lowercase().as_str(),
        "q" | "questionable" | "e" | "explicit"
    )
}

/// Normalizes a media URL returned by a booru API (filling in `https:` for
/// protocol-relative `//host/...` URLs from legacy Moebooru entries) and
/// rejects non-HTTP(S) values.
pub(super) fn normalize_media_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let candidate = if trimmed.starts_with("//") {
        format!("https:{trimmed}")
    } else {
        trimmed.to_string()
    };
    let parsed = url::Url::parse(&candidate).ok()?;
    matches!(parsed.scheme(), "http" | "https").then_some(candidate)
}

/// Infers a lowercase file extension (without leading `.`) from an explicit
/// API hint or the URL's path component.
pub(super) fn infer_ext(url: &str, hint: Option<&str>) -> Option<String> {
    if let Some(ext) = hint
        .map(|s| s.trim().trim_start_matches('.').to_ascii_lowercase())
        .filter(|s| !s.is_empty())
    {
        return Some(ext);
    }
    let parsed = url::Url::parse(url).ok()?;
    let last_segment = parsed.path().rsplit('/').next()?;
    let (_, ext) = last_segment.rsplit_once('.')?;
    let ext = ext.trim().to_ascii_lowercase();
    (!ext.is_empty()).then_some(ext)
}

/// Builds a `(Media, is_webm)` pair from primary/fallback/thumbnail URLs and
/// an optional file extension hint. Unsupported formats (e.g. `swf`, `zip`)
/// return `None`.
pub(super) fn media_from_urls(
    primary: &str,
    fallback: Option<&str>,
    thumbnail: Option<&str>,
    ext_hint: Option<&str>,
) -> Option<(Media, bool)> {
    let primary = normalize_media_url(primary)?;
    let fallback_url = fallback
        .and_then(normalize_media_url)
        .filter(|u| u != &primary);
    let thumbnail_url = thumbnail.and_then(normalize_media_url);
    let ext = infer_ext(&primary, ext_hint)?;
    match ext.as_str() {
        "gif" => Some((
            Media::Animated {
                source: MediaSource::remote(primary),
                thumbnail_url,
            },
            false,
        )),
        "mp4" | "m4v" | "mov" => Some((
            Media::Video {
                source: MediaSource::remote(primary),
                thumbnail_url,
                fallback_url,
            },
            false,
        )),
        "webm" => Some((
            Media::Video {
                source: MediaSource::remote(primary),
                thumbnail_url,
                fallback_url,
            },
            true,
        )),
        "jpg" | "jpeg" | "png" | "webp" | "bmp" | "avif" => Some((
            Media::Illustration {
                source: MediaSource::remote(primary),
                thumbnail_url,
                fallback_url,
            },
            false,
        )),
        _ => None,
    }
}

/// Categorized booru tags used to derive `{author}`, `{author_url}`, `{title}`
/// and prioritized `#tags`.
#[derive(Default, Debug, Clone, PartialEq, Eq)]
pub(super) struct BooruTags {
    pub copyright: Vec<String>,
    pub character: Vec<String>,
    pub artist: Vec<String>,
    pub general: Vec<String>,
}

fn humanize_tag(tag: &str) -> String {
    tag.replace('_', " ")
}

fn percent_encode_tag(tag: &str) -> String {
    url::form_urlencoded::byte_serialize(tag.as_bytes()).collect()
}

impl BooruTags {
    pub(super) fn author_display(&self) -> String {
        self.artist
            .iter()
            .filter(|t| !t.trim().is_empty())
            .map(|t| humanize_tag(t.trim()))
            .collect::<Vec<_>>()
            .join(", ")
    }

    pub(super) fn author_url(&self, search_base: &str) -> String {
        let mut artists = self
            .artist
            .iter()
            .map(|t| t.trim())
            .filter(|t| !t.is_empty());
        let Some(only) = artists.next() else {
            return String::new();
        };
        if artists.next().is_some() {
            return String::new();
        }
        format!("{search_base}{}", percent_encode_tag(only))
    }

    pub(super) fn title_display(&self, fallback: &str) -> String {
        let copyrights: Vec<String> = self
            .copyright
            .iter()
            .map(|t| t.trim())
            .filter(|t| !t.is_empty())
            .take(2)
            .map(humanize_tag)
            .collect();
        let characters: Vec<String> = self
            .character
            .iter()
            .map(|t| t.trim())
            .filter(|t| !t.is_empty())
            .take(3)
            .map(humanize_tag)
            .collect();
        match (copyrights.is_empty(), characters.is_empty()) {
            (false, false) => format!("{} — {}", copyrights.join(", "), characters.join(", ")),
            (false, true) => copyrights.join(", "),
            (true, false) => characters.join(", "),
            (true, true) => fallback.to_string(),
        }
    }

    /// Formats up to [`MAX_CAPTION_TAGS`] deduplicated `#tag` tokens ordered
    /// by relevance: copyright → character → artist → general, with whitespace
    /// and hyphens normalized to `_` so Telegram does not split hashtags.
    pub(super) fn format_hashtags(&self) -> String {
        crate::site::format_hashtags(
            self.copyright
                .iter()
                .chain(self.character.iter())
                .chain(self.artist.iter())
                .chain(self.general.iter()),
            Some(MAX_CAPTION_TAGS),
        )
    }
}

/// Engine-neutral representation of a fetched booru post ready to convert into
/// [`Fetched`].
pub(super) struct BooruPost {
    pub site_id: &'static str,
    pub site_display: &'static str,
    pub id: u64,
    pub post_url: String,
    pub artist_search_base: &'static str,
    pub tags: BooruTags,
    pub source: Option<String>,
    pub rating: String,
    pub media: Vec<Media>,
    pub webm_flags: Vec<bool>,
}

impl BooruPost {
    pub(super) fn into_fetched(self) -> (Fetched, Vec<bool>) {
        let label = format!("{} #{}", self.site_display, self.id);
        let author = self.tags.author_display();
        let author_url = self.tags.author_url(self.artist_search_base);
        let title = self.tags.title_display(&label);
        let content = self
            .source
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or_default()
            .to_string();
        let tags = self.tags.format_hashtags();

        let mut caption = format!(
            "<a href=\"{url}\">{label}</a>",
            url = encode_double_quoted_attribute(&self.post_url),
            label = encode_text(&label),
        );
        if !author.is_empty() {
            if !author_url.is_empty() {
                caption.push_str(&format!(
                    " / <a href=\"{au}\">{a}</a>",
                    au = encode_double_quoted_attribute(&author_url),
                    a = encode_text(&author),
                ));
            } else {
                caption.push_str(&format!(" / {}", encode_text(&author)));
            }
        }
        if !content.is_empty() {
            caption.push_str(&format!("\nSource: {}", encode_text(&content)));
        }
        if !tags.is_empty() {
            caption.push_str(&format!("\n{}", encode_text(&tags)));
        }

        let sensitive = rating_is_nsfw(&self.rating);
        let fetched = Fetched::from_meta(
            self.site_id,
            self.post_url,
            caption,
            PostMeta {
                author,
                author_url,
                title,
                content,
                tags,
            },
            self.media,
            sensitive,
        );
        (fetched, self.webm_flags)
    }
}

/// Finalizes a booru post's media for either full delivery (transcoding WebM
/// items to MP4 via `ffmpeg`) or inline queries (dropping WebM items that
/// cannot be served directly by URL).
pub(super) async fn finalize_media(
    fetched: &mut Fetched,
    webm_flags: &[bool],
    site_label: &'static str,
    key: &str,
    inline: bool,
) -> Result<(), FetchError> {
    if inline {
        let before = fetched.media.len();
        let mut flags = webm_flags.iter().copied();
        fetched.media.retain(|_| !flags.next().unwrap_or(false));
        if fetched.media.len() < before {
            fetched.inline_media_omitted = true;
        }
        return Ok(());
    }
    if !webm_flags.iter().any(|&b| b) {
        return Ok(());
    }
    if crate::site::ffmpeg_missing() {
        let mut flags = webm_flags.iter().copied();
        fetched.media.retain(|_| !flags.next().unwrap_or(false));
        return Ok(());
    }
    let transcode_label = format!("{site_label} webm");
    crate::site::transcode_videos_in_place(
        fetched,
        webm_flags,
        &format!("{site_label} webm transcode"),
        key,
        move |idx, item_url, out_dir| {
            let transcode_label = transcode_label.clone();
            async move {
                crate::site::transcode_webm_to_mp4(&item_url, out_dir.path(), idx, &transcode_label)
                    .await
                    .map(Some)
            }
        },
    )
    .await
}

/// Splits a booru space-delimited tag string into owned tokens.
pub(super) fn split_tags(raw: &str) -> Vec<String> {
    raw.split_ascii_whitespace().map(str::to_string).collect()
}

/// Reads an optional `(first, second)` environment credential pair; returns
/// `Some` only when both variables are present and non-empty.
pub(super) fn env_pair(first: &str, second: &str) -> Option<(String, String)> {
    let a = std::env::var(first).ok()?;
    let b = std::env::var(second).ok()?;
    let a = a.trim();
    let b = b.trim();
    (!a.is_empty() && !b.is_empty()).then(|| (a.to_string(), b.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rating_is_nsfw_masks_only_questionable_and_explicit() {
        for safe in [
            "g",
            "general",
            "s",
            "safe",
            "sensitive",
            "G",
            "Sensitive",
            "",
        ] {
            assert!(!rating_is_nsfw(safe), "should not mask: {safe:?}");
        }
        for nsfw in ["q", "questionable", "e", "explicit", "Q", "Explicit"] {
            assert!(rating_is_nsfw(nsfw), "should mask: {nsfw:?}");
        }
    }

    #[test]
    fn normalize_media_url_handles_protocol_relative_and_rejects_bad_schemes() {
        assert_eq!(
            normalize_media_url("//konachan.com/image/abc/pic.png").as_deref(),
            Some("https://konachan.com/image/abc/pic.png")
        );
        assert_eq!(
            normalize_media_url(" https://cdn.donmai.us/original/a.jpg ").as_deref(),
            Some("https://cdn.donmai.us/original/a.jpg")
        );
        for bad in ["", "   ", "ftp://example.com/a.jpg", "/relative/path.jpg"] {
            assert_eq!(normalize_media_url(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn media_from_urls_classifies_extensions_and_dedupes_fallback() {
        let (img, is_webm) = media_from_urls(
            "https://cdn.donmai.us/orig.png",
            Some("https://cdn.donmai.us/sample.jpg"),
            Some("https://cdn.donmai.us/preview.jpg"),
            Some("png"),
        )
        .unwrap();
        assert!(!is_webm);
        assert!(matches!(img, Media::Illustration { .. }));
        assert_eq!(img.smaller_url(), Some("https://cdn.donmai.us/sample.jpg"));

        // Identical fallback is dropped.
        let (same, _) = media_from_urls(
            "https://cdn.donmai.us/orig.jpg",
            Some("https://cdn.donmai.us/orig.jpg"),
            None,
            None,
        )
        .unwrap();
        assert_eq!(same.smaller_url(), None);

        let (gif, is_webm) =
            media_from_urls("https://cdn.donmai.us/a.gif", None, None, None).unwrap();
        assert!(!is_webm);
        assert!(matches!(gif, Media::Animated { .. }));

        let (webm, is_webm) =
            media_from_urls("https://cdn.donmai.us/a.webm", None, None, None).unwrap();
        assert!(is_webm);
        assert!(matches!(webm, Media::Video { .. }));

        let (mp4, is_webm) =
            media_from_urls("https://cdn.donmai.us/a.mp4", None, None, None).unwrap();
        assert!(!is_webm);
        assert!(matches!(mp4, Media::Video { .. }));

        assert!(media_from_urls("https://cdn.donmai.us/a.swf", None, None, Some("swf")).is_none());
    }

    #[test]
    fn booru_tags_prioritize_dedupe_cap_and_build_caption() {
        let tags = BooruTags {
            copyright: vec!["blue_archive".into()],
            character: vec!["hoshino_(blue_archive)".into()],
            artist: vec!["artist_a".into()],
            general: (0..30).map(|i| format!("tag_{i}")).collect(),
        };
        assert_eq!(tags.author_display(), "artist a");
        assert_eq!(
            tags.author_url("https://danbooru.donmai.us/posts?tags="),
            "https://danbooru.donmai.us/posts?tags=artist_a"
        );
        assert_eq!(
            tags.title_display("Danbooru #1"),
            "blue archive — hoshino (blue archive)"
        );
        let hashtags = tags.format_hashtags();
        let parts: Vec<&str> = hashtags.split_ascii_whitespace().collect();
        assert_eq!(parts.len(), MAX_CAPTION_TAGS);
        assert_eq!(parts[0], "#blue_archive");
        assert_eq!(parts[1], "#hoshino_(blue_archive)");
        assert_eq!(parts[2], "#artist_a");

        // Multiple artists omit author_url so we never link to an invalid combined tag.
        let multi = BooruTags {
            artist: vec!["a_1".into(), "b_2".into()],
            general: vec!["r-18".into(), "t-shirt".into(), "R_18".into()],
            ..Default::default()
        };
        assert_eq!(multi.author_display(), "a 1, b 2");
        assert_eq!(multi.author_url("https://yande.re/post?tags="), "");
        assert_eq!(multi.format_hashtags(), "#a_1 #b_2 #r_18 #t_shirt");
    }

    #[tokio::test]
    async fn finalize_media_inline_strips_only_webm_items() {
        let mut fetched = Fetched::from_meta(
            "danbooru",
            "https://danbooru.donmai.us/posts/1".into(),
            String::new(),
            PostMeta::default(),
            vec![
                Media::Illustration {
                    source: MediaSource::remote("https://cdn.donmai.us/a.jpg"),
                    thumbnail_url: None,
                    fallback_url: None,
                },
                Media::Video {
                    source: MediaSource::remote("https://cdn.donmai.us/b.webm"),
                    thumbnail_url: None,
                    fallback_url: None,
                },
                Media::Video {
                    source: MediaSource::remote("https://cdn.donmai.us/c.mp4"),
                    thumbnail_url: None,
                    fallback_url: None,
                },
            ],
            false,
        );
        finalize_media(
            &mut fetched,
            &[false, true, false],
            "danbooru",
            "danbooru:1",
            true,
        )
        .await
        .unwrap();
        assert!(fetched.inline_media_omitted);
        let urls: Vec<&str> = fetched.media.iter().map(|m| m.url()).collect();
        assert_eq!(
            urls,
            vec!["https://cdn.donmai.us/a.jpg", "https://cdn.donmai.us/c.mp4"]
        );
    }

    #[test]
    fn looks_like_html_detects_interstitial_and_accepts_json() {
        assert!(looks_like_html(b"  <!DOCTYPE html><html>...</html>"));
        assert!(looks_like_html(
            b"<html><body>Just a moment...</body></html>"
        ));
        assert!(!looks_like_html(b"{\"id\": 1}"));
        assert!(!looks_like_html(b"[{\"id\": 1}]"));
        assert!(!looks_like_html(b"   "));
    }
}
