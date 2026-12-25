//! Site adapter for Gelbooru (`gelbooru.com`, DAPI v0.2.5).
//!
//! Gelbooru requires `GELBOORU_USER_ID` and `GELBOORU_API_KEY` for API access
//! (returning `401 Unauthorized` without them). When unset, the adapter stays
//! disabled (`FetchError::Disabled { site: "gelbooru" }`), matching Pixiv's
//! credential-gated lifecycle.

use super::{
    BooruPost, BooruTags, booru_get, classify_booru_status, env_pair, finalize_media,
    media_from_urls, parse_booru_json_or_empty, split_tags,
};
use crate::site::{FetchError, Fetched, Site, SiteFuture};
use regex::Regex;
use serde::Deserialize;
use std::sync::LazyLock;

const SITE_BASE: &str = "https://gelbooru.com";
const ARTIST_SEARCH_BASE: &str = "https://gelbooru.com/index.php?page=post&s=list&tags=";

static CREDENTIALS: LazyLock<Option<(String, String)>> =
    LazyLock::new(|| env_pair("GELBOORU_USER_ID", "GELBOORU_API_KEY"));

pub fn configured() -> bool {
    CREDENTIALS.is_some()
}

/// Registry entry for the Gelbooru adapter (see [`crate::site::Site`]).
pub struct GelbooruSite;

impl Site for GelbooruSite {
    fn id(&self) -> &'static str {
        "gelbooru"
    }

    fn pattern(&self) -> &'static Regex {
        &PATTERN
    }

    fn enabled(&self) -> bool {
        configured()
    }

    fn status_label(&self) -> String {
        if self.enabled() {
            "on".to_string()
        } else {
            "unconfigured".to_string()
        }
    }

    fn cache_key(&self, url: &str) -> Option<String> {
        cache_key(url)
    }

    fn fetch_from_url<'a>(&'a self, url: &'a str) -> SiteFuture<'a, Fetched> {
        Box::pin(async move { fetch_from_url_inner(url, false).await })
    }

    fn fetch_inline_from_url<'a>(&'a self, url: &'a str) -> SiteFuture<'a, Fetched> {
        Box::pin(async move { fetch_from_url_inner(url, true).await })
    }

    fn media_host_suffixes(&self) -> &'static [&'static str] {
        &["gelbooru.com"]
    }
}

/// Fast prefix matcher for Gelbooru index URLs; full query-parameter
/// validation (`page=post`, `s=view`, numeric `id`) runs in [`parse_post_id`]
/// so parameters may appear in any order.
pub static PATTERN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(?:https?://)?(?:www\.)?gelbooru\.com/index\.php\?").unwrap());

/// Parses a Gelbooru post view URL regardless of query parameter order.
pub fn parse_post_id(url: &str) -> Option<u64> {
    if !PATTERN.is_match(url) {
        return None;
    }
    let normalized = if url.starts_with("http://") || url.starts_with("https://") {
        url.to_string()
    } else {
        format!("https://{url}")
    };
    let parsed = url::Url::parse(&normalized).ok()?;
    let mut is_post_page = false;
    let mut is_view = false;
    let mut id: Option<u64> = None;
    for (k, v) in parsed.query_pairs() {
        match k.as_ref() {
            "page" => is_post_page = v == "post",
            "s" => is_view = v == "view",
            "id" if !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()) => {
                id = v.parse::<u64>().ok().filter(|&n| n > 0);
            }
            _ => {}
        }
    }
    (is_post_page && is_view).then_some(id).flatten()
}

/// Cache key for a Gelbooru URL: `"gelbooru:<id>"`.
pub fn cache_key(url: &str) -> Option<String> {
    parse_post_id(url).map(|id| format!("gelbooru:{id}"))
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum GelbooruResponse {
    Wrapped {
        #[serde(default)]
        post: Vec<GelbooruPost>,
    },
    List(Vec<GelbooruPost>),
}

impl GelbooruResponse {
    fn into_first(self) -> Option<GelbooruPost> {
        match self {
            Self::Wrapped { post } => post.into_iter().next(),
            Self::List(posts) => posts.into_iter().next(),
        }
    }
}

#[derive(Debug, Deserialize)]
struct GelbooruPost {
    id: u64,
    #[serde(default)]
    tags: String,
    #[serde(default)]
    source: Option<String>,
    #[serde(default)]
    rating: String,
    #[serde(default)]
    file_url: Option<String>,
    #[serde(default)]
    sample_url: Option<String>,
    #[serde(default)]
    preview_url: Option<String>,
    #[serde(default)]
    directory: Option<String>,
    #[serde(default)]
    image: Option<String>,
}

impl GelbooruPost {
    fn primary_url(&self) -> Option<String> {
        if let Some(url) = self
            .file_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(url.to_string());
        }
        let dir = self
            .directory
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())?;
        let image = self
            .image
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())?;
        Some(format!("{SITE_BASE}/images/{dir}/{image}"))
    }

    fn into_fetched(self) -> Result<(Fetched, Vec<bool>), FetchError> {
        let primary = self.primary_url().ok_or(FetchError::NotFound)?;
        let mut media = Vec::new();
        let mut webm_flags = Vec::new();
        if let Some((item, is_webm)) = media_from_urls(
            &primary,
            self.sample_url.as_deref(),
            self.preview_url.as_deref(),
            None,
        ) {
            media.push(item);
            webm_flags.push(is_webm);
        }

        let decoded_tags = html_escape::decode_html_entities(&self.tags);
        let decoded_source = self
            .source
            .as_deref()
            .map(|s| html_escape::decode_html_entities(s).into_owned());
        let tags = BooruTags {
            general: split_tags(&decoded_tags),
            ..Default::default()
        };
        let post = BooruPost {
            site_id: "gelbooru",
            site_display: "Gelbooru",
            id: self.id,
            post_url: format!("{SITE_BASE}/index.php?page=post&s=view&id={}", self.id),
            artist_search_base: ARTIST_SEARCH_BASE,
            tags,
            source: decoded_source,
            rating: self.rating,
            media,
            webm_flags,
        };
        Ok(post.into_fetched())
    }
}

async fn fetch_post(id: u64) -> Result<GelbooruPost, FetchError> {
    let Some((user_id, api_key)) = CREDENTIALS.as_ref() else {
        return Err(FetchError::Disabled { site: "gelbooru" });
    };
    let id_str = id.to_string();
    let api_url = url::Url::parse_with_params(
        &format!("{SITE_BASE}/index.php"),
        &[
            ("page", "dapi"),
            ("s", "post"),
            ("q", "index"),
            ("json", "1"),
            ("id", id_str.as_str()),
            ("user_id", user_id.as_str()),
            ("api_key", api_key.as_str()),
        ],
    )
    .map_err(|e| FetchError::Site {
        site: "gelbooru",
        error: Box::new(e),
    })?;
    // Strip the URL from transport errors so query-string credentials
    // (`api_key`, `user_id`) can never leak into logs or `/status`.
    let response = booru_get(api_url.as_str())
        .send()
        .await
        .map_err(|e| FetchError::from(e.without_url()))?;
    if !response.status().is_success() {
        return Err(classify_booru_status("gelbooru", &response));
    }
    let parsed: Option<GelbooruResponse> = parse_booru_json_or_empty(response, "gelbooru").await?;
    parsed
        .and_then(GelbooruResponse::into_first)
        .ok_or(FetchError::NotFound)
}

async fn fetch_from_url_inner(url: &str, inline: bool) -> Result<Fetched, FetchError> {
    let id = parse_post_id(url).ok_or(FetchError::NotFound)?;
    let post = fetch_post(id).await?;
    let (mut fetched, webm_flags) = post.into_fetched()?;
    let key = format!("gelbooru:{id}");
    finalize_media(&mut fetched, &webm_flags, "gelbooru", &key, inline).await?;
    Ok(fetched)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::Media;

    #[test]
    fn parse_post_id_accepts_any_query_order_and_rejects_non_view_urls() {
        for url in [
            "https://gelbooru.com/index.php?page=post&s=view&id=9876543",
            "https://www.gelbooru.com/index.php?s=view&id=9876543&page=post&tags=1girl",
            "gelbooru.com/index.php?id=9876543&page=post&s=view",
        ] {
            assert_eq!(cache_key(url).as_deref(), Some("gelbooru:9876543"), "{url}");
        }
        for bad in [
            "https://gelbooru.com/index.php?page=post&s=list&tags=1girl",
            "https://gelbooru.com/index.php?page=post&s=view",
            "https://gelbooru.com/index.php?page=post&s=view&id=0",
            "https://gelbooru.com/index.php?page=post&s=view&id=abc",
            "https://gelbooru.com/",
            "https://safebooru.org/index.php?page=post&s=view&id=123",
        ] {
            assert_eq!(cache_key(bad), None, "{bad}");
        }
    }

    #[test]
    fn wrapped_and_list_json_shapes_parse_and_decode_entities() {
        let wrapped: GelbooruResponse = serde_json::from_value(serde_json::json!({
            "@attributes": { "limit": 100, "offset": 0, "count": 1 },
            "post": [{
                "id": 9876543,
                "tags": "1girl solo cat_&#039;s_ears",
                "source": "https://example.com/a?x=1&amp;y=2",
                "rating": "sensitive",
                "file_url": "https://img3.gelbooru.com/images/ab/cd/abcd.png",
                "sample_url": "https://img3.gelbooru.com/samples/ab/cd/sample_abcd.jpg",
                "preview_url": "https://img3.gelbooru.com/thumbnails/ab/cd/thumbnail_abcd.jpg"
            }]
        }))
        .unwrap();
        let (fetched, flags) = wrapped.into_first().unwrap().into_fetched().unwrap();
        assert_eq!(fetched.site_id, "gelbooru");
        assert_eq!(
            fetched.source_url,
            "https://gelbooru.com/index.php?page=post&s=view&id=9876543"
        );
        // `sensitive` stays unmasked per rating policy.
        assert!(!fetched.sensitive);
        assert_eq!(fetched.content, "https://example.com/a?x=1&y=2");
        assert!(fetched.tags.contains("#cat_'s_ears"), "{}", fetched.tags);
        assert_eq!(flags, vec![false]);
        assert_eq!(
            fetched.media[0].url(),
            "https://img3.gelbooru.com/images/ab/cd/abcd.png"
        );
        assert_eq!(
            fetched.media[0].smaller_url(),
            Some("https://img3.gelbooru.com/samples/ab/cd/sample_abcd.jpg")
        );

        // Missing `post` key -> None (NotFound).
        let empty: GelbooruResponse = serde_json::from_value(serde_json::json!({
            "@attributes": { "limit": 100, "offset": 0, "count": 0 }
        }))
        .unwrap();
        assert!(empty.into_first().is_none());

        // Legacy flat array with directory + image fallback and webm video.
        let list: GelbooruResponse = serde_json::from_value(serde_json::json!([{
            "id": 42,
            "tags": "animated",
            "rating": "explicit",
            "directory": "12/34",
            "image": "clip.webm"
        }]))
        .unwrap();
        let (fetched, flags) = list.into_first().unwrap().into_fetched().unwrap();
        assert!(fetched.sensitive);
        assert_eq!(flags, vec![true]);
        assert!(matches!(fetched.media[0], Media::Video { .. }));
        assert_eq!(
            fetched.media[0].url(),
            "https://gelbooru.com/images/12/34/clip.webm"
        );
    }

    #[tokio::test]
    async fn disabled_gelbooru_is_reported_not_ignored() {
        if configured() {
            return;
        }
        let result =
            crate::site::fetch("https://gelbooru.com/index.php?page=post&s=view&id=9876543").await;
        assert!(
            matches!(result, Err(FetchError::Disabled { site: "gelbooru" })),
            "got {result:?}"
        );
    }

    #[tokio::test]
    #[ignore = "live network: requires GELBOORU_USER_ID and GELBOORU_API_KEY"]
    async fn live_fetch_gelbooru_post() {
        if !configured() {
            eprintln!(
                "SKIP (no GELBOORU_USER_ID/GELBOORU_API_KEY): not running gelbooru live test"
            );
            return;
        }
        let fetched = fetch_from_url_inner(
            "https://gelbooru.com/index.php?page=post&s=view&id=1",
            false,
        )
        .await
        .unwrap();
        assert_eq!(fetched.site_id, "gelbooru");
        assert!(!fetched.media.is_empty());
    }
}
