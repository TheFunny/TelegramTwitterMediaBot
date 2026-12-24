//! Site adapters for Moebooru-engine imageboards: Yande.re (`yande.re`) and
//! Konachan (`konachan.com` / `konachan.net`).
//!
//! Queries `/post.json?api_version=2&include_tags=1&tags=id:{id}` so one HTTP
//! round-trip yields both the post record and its tag category map (artist,
//! circle, copyright, character, general).

use super::{
    BooruPost, BooruTags, booru_get, classify_booru_status, finalize_media, media_from_urls,
    normalize_media_url, parse_booru_json, split_tags,
};
use crate::site::{FetchError, Fetched, Site, SiteFuture};
use regex::Regex;
use serde::Deserialize;
use std::collections::HashMap;
use std::sync::LazyLock;

#[derive(Clone, Copy)]
struct MoebooruConfig {
    site_id: &'static str,
    site_display: &'static str,
    api_host: &'static str,
    fallback_api_host: Option<&'static str>,
    canonical_host: &'static str,
    artist_search_base: &'static str,
}

const YANDERE_CONFIG: MoebooruConfig = MoebooruConfig {
    site_id: "yandere",
    site_display: "Yande.re",
    api_host: "yande.re",
    fallback_api_host: None,
    canonical_host: "yande.re",
    artist_search_base: "https://yande.re/post?tags=",
};

// Always try `konachan.com` first so questionable/explicit posts are visible,
// falling back to `konachan.net` when `.com` serves a Cloudflare challenge.
const KONACHAN_CONFIG: MoebooruConfig = MoebooruConfig {
    site_id: "konachan",
    site_display: "Konachan",
    api_host: "konachan.com",
    fallback_api_host: Some("konachan.net"),
    canonical_host: "konachan.com",
    artist_search_base: "https://konachan.com/post?tags=",
};

pub static YANDERE_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:https?://)?(?:www\.)?yande\.re/post/show/(\d+)(?:[/?#]|$)").unwrap()
});

pub static KONACHAN_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:https?://)?(?:www\.)?konachan\.(?:com|net)/post/show/(\d+)(?:[/?#]|$)")
        .unwrap()
});

/// Registry entry for Yande.re (see [`crate::site::Site`]).
pub struct YandereSite;

impl Site for YandereSite {
    fn id(&self) -> &'static str {
        YANDERE_CONFIG.site_id
    }

    fn pattern(&self) -> &'static Regex {
        &YANDERE_PATTERN
    }

    fn cache_key(&self, url: &str) -> Option<String> {
        yandere_cache_key(url)
    }

    fn fetch_from_url<'a>(&'a self, url: &'a str) -> SiteFuture<'a, Fetched> {
        Box::pin(
            async move { fetch_from_url_inner(&YANDERE_PATTERN, YANDERE_CONFIG, url, false).await },
        )
    }

    fn fetch_inline_from_url<'a>(&'a self, url: &'a str) -> SiteFuture<'a, Fetched> {
        Box::pin(
            async move { fetch_from_url_inner(&YANDERE_PATTERN, YANDERE_CONFIG, url, true).await },
        )
    }

    fn media_host_suffixes(&self) -> &'static [&'static str] {
        &["yande.re"]
    }
}

/// Registry entry for Konachan (`konachan.com` and `konachan.net`).
pub struct KonachanSite;

impl Site for KonachanSite {
    fn id(&self) -> &'static str {
        KONACHAN_CONFIG.site_id
    }

    fn pattern(&self) -> &'static Regex {
        &KONACHAN_PATTERN
    }

    fn cache_key(&self, url: &str) -> Option<String> {
        konachan_cache_key(url)
    }

    fn fetch_from_url<'a>(&'a self, url: &'a str) -> SiteFuture<'a, Fetched> {
        Box::pin(async move {
            fetch_from_url_inner(&KONACHAN_PATTERN, KONACHAN_CONFIG, url, false).await
        })
    }

    fn fetch_inline_from_url<'a>(&'a self, url: &'a str) -> SiteFuture<'a, Fetched> {
        Box::pin(async move {
            fetch_from_url_inner(&KONACHAN_PATTERN, KONACHAN_CONFIG, url, true).await
        })
    }

    fn media_host_suffixes(&self) -> &'static [&'static str] {
        &["konachan.com", "konachan.net"]
    }
}

pub fn yandere_cache_key(url: &str) -> Option<String> {
    YANDERE_PATTERN
        .captures(url)
        .map(|caps| format!("yandere:{}", &caps[1]))
}

pub fn konachan_cache_key(url: &str) -> Option<String> {
    KONACHAN_PATTERN
        .captures(url)
        .map(|caps| format!("konachan:{}", &caps[1]))
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum MoebooruTagType {
    Name(String),
    Code(u8),
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum MoebooruResponse {
    V2 {
        #[serde(default)]
        posts: Vec<MoebooruPost>,
        #[serde(default)]
        tags: HashMap<String, MoebooruTagType>,
    },
    V1(Vec<MoebooruPost>),
}

#[derive(Debug, Deserialize)]
struct MoebooruPost {
    id: u64,
    #[serde(default)]
    tags: String,
    #[serde(default)]
    source: Option<String>,
    #[serde(default)]
    rating: String,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    file_ext: Option<String>,
    #[serde(default)]
    file_url: Option<String>,
    #[serde(default)]
    jpeg_url: Option<String>,
    #[serde(default)]
    sample_url: Option<String>,
    #[serde(default)]
    preview_url: Option<String>,
}

fn categorize_tags(raw_tags: &str, tag_types: &HashMap<String, MoebooruTagType>) -> BooruTags {
    let mut out = BooruTags::default();
    for tag in split_tags(raw_tags) {
        match tag_types.get(&tag) {
            Some(MoebooruTagType::Code(1 | 5)) => out.artist.push(tag),
            Some(MoebooruTagType::Code(3)) => out.copyright.push(tag),
            Some(MoebooruTagType::Code(4)) => out.character.push(tag),
            Some(MoebooruTagType::Name(name)) => match name.trim().to_ascii_lowercase().as_str() {
                "artist" | "circle" => out.artist.push(tag),
                "copyright" => out.copyright.push(tag),
                "character" => out.character.push(tag),
                _ => out.general.push(tag),
            },
            _ => out.general.push(tag),
        }
    }
    out
}

fn post_to_fetched(
    cfg: MoebooruConfig,
    post: MoebooruPost,
    tag_types: &HashMap<String, MoebooruTagType>,
) -> Result<(Fetched, Vec<bool>), FetchError> {
    if post
        .status
        .as_deref()
        .is_some_and(|s| s.eq_ignore_ascii_case("deleted"))
    {
        return Err(FetchError::NotFound);
    }

    let file_url = post.file_url.as_deref().and_then(normalize_media_url);
    let jpeg_url = post.jpeg_url.as_deref().and_then(normalize_media_url);
    let sample_url = post.sample_url.as_deref().and_then(normalize_media_url);
    let preview_url = post.preview_url.as_deref().and_then(normalize_media_url);

    let primary = file_url
        .as_deref()
        .or(jpeg_url.as_deref())
        .or(sample_url.as_deref())
        .ok_or(FetchError::NotFound)?;

    // Prefer the lossless-resolution JPEG variant before the downscaled sample
    // when the primary file is a massive PNG.
    let fallback = [jpeg_url.as_deref(), sample_url.as_deref()]
        .into_iter()
        .flatten()
        .find(|&candidate| candidate != primary);

    let ext_hint = if file_url.as_deref() == Some(primary) {
        post.file_ext.as_deref()
    } else {
        None
    };

    let mut media = Vec::new();
    let mut webm_flags = Vec::new();
    if let Some((item, is_webm)) =
        media_from_urls(primary, fallback, preview_url.as_deref(), ext_hint)
    {
        media.push(item);
        webm_flags.push(is_webm);
    }

    let booru_post = BooruPost {
        site_id: cfg.site_id,
        site_display: cfg.site_display,
        id: post.id,
        post_url: format!("https://{}/post/show/{}", cfg.canonical_host, post.id),
        artist_search_base: cfg.artist_search_base,
        tags: categorize_tags(&post.tags, tag_types),
        source: post.source,
        rating: post.rating,
        media,
        webm_flags,
    };
    Ok(booru_post.into_fetched())
}

async fn fetch_post_from_host(
    site_id: &'static str,
    host: &str,
    id: u64,
) -> Result<(MoebooruPost, HashMap<String, MoebooruTagType>), FetchError> {
    let url = format!("https://{host}/post.json?api_version=2&include_tags=1&tags=id:{id}");
    let response = booru_get(&url).send().await?;
    if !response.status().is_success() {
        return Err(classify_booru_status(site_id, &response));
    }
    let parsed: MoebooruResponse = parse_booru_json(response, site_id).await?;
    let (posts, tags) = match parsed {
        MoebooruResponse::V2 { posts, tags } => (posts, tags),
        MoebooruResponse::V1(posts) => (posts, HashMap::new()),
    };
    let post = posts.into_iter().next().ok_or(FetchError::NotFound)?;
    Ok((post, tags))
}

async fn fetch_post(
    cfg: MoebooruConfig,
    id: u64,
) -> Result<(MoebooruPost, HashMap<String, MoebooruTagType>), FetchError> {
    match fetch_post_from_host(cfg.site_id, cfg.api_host, id).await {
        Ok(res) => Ok(res),
        Err(err @ FetchError::RiskControl { .. }) => {
            if let Some(fallback_host) = cfg.fallback_api_host {
                log::debug!(
                    "{} primary host {} hit risk control ({err}); trying fallback host {}",
                    cfg.site_id,
                    cfg.api_host,
                    fallback_host
                );
                match fetch_post_from_host(cfg.site_id, fallback_host, id).await {
                    Ok(res) => return Ok(res),
                    // A safe-only mirror hides non-safe posts as empty results;
                    // preserve the primary risk-control error instead of
                    // misreporting an existing post as deleted.
                    Err(FetchError::NotFound) => return Err(err),
                    Err(fallback_err) => return Err(fallback_err),
                }
            }
            Err(err)
        }
        Err(err) => Err(err),
    }
}

async fn fetch_from_url_inner(
    pattern: &Regex,
    cfg: MoebooruConfig,
    url: &str,
    inline: bool,
) -> Result<Fetched, FetchError> {
    let id = pattern
        .captures(url)
        .and_then(|caps| caps.get(1))
        .and_then(|m| m.as_str().parse::<u64>().ok())
        .ok_or(FetchError::NotFound)?;
    let (post, tag_types) = fetch_post(cfg, id).await?;
    let (mut fetched, webm_flags) = post_to_fetched(cfg, post, &tag_types)?;
    let key = format!("{}:{id}", cfg.site_id);
    finalize_media(&mut fetched, &webm_flags, cfg.site_id, &key, inline).await?;
    Ok(fetched)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_response(
        cfg: MoebooruConfig,
        json: serde_json::Value,
    ) -> Result<(Fetched, Vec<bool>), FetchError> {
        let parsed: MoebooruResponse = serde_json::from_value(json).unwrap();
        let (posts, tags) = match parsed {
            MoebooruResponse::V2 { posts, tags } => (posts, tags),
            MoebooruResponse::V1(posts) => (posts, HashMap::new()),
        };
        let post = posts.into_iter().next().ok_or(FetchError::NotFound)?;
        post_to_fetched(cfg, post, &tags)
    }

    #[test]
    fn patterns_and_cache_keys_normalize_yandere_and_konachan() {
        for url in [
            "https://yande.re/post/show/123456",
            "https://yande.re/post/show/123456/some-tag-slug",
            "https://www.yande.re/post/show/123456?from=1",
            "yande.re/post/show/123456",
        ] {
            assert_eq!(
                yandere_cache_key(url).as_deref(),
                Some("yandere:123456"),
                "{url}"
            );
        }
        for url in [
            "https://konachan.com/post/show/345678",
            "https://konachan.net/post/show/345678/some-tag-slug",
            "konachan.net/post/show/345678",
        ] {
            assert_eq!(
                konachan_cache_key(url).as_deref(),
                Some("konachan:345678"),
                "{url}"
            );
        }
        for bad in [
            "https://yande.re/post",
            "https://yande.re/post/show/",
            "https://konachan.com/post?tags=1girl",
            "https://konachan.org/post/show/1",
        ] {
            assert_eq!(yandere_cache_key(bad), None, "{bad}");
            assert_eq!(konachan_cache_key(bad), None, "{bad}");
        }
    }

    #[test]
    fn v2_response_categorizes_string_and_numeric_tag_types_and_prefers_jpeg_fallback() {
        let v2_string_tags = serde_json::json!({
            "posts": [{
                "id": 123456,
                "tags": "1girl genshin_impact furina circle_abc artist_xyz",
                "source": "https://www.pixiv.net/artworks/999",
                "rating": "s",
                "status": "active",
                "file_ext": "png",
                "file_url": "https://files.yande.re/image/aa/yande.re%20123456.png",
                "jpeg_url": "https://files.yande.re/jpeg/aa/yande.re%20123456.jpg",
                "sample_url": "https://files.yande.re/sample/aa/yande.re%20123456.jpg",
                "preview_url": "https://assets.yande.re/data/preview/aa/123456.jpg"
            }],
            "tags": {
                "1girl": "general",
                "genshin_impact": "copyright",
                "furina": "character",
                "circle_abc": "circle",
                "artist_xyz": "artist"
            }
        });
        let (fetched, flags) = parse_response(YANDERE_CONFIG, v2_string_tags).unwrap();
        assert_eq!(fetched.site_id, "yandere");
        assert_eq!(fetched.source_url, "https://yande.re/post/show/123456");
        assert!(!fetched.sensitive);
        assert_eq!(fetched.author, "circle abc, artist xyz");
        assert_eq!(fetched.title, "genshin impact — furina");
        assert!(
            fetched
                .tags
                .starts_with("#genshin_impact #furina #circle_abc #artist_xyz")
        );
        assert_eq!(flags, vec![false]);
        assert_eq!(
            fetched.media[0].url(),
            "https://files.yande.re/image/aa/yande.re%20123456.png"
        );
        assert_eq!(
            fetched.media[0].smaller_url(),
            Some("https://files.yande.re/jpeg/aa/yande.re%20123456.jpg")
        );

        // Numeric tag codes + protocol-relative URLs on Konachan.
        let v2_numeric = serde_json::json!({
            "posts": [{
                "id": 345678,
                "tags": "1girl original solo_artist",
                "rating": "q",
                "file_url": "//konachan.com/image/bb/345678.jpg",
                "jpeg_url": "//konachan.com/image/bb/345678.jpg",
                "sample_url": "//konachan.com/sample/bb/345678.jpg",
                "preview_url": "//konachan.com/data/preview/bb/345678.jpg"
            }],
            "tags": {
                "1girl": 0,
                "original": 3,
                "solo_artist": 1
            }
        });
        let (fetched, _) = parse_response(KONACHAN_CONFIG, v2_numeric).unwrap();
        assert_eq!(fetched.site_id, "konachan");
        assert_eq!(fetched.source_url, "https://konachan.com/post/show/345678");
        assert!(fetched.sensitive);
        assert_eq!(fetched.author, "solo artist");
        assert_eq!(
            fetched.author_url,
            "https://konachan.com/post?tags=solo_artist"
        );
        assert_eq!(
            fetched.media[0].url(),
            "https://konachan.com/image/bb/345678.jpg"
        );
        // Since jpeg_url equals file_url, smaller_url advances to sample_url.
        assert_eq!(
            fetched.media[0].smaller_url(),
            Some("https://konachan.com/sample/bb/345678.jpg")
        );
    }

    #[test]
    fn v1_array_and_deleted_posts_are_handled() {
        let v1 = serde_json::json!([{
            "id": 9,
            "tags": "1girl",
            "rating": "e",
            "file_url": "https://files.yande.re/image/9.jpg"
        }]);
        let (fetched, _) = parse_response(YANDERE_CONFIG, v1).unwrap();
        assert!(fetched.sensitive);
        assert_eq!(fetched.media.len(), 1);

        let deleted = serde_json::json!({
            "posts": [{
                "id": 10,
                "status": "deleted",
                "file_url": "https://files.yande.re/image/10.jpg"
            }],
            "tags": {}
        });
        assert!(matches!(
            parse_response(YANDERE_CONFIG, deleted),
            Err(FetchError::NotFound)
        ));
    }

    #[tokio::test]
    #[ignore = "live network: requires outbound HTTPS to yande.re"]
    async fn live_fetch_yandere_post() {
        let fetched = fetch_from_url_inner(
            &YANDERE_PATTERN,
            YANDERE_CONFIG,
            "https://yande.re/post/show/1274929",
            false,
        )
        .await
        .unwrap();
        assert_eq!(fetched.site_id, "yandere");
        assert!(!fetched.media.is_empty());
        assert!(!fetched.caption.is_empty());
    }

    #[tokio::test]
    #[ignore = "live network: requires outbound HTTPS to konachan.com / konachan.net"]
    async fn live_fetch_konachan_post() {
        match fetch_from_url_inner(
            &KONACHAN_PATTERN,
            KONACHAN_CONFIG,
            "https://konachan.com/post/show/412223",
            false,
        )
        .await
        {
            Ok(fetched) => {
                assert_eq!(fetched.site_id, "konachan");
                assert!(!fetched.media.is_empty());
                assert!(!fetched.caption.is_empty());
            }
            Err(FetchError::RiskControl { .. }) => {
                eprintln!("SKIP (cloudflare challenge): konachan blocked this egress IP");
            }
            Err(err) => panic!("unexpected konachan error: {err:?}"),
        }
    }
}
