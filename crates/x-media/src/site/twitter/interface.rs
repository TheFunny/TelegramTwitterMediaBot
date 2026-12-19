use super::model;
use crate::media::Media;
use crate::site::{FetchError, Fetched, Site, SiteFuture};
use html_escape::{decode_html_entities, encode_text};
use regex::Regex;
use std::sync::LazyLock;

/// Registry entry for the twitter adapter (see [`crate::site::Site`]).
pub struct TwitterSite;

impl Site for TwitterSite {
    fn id(&self) -> &'static str {
        "twitter"
    }

    fn pattern(&self) -> &'static Regex {
        &PATTERN
    }

    fn status_label(&self) -> String {
        format!(
            "{}{}",
            if self.enabled() { "on" } else { "off" },
            if super::auth::enabled() { "+auth" } else { "" }
        )
    }

    fn cache_key(&self, url: &str) -> Option<String> {
        cache_key(url)
    }

    fn fetch_from_url<'a>(&'a self, url: &'a str) -> SiteFuture<'a, Fetched> {
        Box::pin(async move { fetch_from_url(url).await })
    }

    fn media_host_suffixes(&self) -> &'static [&'static str] {
        &["twimg.com"]
    }
}

pub static PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:https?://)?(?:www\.|mobile\.)?(?:x|twitter|fixvx|vxtwitter|fixupx|fxtwitter)\.com/[^.]+/status/(\d+)").unwrap()
});

/// Cache key for a twitter URL: `"twitter:<id>"`. The prefix is the site id
/// used for caption-format lookup and link-cache keys.
pub fn cache_key(url: &str) -> Option<String> {
    PATTERN
        .captures(url)
        .map(|caps| format!("twitter:{}", &caps[1]))
}

pub async fn fetch_from_url(url: &str) -> Result<Fetched, FetchError> {
    let id = PATTERN
        .captures(url)
        .and_then(|caps| caps.get(1))
        .map(|m| m.as_str())
        .ok_or(FetchError::NotFound)?;
    fetch_with_fallback(id, super::auth::enabled(), fetch, super::auth::fetch)
        .await
        .map(Into::into)
}

/// Whether a syndication error should fall back to the authenticated GraphQL
/// `TweetDetail` endpoint when `TWITTER_AUTH_TOKEN` is configured.
///
/// `NotFound` stays final — a deleted or invalid tweet will not exist on
/// GraphQL either, so spending logged-in rate-limit quota on it is wasteful.
/// Withheld (`Sensitive`), blocked/risk-controlled (`Blocked` / `RiskControl`),
/// rate-limited, transient, transport, and unexpected-payload errors all fall
/// back so a syndication outage or 403 block does not break X fetching while
/// auth is configured.
fn should_fallback_to_auth(err: &FetchError) -> bool {
    matches!(
        err,
        FetchError::Sensitive
            | FetchError::Blocked
            | FetchError::RateLimited { .. }
            | FetchError::RiskControl { .. }
            | FetchError::Transient(_)
            | FetchError::Http(_)
            | FetchError::Json(_)
            | FetchError::Site { .. }
    )
}

async fn fetch_with_fallback<'a, S, SFut, A, AFut>(
    id: &'a str,
    auth_enabled: bool,
    syndication: S,
    auth_fetch: A,
) -> Result<Tweet, FetchError>
where
    S: FnOnce(&'a str) -> SFut,
    SFut: std::future::Future<Output = Result<Tweet, FetchError>>,
    A: FnOnce(&'a str) -> AFut,
    AFut: std::future::Future<Output = Result<Tweet, FetchError>>,
{
    match syndication(id).await {
        Ok(tweet) => Ok(tweet),
        Err(err) if should_fallback_to_auth(&err) => {
            if auth_enabled {
                log::debug!(
                    "twitter syndication failed for {id} ({err}); falling back to auth GraphQL"
                );
                match auth_fetch(id).await {
                    Ok(tweet) => Ok(tweet),
                    // Preserve auth's own error class (deleted/tombstoned,
                    // expired token -> Blocked, rate-limited -> retryable).
                    Err(auth_err) => {
                        log::warn!(
                            "twitter auth fallback failed for {id} (syndication: {err}): {auth_err}"
                        );
                        Err(auth_err)
                    }
                }
            } else {
                if matches!(err, FetchError::Sensitive) {
                    log::debug!(
                        "tweet {id} is sensitive; set TWITTER_AUTH_TOKEN to fetch NSFW media"
                    );
                } else {
                    log::debug!(
                        "twitter syndication failed for {id} ({err}); set TWITTER_AUTH_TOKEN to enable GraphQL fallback"
                    );
                }
                Err(err)
            }
        }
        Err(err) => Err(err),
    }
}

/// Fetches a tweet from the syndication endpoint. Deleted/blocked tweets
/// surface as `FetchError::NotFound`; withheld content (empty tombstone,
/// age-restricted) as `FetchError::Sensitive`.
pub async fn fetch(id: &str) -> Result<Tweet, FetchError> {
    let id_num = id.parse::<u64>().map_err(|_| FetchError::NotFound)?;
    let response = crate::site::CLIENT
        .get(format!(
            "https://cdn.syndication.twimg.com/tweet-result?id={id}&lang=en&token={}",
            syndication_token(id_num)
        ))
        .send()
        .await?;
    // 404/410 = gone (permanent); 429/5xx = transient and retried by fetch.
    let status = response.status();
    if !status.is_success() {
        return Err(crate::site::status_error("twitter", &response));
    }
    let text = crate::site::response_text(response, "twitter").await?;
    // Classify before building the tweet (see [`parse_syndication_body`]), and
    // build it from the value that classification already parsed: this used to
    // scan and allocate the whole body twice.
    let body = parse_syndication_body(&text)?;
    Tweet::from_syndication_value(body).map_err(FetchError::Json)
}

/// Parses and classifies a syndication response body. `Ok` carries the parsed
/// body on for the caller to build the tweet from — the same value, so the
/// text is never parsed twice; `Err` carries the permanent error class:
/// - `NotFound`: an `errors` array (deleted/blocked) or a `TweetTombstone`
///   **with a reason** — "This Post was deleted by the Post author." /
///   "This Post is from a suspended account." (the tweet is gone).
/// - `Sensitive`: content withheld **without a deletion reason** — the empty
///   `{}` shape or an *empty* `TweetTombstone` (`{"__typename":
///   "TweetTombstone","tombstone":{}}`). Live tweets in restricted contexts
///   surface this way; treating them as deleted is a regression (a normal
///   tweet must not report "deleted"). Age-restricted tombstones route here
///   too so the logged-in GraphQL fallback can fetch the real tweet.
/// - `Json`: an unparseable body.
fn parse_syndication_body(text: &str) -> Result<serde_json::Value, FetchError> {
    let body: serde_json::Value = serde_json::from_str(text)?;
    if body.get("errors").is_some() {
        return Err(FetchError::NotFound);
    }
    if let Some(tombstone) = body.get("tombstone") {
        // Only a tombstone with an explicit reason means the tweet is gone;
        // a missing reason (empty `tombstone: {}`) or an age-restricted
        // reason means the tweet exists but is withheld.
        let reason = tombstone
            .get("text")
            .and_then(|t| t.get("text"))
            .and_then(|t| t.as_str())
            .unwrap_or("");
        if reason.is_empty() || reason.to_ascii_lowercase().contains("age-restricted") {
            return Err(FetchError::Sensitive);
        }
        return Err(FetchError::NotFound);
    }
    if body.get("id_str").is_none() {
        // Syndication answers an empty `{}` for withheld (NSFW /
        // age-restricted) tweets: the documented case, kept as `Sensitive`
        // because it is what triggers the logged-in auth fallback.
        if body.as_object().is_some_and(|object| object.is_empty()) {
            return Err(FetchError::Sensitive);
        }
        // Any other shape is not a tweet: an interstitial, a truncated body,
        // a change on their side. Reporting that as withheld content told the
        // user to set TWITTER_AUTH_TOKEN for something auth cannot fix.
        return Err(FetchError::Transient(
            "unexpected syndication body".to_string(),
        ));
    }
    Ok(body)
}

/// The syndication token: JS `((id / 1e15) * PI).toString(36)` (the
/// `replace('0.','')` is a no-op for realistic tweet ids). The endpoint
/// currently serves public tweets regardless of the token; the formula is
/// kept for parity with the known-good client behavior.
fn syndication_token(id: u64) -> String {
    let value = (id as f64 / 1e15) * std::f64::consts::PI;
    let integer = value.trunc() as u64;
    let mut fraction = value.fract();
    let mut digits = String::new();
    if integer == 0 {
        digits.push('0');
    } else {
        let mut n = integer;
        let mut buf = Vec::new();
        while n > 0 {
            buf.push(char::from_digit((n % 36) as u32, 36).unwrap());
            n /= 36;
        }
        digits.extend(buf.into_iter().rev());
    }
    digits.push('.');
    for _ in 0..10 {
        fraction *= 36.0;
        let digit = fraction.trunc() as u32;
        digits.push(char::from_digit(digit.min(35), 36).unwrap());
        fraction -= digit as f64;
        if fraction == 0.0 {
            break;
        }
    }
    digits
}

#[derive(Debug)]
pub struct Tweet {
    id: String,
    text: String,
    author: String,
    author_id: String,
    media: Vec<Media>,
    sensitive: bool,
}

impl Tweet {
    fn url(&self) -> String {
        format!("{}/status/{}", self.author_url(), self.id)
    }

    fn author_url(&self) -> String {
        format!("https://x.com/{}", self.author_id)
    }

    pub fn caption(&self) -> String {
        crate::site::caption(&self.url(), &self.author_url(), &self.author, &self.text)
    }

    /// Builds a tweet from an already-parsed syndication body. Takes the value
    /// rather than JSON text so a caller that had to parse it anyway (the
    /// fetch path classifies the raw shape; the auth fallback builds the shape
    /// itself) does not pay for a second scan — `from_value` moves the strings
    /// out instead.
    pub fn from_syndication_value(body: serde_json::Value) -> Result<Self, serde_json::Error> {
        let json: model::SyndicationTweet = serde_json::from_value(body)?;
        let id = json.id_str;
        // Expand the user's t.co short links to their real destinations and
        // strip the appended media short link, mirroring FxEmbed's linkFixer
        // (no display_text_range arithmetic — see expand_links).
        let text = expand_links(&json.text, &json.entities.urls);
        // Twitter APIs (syndication AND GraphQL full_text) return the text
        // pre-escaped for HTML (`&gt;` `&lt;` `&amp;` `&#39;` …): decode it so
        // the stored text is raw. The caption's own escaping then produces
        // the rendered form exactly once — without this, `&gt;^ω^&lt;` would
        // be double-escaped to `&amp;gt;^ω^&amp;lt;` and the sent message
        // would show literal `&gt;^ω^&lt;`.
        let text = decode_html_entities(&text).into_owned();
        // `name` is the display name, `screen_name` the handle (Python's
        // vxtwitter mapping: author = display name, author_id = handle).
        // Display names can carry the same pre-escaped entities.
        let author = decode_html_entities(&json.user.name).into_owned();
        let author_id = json.user.screen_name;
        let mut media = vec![];
        for item in json.media_details {
            match item.media_type.as_str() {
                "photo" => media.push(photo_fallback(item.media_url_https)),
                "video" => media.push(match mp4_variants(&item) {
                    Some((url, fallback_url)) => Media::Video {
                        url,
                        thumbnail_url: item.media_url_https,
                        fallback_url,
                    },
                    None => photo_fallback(item.media_url_https),
                }),
                "animated_gif" => media.push(match mp4_variants(&item) {
                    Some((url, _)) => Media::Animated {
                        url,
                        thumbnail_url: item.media_url_https,
                    },
                    None => photo_fallback(item.media_url_https),
                }),
                _ => {}
            }
        }
        let sensitive = json.possibly_sensitive.unwrap_or(false);
        Ok(Self {
            id,
            text,
            author,
            author_id,
            media,
            sensitive,
        })
    }
}

/// Mirrors FxEmbed's `linkFixer` (link-fixer.ts): expand every t.co short
/// link that has an entity mapping to its real destination, drop internal
/// `x.com/i/web/status/…` plumbing links, then strip any remaining t.co
/// short link (the appended media link and other unmapped short links).
/// Pure content matching — no `display_text_range` arithmetic, so the
/// endpoint's inconsistent index units (UTF-16 vs code points, see the
/// deleted `strip_trailing_short_links`) never matter.
fn expand_links(text: &str, urls: &[model::SyndicationEntityUrl]) -> String {
    let mut out = text.to_string();
    for entity in urls {
        let Some(expanded) = &entity.expanded_url else {
            continue;
        };
        let replacement = if WEB_STATUS_URL.is_match(expanded) {
            ""
        } else {
            expanded
        };
        out = out.replace(&entity.url, replacement);
    }
    TCO_LINK.replace_all(&out, "").into_owned()
}

/// Internal x.com page links (reply / quote plumbing) expand to
/// `x.com/i/web/status/<id>`; FxEmbed drops them — the tweet's own content
/// already carries the information.
static WEB_STATUS_URL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^https://(?:x\.com|twitter\.com)/i/web/status/\w+").unwrap());

/// A t.co short link, optionally preceded by a space. Any leftover
/// occurrence (unmapped — e.g. the appended media link) is removed,
/// mirroring FxEmbed. Real short-link codes are 10 alphanumerics; the
/// length-agnostic class keeps fixtures and hypothetical odd lengths safe.
static TCO_LINK: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r" ?https?://t\.co/[A-Za-z0-9]+").unwrap());

/// pbs.twimg.com serves a reduced default size without size params; `name=orig`
/// returns the original file (fxtwitter used to hand out the original
/// directly, the syndication API does not). Non-twimg URLs pass through
/// unchanged.
fn original_twimg_url(url: &str) -> String {
    if url.starts_with("https://pbs.twimg.com/") && (url.ends_with(".jpg") || url.ends_with(".png"))
    {
        format!("{url}?name=orig")
    } else {
        url.to_string()
    }
}

fn photo_fallback(media_url_https: String) -> Media {
    Media::Illustration {
        url: original_twimg_url(&media_url_https),
        thumbnail_url: None,
        // The param-less base URL is a reduced-size variant;
        // used as the fallback when the original is too large.
        fallback_url: Some(media_url_https),
    }
}

fn mp4_variants(item: &model::SyndicationMedia) -> Option<(String, Option<String>)> {
    let info = item.video_info.as_ref()?;
    let mut mp4s: Vec<(u64, &str)> = info
        .variants
        .iter()
        .filter(|variant| variant.content_type == "video/mp4")
        .map(|variant| (variant.bitrate.unwrap_or(0), variant.url.as_str()))
        .collect();
    if mp4s.is_empty() {
        return None;
    }
    mp4s.sort_by_key(|(bitrate, _)| std::cmp::Reverse(*bitrate));
    let mut deduped: Vec<(u64, &str)> = Vec::with_capacity(mp4s.len());
    for (bitrate, url) in mp4s {
        if !deduped.iter().any(|(_, existing)| *existing == url) {
            deduped.push((bitrate, url));
        }
    }
    let (primary_bitrate, primary_url) = deduped[0];
    let fallback_url = deduped[1..]
        .iter()
        .find(|(bitrate, _)| *bitrate <= primary_bitrate / 2)
        .or_else(|| deduped[1..].last())
        .map(|(_, url)| (*url).to_string());
    Some((primary_url.to_string(), fallback_url))
}

impl From<Tweet> for Fetched {
    fn from(tweet: Tweet) -> Self {
        let url = tweet.url();
        let author_url = tweet.author_url();
        // A tweet has no title: its text is all content.
        let render_data = Some(crate::site::RenderData {
            author: encode_text(&tweet.author).into_owned(),
            author_url: author_url.clone(),
            title: String::new(),
            content: encode_text(&tweet.text).into_owned(),
            tags: String::new(),
        });
        Fetched {
            source_url: url,
            caption: tweet.caption(),
            title: String::new(),
            content: tweet.text.clone(),
            media: tweet.media,
            sensitive: tweet.sensitive,
            site_id: "twitter",
            render_data,
            _keep_alive: None,
            alias_cache_keys: Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(media_details: serde_json::Value) -> serde_json::Value {
        serde_json::json!({
            "__typename": "Tweet",
            "id_str": "861627479294746624",
            "text": "a & b <c>",
            "user": { "name": "Display Name", "screen_name": "author_handle" },
            "possibly_sensitive": true,
            "mediaDetails": media_details
        })
    }

    #[test]
    fn pattern_matches_all_domains() {
        for url in [
            "https://x.com/user/status/1234567890",
            "https://twitter.com/user/status/1234567890",
            "https://mobile.twitter.com/user/status/1234567890",
            "https://www.x.com/user/status/1234567890",
            "https://fxtwitter.com/user/status/1234567890",
            "https://fixupx.com/user/status/1234567890",
            "https://fixvx.com/user/status/1234567890",
            "https://vxtwitter.com/user/status/1234567890",
        ] {
            let caps = PATTERN.captures(url).unwrap_or_else(|| panic!("{url}"));
            assert_eq!(caps.get(1).unwrap().as_str(), "1234567890");
        }
    }

    #[test]
    fn pattern_rejects_non_tweet_urls() {
        for url in [
            "https://x.com/user",
            "https://x.com/user/status/abc",
            "https://bsky.app/profile/u/post/3xxxx",
            "https://pixiv.net/artworks/123",
            "https://example.com/x.com/user/status/123",
        ] {
            assert!(!PATTERN.is_match(url), "{url}");
        }
    }

    #[test]
    fn syndication_text_is_unescaped_before_storing() {
        // Real API shape: the text arrives pre-escaped for HTML — e.g. the
        // tweet `>^ω^<` comes back as `&gt;^ω^&lt;` (fxtwitter's raw_text for
        // 2060196388252827954) and apostrophes as `&#39;`. Storing it raw and
        // escaping once at caption build avoids the double-escape that would
        // show literal `&gt;`/`&lt;`/`&amp;` in the sent message.
        let raw = serde_json::json!({
            "__typename": "Tweet",
            "id_str": "1",
            "text": "&gt;^ω^&lt; &amp; more &#39;quoted&#39; https://t.co/abc123",
            "user": { "name": "O&#39;Brien", "screen_name": "h" },
            "entities": { "urls": [] },
            "mediaDetails": []
        });
        let tweet = Tweet::from_syndication_value(raw).unwrap();
        // The appended media short link is stripped, then entities decoded.
        assert_eq!(tweet.text, ">^ω^< & more 'quoted'");
        assert_eq!(tweet.author, "O'Brien");
        let fetched: Fetched = tweet.into();
        assert_eq!(fetched.title, "");
        assert_eq!(fetched.content, ">^ω^< & more 'quoted'");
        // The caption escapes the raw text exactly once (encode_text covers
        // & < >; apostrophes stay literal — they are harmless in text).
        assert!(
            fetched.caption.contains("&gt;^ω^&lt; &amp; more 'quoted'"),
            "caption: {}",
            fetched.caption
        );
        assert!(
            !fetched.caption.contains("&amp;gt;"),
            "double-escaped text: {}",
            fetched.caption
        );
    }

    #[test]
    fn cache_key_prefixes_tweet_id() {
        assert_eq!(
            cache_key("https://x.com/user/status/1234567890"),
            Some("twitter:1234567890".into())
        );
        assert_eq!(cache_key("https://example.com/1"), None);
    }

    #[test]
    fn syndication_json_converts_to_fetched() {
        let raw = fixture(serde_json::json!([
            { "type": "photo", "media_url_https": "https://pbs.twimg.com/media/photo.jpg" },
            {
                "type": "video",
                "media_url_https": "https://pbs.twimg.com/thumb.jpg",
                "video_info": {
                    "variants": [
                        { "content_type": "application/x-mpegURL", "url": "https://x.com/pl.m3u8" },
                        { "content_type": "video/mp4", "url": "https://video.twimg.com/v.mp4" }
                    ]
                }
            }
        ]));
        let tweet = Tweet::from_syndication_value(raw).unwrap();
        let fetched: Fetched = tweet.into();
        assert_eq!(
            fetched.source_url,
            "https://x.com/author_handle/status/861627479294746624"
        );
        assert_eq!(fetched.title, "");
        assert_eq!(fetched.content, "a & b <c>");
        assert!(fetched.sensitive);
        assert_eq!(fetched.media.len(), 2);
        match &fetched.media[0] {
            Media::Illustration { url, .. } => {
                // Photo URL is rewritten to request the original file.
                assert_eq!(url, "https://pbs.twimg.com/media/photo.jpg?name=orig");
            }
            other => panic!("expected illustration, got {other:?}"),
        }
        match &fetched.media[1] {
            Media::Video {
                url, thumbnail_url, ..
            } => {
                assert_eq!(url, "https://video.twimg.com/v.mp4");
                assert_eq!(thumbnail_url, "https://pbs.twimg.com/thumb.jpg");
            }
            other => panic!("expected video, got {other:?}"),
        }
        assert!(
            fetched.caption.contains(
                "<a href=\"https://x.com/author_handle\">Display Name</a>: a &amp; b &lt;c&gt;"
            ),
            "caption: {}",
            fetched.caption
        );
    }

    #[test]
    fn syndication_gif_maps_to_animated() {
        let raw = fixture(serde_json::json!([
            {
                "type": "animated_gif",
                "media_url_https": "https://pbs.twimg.com/g.jpg",
                "video_info": {
                    "variants": [{ "content_type": "video/mp4", "url": "https://video.twimg.com/g.mp4" }]
                }
            }
        ]));
        let tweet = Tweet::from_syndication_value(raw).unwrap();
        assert!(matches!(&tweet.media[0], Media::Animated { .. }));
    }

    #[test]
    fn mp4_variant_picks_highest_bitrate_and_missing_mp4_falls_back_to_image() {
        let raw = fixture(serde_json::json!([
            {
                "type": "video",
                "media_url_https": "https://pbs.twimg.com/thumb.jpg",
                "video_info": {
                    "variants": [
                        { "content_type": "application/x-mpegURL", "url": "https://video.twimg.com/pl.m3u8" },
                        { "bitrate": 256000, "content_type": "video/mp4", "url": "https://video.twimg.com/low.mp4" },
                        { "bitrate": 2176000, "content_type": "video/mp4", "url": "https://video.twimg.com/high.mp4" },
                        { "bitrate": 832000, "content_type": "video/mp4", "url": "https://video.twimg.com/mid.mp4" }
                    ]
                }
            },
            {
                "type": "video",
                "media_url_https": "https://pbs.twimg.com/only_thumb.jpg",
                "video_info": {
                    "variants": [
                        { "content_type": "application/x-mpegURL", "url": "https://video.twimg.com/pl.m3u8" }
                    ]
                }
            }
        ]));
        let tweet = Tweet::from_syndication_value(raw).unwrap();
        assert_eq!(tweet.media.len(), 2);
        assert!(matches!(
            &tweet.media[0],
            Media::Video { url, thumbnail_url, fallback_url }
                if url == "https://video.twimg.com/high.mp4"
                    && thumbnail_url == "https://pbs.twimg.com/thumb.jpg"
                    && fallback_url.as_deref() == Some("https://video.twimg.com/mid.mp4")
        ));
        assert_eq!(
            tweet.media[0].smaller_url(),
            Some("https://video.twimg.com/mid.mp4")
        );
        // Single MP4 variant has no fallback_url.
        let single = fixture(serde_json::json!([{
            "type": "video",
            "media_url_https": "https://pbs.twimg.com/thumb.jpg",
            "video_info": {
                "variants": [{ "bitrate": 2176000, "content_type": "video/mp4", "url": "https://video.twimg.com/only.mp4" }]
            }
        }]));
        let single_tweet = Tweet::from_syndication_value(single).unwrap();
        assert_eq!(single_tweet.media[0].smaller_url(), None);
        assert!(matches!(
            &tweet.media[1],
            Media::Illustration { url, fallback_url, .. }
                if url == "https://pbs.twimg.com/only_thumb.jpg?name=orig"
                    && fallback_url.as_deref() == Some("https://pbs.twimg.com/only_thumb.jpg")
        ));
    }

    #[test]
    fn syndication_text_strips_trailing_media_short_link() {
        // Real syndication shape: the appended media short link sits after the
        // visible text and there are no URL entities, so the unmapped t.co link
        // is stripped by content alone. The second row is real tweet
        // 2084567054481571919 (30 code points but 41 UTF-16 units, and the two
        // endpoints historically reported `display_text_range` in different
        // units): a content-based strip cannot leave a partial link behind for
        // either unit system.
        for (text, visible) in [
            ("hello world https://t.co/abc123", "hello world"),
            (
                "妄想𝑨𝒅𝒅𝒊𝒄𝒕𝒊𝒐𝒏…🩷💚❤️\n#ゼンゼロ　#zzzero https://t.co/XnIi83EkEB",
                "妄想𝑨𝒅𝒅𝒊𝒄𝒕𝒊𝒐𝒏…🩷💚❤️\n#ゼンゼロ　#zzzero",
            ),
        ] {
            let raw = serde_json::json!({
                "__typename": "Tweet",
                "id_str": "1",
                "text": text,
                "user": { "name": "N", "screen_name": "h" },
                "mediaDetails": []
            });
            let tweet = Tweet::from_syndication_value(raw).unwrap();
            assert_eq!(tweet.text, visible, "left a partial link in {text:?}");
            assert!(!tweet.caption().contains("t.co"), "{text:?}");
        }
    }

    #[test]
    fn syndication_text_expands_url_entities() {
        // Real FloodSocial shape: the user's own link is a t.co short link in
        // the text; the entity mapping expands it, the trailing media short
        // link is stripped.
        let raw = serde_json::json!({
            "__typename": "Tweet",
            "id_str": "1",
            "text": "Test Tweet with @mentionThis $twtr https://t.co/RzmrQ6wAzD #hashtag https://t.co/9r69akA484",
            "user": { "name": "N", "screen_name": "h" },
            "entities": {
                "urls": [{
                    "url": "https://t.co/RzmrQ6wAzD",
                    "expanded_url": "http://bit.ly/2pUk4be",
                    "display_url": "bit.ly/2pUk4be"
                }]
            },
            "mediaDetails": []
        });
        let tweet = Tweet::from_syndication_value(raw).unwrap();
        assert_eq!(
            tweet.text,
            "Test Tweet with @mentionThis $twtr http://bit.ly/2pUk4be #hashtag"
        );
        assert!(!tweet.caption().contains("t.co"));
    }

    #[test]
    fn syndication_text_strips_unmapped_short_links() {
        // FxEmbed parity: short links without an entity mapping (appended
        // media link, embedded unmapped links) are stripped, not kept.
        let raw = serde_json::json!({
            "__typename": "Tweet",
            "id_str": "1",
            "text": "check https://t.co/abc123 #tag https://t.co/def456",
            "user": { "name": "N", "screen_name": "h" },
            "mediaDetails": []
        });
        let tweet = Tweet::from_syndication_value(raw).unwrap();
        assert_eq!(tweet.text, "check #tag");
    }

    #[test]
    fn syndication_text_drops_internal_web_status_links() {
        // FxEmbed parity: a mapped link expanding to an internal
        // x.com/i/web/status/... page (reply/quote plumbing) is removed
        // instead of being shown.
        let raw = serde_json::json!({
            "__typename": "Tweet",
            "id_str": "1",
            "text": "see https://t.co/xyz1234567 for context",
            "user": { "name": "N", "screen_name": "h" },
            "entities": {
                "urls": [{
                    "url": "https://t.co/xyz1234567",
                    "expanded_url": "https://x.com/i/web/status/9876543210",
                    "display_url": "x.com/i/web/status/9876543210"
                }]
            },
            "mediaDetails": []
        });
        let tweet = Tweet::from_syndication_value(raw).unwrap();
        assert_eq!(tweet.text, "see  for context");
        assert!(!tweet.caption().contains("t.co"));
    }

    #[test]
    fn original_twimg_url_rewrites_photo_urls() {
        assert_eq!(
            original_twimg_url("https://pbs.twimg.com/media/C_UdnvPUwAE3Dnn.jpg"),
            "https://pbs.twimg.com/media/C_UdnvPUwAE3Dnn.jpg?name=orig"
        );
        assert_eq!(
            original_twimg_url("https://pbs.twimg.com/media/abc.png"),
            "https://pbs.twimg.com/media/abc.png?name=orig"
        );
        // Non-twimg URLs (videos, animated gifs) pass through unchanged.
        assert_eq!(
            original_twimg_url("https://video.twimg.com/v.mp4"),
            "https://video.twimg.com/v.mp4"
        );
        assert_eq!(
            original_twimg_url("https://pbs.twimg.com/media/abc.webp"),
            "https://pbs.twimg.com/media/abc.webp"
        );
    }

    #[test]
    fn syndication_token_matches_js_formula() {
        // JS: ((861627479294746624 / 1e15) * PI).toString(36) == "236.vrsocvda".
        // This loop truncates ten base-36 fraction digits instead of rendering
        // the shortest round-tripping one, so it agrees with JS on the stem and
        // diverges in the tail (`…d9ui` vs `…da`). Pinned exactly, because the
        // token is a fixed function of the id: a stub or a wrong constant must
        // not pass. The endpoint currently serves public tweets regardless of
        // the token, which is why the tail is left as is.
        assert_eq!(syndication_token(861627479294746624), "236.vrsocvd9ui");
    }

    #[test]
    fn syndication_tombstone_maps_to_not_found() {
        // Deleted tweets answer HTTP 200 with a TweetTombstone carrying a
        // reason (no `errors`, no `id_str`); they must not fall through to
        // Sensitive, which would make the bot reply "No media found" for a
        // deleted tweet.
        let raw = serde_json::json!({
            "__typename": "TweetTombstone",
            "tombstone": {
                "text": { "rtl": false, "text": "This Post was deleted by the Post author. Learn more" }
            }
        });
        assert!(matches!(
            parse_syndication_body(&raw.to_string()),
            Err(FetchError::NotFound)
        ));
    }

    #[test]
    fn syndication_empty_tombstone_maps_to_sensitive() {
        // Regression: live tweets in restricted contexts answer with an
        // EMPTY tombstone (`{"__typename":"TweetTombstone","tombstone":{}}`)
        // — no deletion reason. They must not be reported as deleted.
        let raw = serde_json::json!({ "__typename": "TweetTombstone", "tombstone": {} });
        assert!(matches!(
            parse_syndication_body(&raw.to_string()),
            Err(FetchError::Sensitive)
        ));
    }

    #[test]
    fn syndication_age_restricted_tombstone_maps_to_sensitive() {
        // An age-restricted tombstone withholds a live tweet; route it to
        // the logged-in fallback instead of reporting it as gone.
        let raw = serde_json::json!({
            "__typename": "TweetTombstone",
            "tombstone": {
                "text": { "rtl": false, "text": "Age-restricted adult content" }
            }
        });
        assert!(matches!(
            parse_syndication_body(&raw.to_string()),
            Err(FetchError::Sensitive)
        ));
    }

    #[test]
    fn syndication_errors_maps_to_not_found() {
        // The classic gone shape: {"errors": [...]}.
        let raw = serde_json::json!({ "errors": [{ "message": "Couldn't find Tweet" }] });
        assert!(matches!(
            parse_syndication_body(&raw.to_string()),
            Err(FetchError::NotFound)
        ));
    }

    #[test]
    fn syndication_empty_object_maps_to_sensitive() {
        // NSFW / age-restricted withholding: an empty `{}`.
        assert!(matches!(
            parse_syndication_body("{}"),
            Err(FetchError::Sensitive)
        ));
    }

    #[test]
    fn syndication_unexpected_shape_is_transient_not_withheld() {
        // A 200 that is not a tweet at all (an interstitial, a truncated
        // body) must not be reported as withheld content: that message tells
        // the user to set TWITTER_AUTH_TOKEN, which cannot fix it.
        match parse_syndication_body("{\"foo\":1}") {
            Err(FetchError::Transient(_)) => {}
            other => panic!("expected Transient, got {other:?}"),
        }
    }

    #[test]
    fn syndication_tweet_body_passes() {
        let raw = fixture(serde_json::json!([]));
        assert!(parse_syndication_body(&raw.to_string()).is_ok());
    }

    fn sample_tweet(id: &str, text: &str) -> Tweet {
        Tweet {
            id: id.to_string(),
            text: text.to_string(),
            author: "Author".to_string(),
            author_id: "author".to_string(),
            media: Vec::new(),
            sensitive: false,
        }
    }

    #[tokio::test]
    async fn fallback_triggers_on_blocked_sensitive_and_transient_when_auth_enabled() {
        let errors: Vec<(&str, FetchError)> = vec![
            ("sensitive", FetchError::Sensitive),
            ("blocked", FetchError::Blocked),
            (
                "rate_limited",
                FetchError::RateLimited {
                    site: "twitter",
                    retry_after_secs: 5,
                },
            ),
            (
                "risk_control",
                FetchError::RiskControl {
                    site: "twitter",
                    code: "403".into(),
                },
            ),
            ("transient", FetchError::Transient("503".into())),
            (
                "json",
                FetchError::Json(
                    serde_json::from_str::<serde_json::Value>("not json").unwrap_err(),
                ),
            ),
            (
                "site",
                FetchError::Site {
                    site: "twitter",
                    error: Box::new(std::io::Error::other("bad utf8")),
                },
            ),
        ];

        for (label, err) in errors {
            assert!(should_fallback_to_auth(&err), "{label} should fall back");
            let mut auth_called = false;
            let result = fetch_with_fallback(
                "42",
                true,
                |_| async { Err(err) },
                |id| {
                    auth_called = true;
                    async move { Ok(sample_tweet(id, "from auth")) }
                },
            )
            .await;
            assert!(auth_called, "{label}: auth fallback was not invoked");
            let tweet = result.unwrap_or_else(|e| panic!("{label}: unexpected err {e}"));
            assert_eq!(tweet.text, "from auth", "{label}");
        }
    }

    #[tokio::test]
    async fn fallback_skips_auth_on_not_found_or_success() {
        let mut auth_called = false;
        let not_found = fetch_with_fallback(
            "42",
            true,
            |_| async { Err(FetchError::NotFound) },
            |id| {
                auth_called = true;
                async move { Ok(sample_tweet(id, "from auth")) }
            },
        )
        .await;
        assert!(!auth_called, "NotFound must not invoke auth fallback");
        assert!(matches!(not_found, Err(FetchError::NotFound)));

        let mut auth_called = false;
        let ok = fetch_with_fallback(
            "42",
            true,
            |id| async move { Ok(sample_tweet(id, "from syndication")) },
            |id| {
                auth_called = true;
                async move { Ok(sample_tweet(id, "from auth")) }
            },
        )
        .await
        .unwrap();
        assert!(!auth_called, "successful syndication must not invoke auth");
        assert_eq!(ok.text, "from syndication");
    }

    #[tokio::test]
    async fn fallback_preserves_syndication_error_when_auth_disabled_and_auth_error_when_enabled() {
        let mut auth_called = false;
        let err = fetch_with_fallback(
            "42",
            false,
            |_| async { Err(FetchError::Blocked) },
            |id| {
                auth_called = true;
                async move { Ok(sample_tweet(id, "from auth")) }
            },
        )
        .await;
        assert!(!auth_called);
        assert!(matches!(err, Err(FetchError::Blocked)));

        let err = fetch_with_fallback(
            "42",
            true,
            |_| async { Err(FetchError::Blocked) },
            |_| async { Err(FetchError::NotFound) },
        )
        .await;
        assert!(
            matches!(err, Err(FetchError::NotFound)),
            "auth's own error class should be returned, got {err:?}"
        );
    }

    #[tokio::test]
    #[ignore = "live network: requires outbound HTTPS to cdn.syndication.twimg.com"]
    async fn live_fetch_with_photos() {
        let fetched = fetch("861627479294746624").await.unwrap();
        assert_eq!(fetched.media.len(), 4);
    }

    #[tokio::test]
    #[ignore = "live network: requires outbound HTTPS to cdn.syndication.twimg.com"]
    async fn live_fetch_text_only() {
        let fetched = fetch("1992471125734142256").await.unwrap();
        assert!(fetched.media.is_empty());
    }

    #[tokio::test]
    #[ignore = "live network: requires outbound HTTPS to cdn.syndication.twimg.com"]
    async fn live_fetch_deleted_tweet_is_not_found() {
        // Deleted tweet: the syndication endpoint answers with errors.
        let result = fetch("0").await;
        assert!(
            matches!(result, Err(FetchError::NotFound)),
            "got {result:?}"
        );
    }

    #[tokio::test]
    #[ignore = "live network: requires outbound HTTPS to cdn.syndication.twimg.com"]
    async fn live_fetch_tombstone_deleted_tweet_is_not_found() {
        // Regression: a real deleted tweet answering with a TweetTombstone
        // (HTTP 200, no errors/id_str) used to surface as Sensitive and
        // degrade to an empty result ("No media found").
        let result = fetch("2085948045967986859").await;
        assert!(
            matches!(result, Err(FetchError::NotFound)),
            "got {result:?}"
        );
    }

    #[tokio::test]
    #[ignore = "live network: requires outbound HTTPS to cdn.syndication.twimg.com"]
    async fn live_fetch_empty_tombstone_is_sensitive() {
        // Regression: a LIVE tweet (verified via a third-party API) answers
        // syndication with an empty TweetTombstone; it must surface as
        // Sensitive (withheld), never as NotFound (deleted).
        let result = fetch("2087851366253555752").await;
        assert!(
            matches!(result, Err(FetchError::Sensitive)),
            "got {result:?}"
        );
    }
}
