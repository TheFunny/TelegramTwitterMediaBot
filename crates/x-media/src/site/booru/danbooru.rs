//! Site adapter for Danbooru v2 (`danbooru.donmai.us` and its general-rating
//! mirror `safebooru.donmai.us`).
//!
//! Works anonymously for public posts; setting `DANBOORU_USERNAME` and
//! `DANBOORU_API_KEY` attaches HTTP Basic Auth for higher rate limits and
//! account-gated posts.

use super::{
    BooruPost, BooruTags, booru_get, classify_booru_status, env_pair, finalize_media,
    media_from_urls, normalize_media_url, parse_booru_json, split_tags,
};
use crate::media::{Media, MediaSource};
use crate::site::{FetchError, Fetched, Site, SiteFuture};
use regex::Regex;
use serde::Deserialize;
use std::sync::LazyLock;

const API_BASE: &str = "https://danbooru.donmai.us";
const ARTIST_SEARCH_BASE: &str = "https://danbooru.donmai.us/posts?tags=";

static AUTH_CREDS: LazyLock<Option<(String, String)>> =
    LazyLock::new(|| env_pair("DANBOORU_USERNAME", "DANBOORU_API_KEY"));

pub fn auth_configured() -> bool {
    AUTH_CREDS.is_some()
}

/// Registry entry for the Danbooru adapter (see [`crate::site::Site`]).
pub struct DanbooruSite;

impl Site for DanbooruSite {
    fn id(&self) -> &'static str {
        "danbooru"
    }

    fn pattern(&self) -> &'static Regex {
        &PATTERN
    }

    fn status_label(&self) -> String {
        if auth_configured() {
            "on+auth".to_string()
        } else {
            "on".to_string()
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
        &["donmai.us"]
    }
}

/// Matches Danbooru and Safebooru (donmai.us) post links, capturing the
/// numeric post ID in group 1.
pub static PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:https?://)?(?:(?:danbooru|safebooru)\.)?donmai\.us/posts/(\d+)(?:[/?#]|$)")
        .unwrap()
});

/// Cache key for a Danbooru URL: `"danbooru:<id>"`.
pub fn cache_key(url: &str) -> Option<String> {
    PATTERN
        .captures(url)
        .map(|caps| format!("danbooru:{}", &caps[1]))
}

#[derive(Debug, Deserialize)]
struct DanbooruVariant {
    #[serde(default, rename = "type")]
    variant_type: String,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    file_ext: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
struct DanbooruMediaAsset {
    #[serde(default)]
    variants: Vec<DanbooruVariant>,
}

#[derive(Debug, Deserialize)]
struct DanbooruPost {
    id: u64,
    #[serde(default)]
    rating: String,
    #[serde(default)]
    source: Option<String>,
    #[serde(default)]
    file_ext: Option<String>,
    #[serde(default)]
    file_url: Option<String>,
    #[serde(default)]
    large_file_url: Option<String>,
    #[serde(default)]
    preview_file_url: Option<String>,
    #[serde(default)]
    is_deleted: bool,
    #[serde(default)]
    is_banned: bool,
    #[serde(default)]
    tag_string_artist: String,
    #[serde(default)]
    tag_string_character: String,
    #[serde(default)]
    tag_string_copyright: String,
    #[serde(default)]
    tag_string_general: String,
    #[serde(default)]
    media_asset: Option<DanbooruMediaAsset>,
}

impl DanbooruPost {
    fn variant_url(&self, want_type: &str) -> Option<&str> {
        self.media_asset
            .as_ref()?
            .variants
            .iter()
            .find(|v| v.variant_type == want_type)
            .and_then(|v| v.url.as_deref())
    }

    fn ugoira_video(&self) -> Option<(Media, bool)> {
        let variants = self
            .media_asset
            .as_ref()
            .map(|m| m.variants.as_slice())
            .unwrap_or(&[]);
        let pick_ext = |ext: &str| {
            variants
                .iter()
                .find(|v| {
                    v.file_ext
                        .as_deref()
                        .is_some_and(|e| e.eq_ignore_ascii_case(ext))
                        && v.url.as_deref().is_some_and(|u| !u.is_empty())
                })
                .and_then(|v| v.url.as_deref())
        };
        let thumbnail_url = self
            .preview_file_url
            .as_deref()
            .or_else(|| self.variant_url("720x720"))
            .or_else(|| self.variant_url("360x360"))
            .or_else(|| self.variant_url("180x180"))
            .and_then(normalize_media_url);

        if let Some(mp4) = pick_ext("mp4").and_then(normalize_media_url) {
            return Some((
                Media::Video {
                    source: MediaSource::remote(mp4),
                    thumbnail_url,
                    fallback_url: None,
                },
                false,
            ));
        }
        if let Some(webm) = pick_ext("webm").and_then(normalize_media_url) {
            return Some((
                Media::Video {
                    source: MediaSource::remote(webm),
                    thumbnail_url,
                    fallback_url: None,
                },
                true,
            ));
        }
        if let Some(large) = self.large_file_url.as_deref()
            && let Some((media, is_webm)) =
                media_from_urls(large, None, thumbnail_url.as_deref(), None)
            && matches!(media, Media::Video { .. })
        {
            return Some((media, is_webm));
        }
        None
    }

    fn into_fetched(self) -> Result<(Fetched, Vec<bool>), FetchError> {
        if self.is_deleted {
            return Err(FetchError::NotFound);
        }

        let is_ugoira = self
            .file_ext
            .as_deref()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("zip"));

        let mut media = Vec::new();
        let mut webm_flags = Vec::new();

        if is_ugoira {
            if let Some((item, is_webm)) = self.ugoira_video() {
                media.push(item);
                webm_flags.push(is_webm);
            } else if self.is_banned {
                return Err(FetchError::Restricted { site: "danbooru" });
            }
        } else {
            let orig_primary = self
                .file_url
                .as_deref()
                .or_else(|| self.variant_url("original"));
            let (primary, ext_hint) = match orig_primary {
                Some(url) => (url, self.file_ext.as_deref()),
                None => match self.large_file_url.as_deref() {
                    Some(url) => (url, None),
                    None => {
                        if self.is_banned || self.file_ext.is_some() {
                            return Err(FetchError::Restricted { site: "danbooru" });
                        }
                        return Err(FetchError::NotFound);
                    }
                },
            };
            let fallback = self
                .large_file_url
                .as_deref()
                .or_else(|| self.variant_url("sample"));
            let thumbnail = self
                .preview_file_url
                .as_deref()
                .or_else(|| self.variant_url("360x360"))
                .or_else(|| self.variant_url("180x180"));
            if let Some((item, is_webm)) =
                media_from_urls(primary, fallback, thumbnail, ext_hint)
            {
                media.push(item);
                webm_flags.push(is_webm);
            }
        }

        let tags = BooruTags {
            copyright: split_tags(&self.tag_string_copyright),
            character: split_tags(&self.tag_string_character),
            artist: split_tags(&self.tag_string_artist),
            general: split_tags(&self.tag_string_general),
        };
        let post = BooruPost {
            site_id: "danbooru",
            site_display: "Danbooru",
            id: self.id,
            post_url: format!("{API_BASE}/posts/{}", self.id),
            artist_search_base: ARTIST_SEARCH_BASE,
            tags,
            source: self.source,
            rating: self.rating,
            media,
            webm_flags,
        };
        Ok(post.into_fetched())
    }
}

async fn fetch_post(id: u64) -> Result<DanbooruPost, FetchError> {
    let url = format!("{API_BASE}/posts/{id}.json");
    let mut req = booru_get(&url);
    if let Some((user, api_key)) = AUTH_CREDS.as_ref() {
        req = req.basic_auth(user, Some(api_key));
    }
    let response = req
        .send()
        .await
        .map_err(|e| FetchError::from(e.without_url()))?;
    if !response.status().is_success() {
        return Err(classify_booru_status("danbooru", &response));
    }
    parse_booru_json(response, "danbooru").await
}

async fn fetch_from_url_inner(url: &str, inline: bool) -> Result<Fetched, FetchError> {
    let id = PATTERN
        .captures(url)
        .and_then(|caps| caps.get(1))
        .and_then(|m| m.as_str().parse::<u64>().ok())
        .ok_or(FetchError::NotFound)?;
    let post = fetch_post(id).await?;
    let (mut fetched, webm_flags) = post.into_fetched()?;
    let key = format!("danbooru:{id}");
    finalize_media(&mut fetched, &webm_flags, "danbooru", &key, inline).await?;
    Ok(fetched)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_post(json: serde_json::Value) -> Result<(Fetched, Vec<bool>), FetchError> {
        let post: DanbooruPost = serde_json::from_value(json).unwrap();
        post.into_fetched()
    }

    fn base_post() -> serde_json::Value {
        serde_json::json!({
            "id": 7654321,
            "rating": "g",
            "source": "https://www.pixiv.net/artworks/123456",
            "file_ext": "png",
            "file_url": "https://cdn.donmai.us/original/ab/cd/abcd.png",
            "large_file_url": "https://cdn.donmai.us/sample/ab/cd/sample-abcd.jpg",
            "preview_file_url": "https://cdn.donmai.us/180x180/ab/cd/abcd.jpg",
            "is_deleted": false,
            "is_banned": false,
            "tag_string_artist": "kanaria_(artist)",
            "tag_string_character": "hatsune_miku",
            "tag_string_copyright": "vocaloid",
            "tag_string_general": "1girl solo blue_hair"
        })
    }

    #[test]
    fn pattern_and_cache_key_normalize_danbooru_and_safebooru() {
        for url in [
            "https://danbooru.donmai.us/posts/7654321",
            "https://danbooru.donmai.us/posts/7654321?q=1girl",
            "https://safebooru.donmai.us/posts/7654321",
            "https://donmai.us/posts/7654321",
            "danbooru.donmai.us/posts/7654321",
        ] {
            assert_eq!(cache_key(url).as_deref(), Some("danbooru:7654321"), "{url}");
        }
        for bad in [
            "https://danbooru.donmai.us/posts",
            "https://danbooru.donmai.us/posts?tags=1girl",
            "https://testbooru.donmai.us/posts/123",
            "https://cdn.donmai.us/original/12/34/1234.jpg",
            "https://danbooru.donmai.us/posts/123abc",
        ] {
            assert_eq!(cache_key(bad), None, "{bad}");
        }
    }

    #[test]
    fn normal_image_maps_meta_caption_fallback_and_rating() {
        let (fetched, flags) = parse_post(base_post()).unwrap();
        assert_eq!(fetched.site_id, "danbooru");
        assert_eq!(
            fetched.source_url,
            "https://danbooru.donmai.us/posts/7654321"
        );
        assert!(!fetched.sensitive);
        assert_eq!(fetched.author, "kanaria (artist)");
        assert_eq!(
            fetched.author_url,
            "https://danbooru.donmai.us/posts?tags=kanaria_%28artist%29"
        );
        assert_eq!(fetched.title, "vocaloid — hatsune miku");
        assert_eq!(fetched.content, "https://www.pixiv.net/artworks/123456");
        assert!(
            fetched
                .tags
                .starts_with("#vocaloid #hatsune_miku #kanaria_(artist)")
        );
        assert!(
            fetched.caption.contains(
                "<a href=\"https://danbooru.donmai.us/posts/7654321\">Danbooru #7654321</a>"
            ),
            "{}",
            fetched.caption
        );
        assert!(
            fetched
                .caption
                .contains("\nSource: https://www.pixiv.net/artworks/123456"),
            "{}",
            fetched.caption
        );
        assert_eq!(flags, vec![false]);
        assert_eq!(fetched.media.len(), 1);
        assert_eq!(
            fetched.media[0].url(),
            "https://cdn.donmai.us/original/ab/cd/abcd.png"
        );
        assert_eq!(
            fetched.media[0].smaller_url(),
            Some("https://cdn.donmai.us/sample/ab/cd/sample-abcd.jpg")
        );
        assert_eq!(
            fetched.media[0].thumbnail_url(),
            Some("https://cdn.donmai.us/180x180/ab/cd/abcd.jpg")
        );

        // Danbooru "s" (sensitive) stays unmasked; "q" and "e" set spoiler.
        for (rating, expected) in [("g", false), ("s", false), ("q", true), ("e", true)] {
            let mut v = base_post();
            v["rating"] = serde_json::json!(rating);
            let (f, _) = parse_post(v).unwrap();
            assert_eq!(f.sensitive, expected, "rating={rating}");
        }
    }

    #[test]
    fn ugoira_prefers_mp4_variant_then_webm_variant() {
        let mut mp4_ugoira = base_post();
        mp4_ugoira["file_ext"] = serde_json::json!("zip");
        mp4_ugoira["file_url"] = serde_json::json!("https://cdn.donmai.us/original/ab/cd/u.zip");
        mp4_ugoira["large_file_url"] =
            serde_json::json!("https://cdn.donmai.us/sample/ab/cd/sample-u.webm");
        mp4_ugoira["media_asset"] = serde_json::json!({
            "variants": [
                { "type": "sample", "url": "https://cdn.donmai.us/sample/ab/cd/sample-u.webm", "file_ext": "webm" },
                { "type": "mp4", "url": "https://cdn.donmai.us/sample/ab/cd/sample-u.mp4", "file_ext": "mp4" }
            ]
        });
        let (fetched, flags) = parse_post(mp4_ugoira).unwrap();
        assert_eq!(flags, vec![false]);
        assert!(matches!(fetched.media[0], Media::Video { .. }));
        assert_eq!(
            fetched.media[0].url(),
            "https://cdn.donmai.us/sample/ab/cd/sample-u.mp4"
        );

        let mut webm_ugoira = base_post();
        webm_ugoira["file_ext"] = serde_json::json!("zip");
        webm_ugoira["file_url"] = serde_json::json!("https://cdn.donmai.us/original/ab/cd/u.zip");
        webm_ugoira["media_asset"] = serde_json::json!({
            "variants": [
                { "type": "sample", "url": "https://cdn.donmai.us/sample/ab/cd/sample-u.webm", "file_ext": "webm" }
            ]
        });
        let (fetched, flags) = parse_post(webm_ugoira).unwrap();
        assert_eq!(flags, vec![true]);
        assert!(matches!(fetched.media[0], Media::Video { .. }));
        assert_eq!(
            fetched.media[0].url(),
            "https://cdn.donmai.us/sample/ab/cd/sample-u.webm"
        );
    }

    #[test]
    fn deleted_and_restricted_posts_classify_cleanly() {
        let mut deleted = base_post();
        deleted["is_deleted"] = serde_json::json!(true);
        assert!(matches!(parse_post(deleted), Err(FetchError::NotFound)));

        let mut banned = base_post();
        banned["is_banned"] = serde_json::json!(true);
        banned["file_url"] = serde_json::json!(null);
        banned["large_file_url"] = serde_json::json!(null);
        assert!(matches!(
            parse_post(banned),
            Err(FetchError::Restricted { site: "danbooru" })
        ));

        // Gold/censored post without `is_banned` but with `file_ext` and omitted URLs.
        let mut gold = base_post();
        gold["file_url"] = serde_json::json!(null);
        gold["large_file_url"] = serde_json::json!(null);
        assert!(matches!(
            parse_post(gold),
            Err(FetchError::Restricted { site: "danbooru" })
        ));

        // Falling back to large_file_url must infer extension from the sample URL,
        // not the original post's file_ext (e.g. a gif/webm whose sample is .jpg).
        let mut sample_only = base_post();
        sample_only["file_ext"] = serde_json::json!("gif");
        sample_only["file_url"] = serde_json::json!(null);
        sample_only["large_file_url"] =
            serde_json::json!("https://cdn.donmai.us/sample/ab/cd/sample-abcd.jpg");
        let (fetched, flags) = parse_post(sample_only).unwrap();
        assert_eq!(flags, vec![false]);
        assert!(
            matches!(fetched.media[0], Media::Illustration { .. }),
            "sample .jpg fallback must not inherit original gif file_ext"
        );
    }

    #[tokio::test]
    #[ignore = "live network: requires outbound HTTPS to danbooru.donmai.us"]
    async fn live_fetch_danbooru_post() {
        let fetched = fetch_from_url_inner("https://danbooru.donmai.us/posts/1", false)
            .await
            .unwrap();
        assert_eq!(fetched.site_id, "danbooru");
        assert!(!fetched.media.is_empty());
        assert!(!fetched.caption.is_empty());
    }
}
