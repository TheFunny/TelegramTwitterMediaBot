use super::hls::{is_hls_media, resolve_bsky_video};
use super::model;
use crate::media::{Media, MediaSource};
use crate::site::{FetchError, Fetched, PostMeta, Site, SiteFuture};
use regex::Regex;
use std::sync::LazyLock;

/// Registry entry for the bluesky adapter (see [`crate::site::Site`]).
pub struct BskySite;

impl Site for BskySite {
    fn id(&self) -> &'static str {
        "bsky"
    }

    fn pattern(&self) -> &'static Regex {
        &PATTERN
    }

    fn cache_key(&self, url: &str) -> Option<String> {
        cache_key(url)
    }

    fn fetch_from_url<'a>(&'a self, url: &'a str) -> SiteFuture<'a, Fetched> {
        Box::pin(async move { fetch_from_url(url).await })
    }

    fn fetch_inline_from_url<'a>(&'a self, url: &'a str) -> SiteFuture<'a, Fetched> {
        Box::pin(async move { fetch_inline_from_url(url).await })
    }

    fn media_host_suffixes(&self) -> &'static [&'static str] {
        &["bsky.app"]
    }
}

pub static PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:https?://)?bsky\.app/profile/([\w.\-:]+)/post/([\w.\-~]+)").unwrap()
});

async fn fetch_post_raw(url: &str) -> Result<Fetched, FetchError> {
    let caps = PATTERN.captures(url).ok_or(FetchError::NotFound)?;
    let handle = caps
        .get(1)
        .map(|m| m.as_str())
        .ok_or(FetchError::NotFound)?;
    let rkey = caps
        .get(2)
        .map(|m| m.as_str())
        .ok_or(FetchError::NotFound)?;
    let post = fetch(handle, rkey).await?;
    Ok(post.into())
}

/// Inline cache-miss fetch: keep photos, drop HLS playlists without remuxing
/// (inline results cannot serve local MP4 files or HLS playlists).
pub async fn fetch_inline_from_url(url: &str) -> Result<Fetched, FetchError> {
    let mut fetched = fetch_post_raw(url).await?;
    fetched.media.retain(|item| !is_hls_media(item));
    Ok(fetched)
}

pub async fn fetch_from_url(url: &str) -> Result<Fetched, FetchError> {
    let mut fetched = fetch_post_raw(url).await?;
    // bsky video embeds expose only an HLS playlist URL, which Telegram
    // cannot fetch; remux it to a single MP4 (mirrors the pixiv ugoira
    // encode path — the temp dir stays alive via `MediaSource::Local`). On any
    // failure the video item is dropped and the post degrades to remaining
    // media, or returns the failure when no media survives.
    let targets: Vec<bool> = fetched.media.iter().map(is_hls_media).collect();
    if !targets.iter().any(|&b| b) {
        return Ok(fetched);
    }
    let key = cache_key(url).unwrap_or_else(|| "?".into());
    crate::site::transcode_videos_in_place(
        &mut fetched,
        &targets,
        "bsky video remux",
        &key,
        |idx, item_url, out_dir| async move { resolve_bsky_video(&item_url, out_dir.path(), idx).await },
    )
    .await?;
    Ok(fetched)
}

/// Cache key for a bsky URL: `"bsky:<handle>/<rkey>"`. The prefix is the
/// site id used for caption-format lookup and link-cache keys.
pub fn cache_key(url: &str) -> Option<String> {
    PATTERN
        .captures(url)
        .map(|caps| format!("bsky:{}/{}", caps[1].to_ascii_lowercase(), &caps[2]))
}

/// Fetches a post thread by handle or DID (`at://` URIs work for both).
pub async fn fetch(handle: &str, rkey: &str) -> Result<Post, FetchError> {
    let response = crate::site::CLIENT
        .get(API_URL)
        .query(&[
            ("uri", format!("at://{handle}/app.bsky.feed.post/{rkey}")),
            ("depth", "0".to_string()),
        ])
        .send()
        .await?;
    // 404/410 = gone (permanent); 429/5xx = transient and retried by fetch.
    let status = response.status();
    if !status.is_success() {
        return Err(crate::site::status_error("bsky", &response));
    }
    let text = crate::site::response_text(response, "bsky").await?;
    Post::from_json(&text, rkey.to_string())
}

#[derive(Debug)]
pub struct Post {
    id: String,
    author: String,
    author_id: String,
    author_did: Option<String>,
    text: String,
    media: Vec<Media>,
    sensitive: bool,
}

impl Post {
    fn url(&self) -> String {
        format!("{}/post/{}", self.author_url(), self.id)
    }

    fn author_url(&self) -> String {
        format!("https://bsky.app/profile/{}", self.author_id)
    }

    pub fn caption(&self) -> String {
        crate::site::caption(&self.url(), &self.author_url(), &self.author, &self.text)
    }

    pub fn from_json(raw_json: &str, id: String) -> Result<Self, FetchError> {
        let json: model::Info = serde_json::from_str(raw_json).map_err(FetchError::Json)?;
        match json.thread {
            model::Thread::Post { post } => {
                let text = post.record.text;
                let author_id = post.author.handle;
                let author_did = post
                    .author
                    .did
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                let author = post
                    .author
                    .display_name
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(&author_id)
                    .to_string();
                let mut media = vec![];
                if let Some(embed) = post.embed {
                    let embed = match embed {
                        model::Media::RecordWithMedia { media } => *media,
                        other => other,
                    };
                    match embed {
                        model::Media::Images { images } => {
                            media.extend(images.into_iter().map(|image| Media::Illustration {
                                source: MediaSource::remote(image.fullsize),
                                thumbnail_url: Some(image.thumb),
                                fallback_url: None,
                            }));
                        }
                        model::Media::Video {
                            playlist,
                            thumbnail,
                        } => {
                            media.push(Media::Video {
                                source: MediaSource::remote(playlist),
                                thumbnail_url: thumbnail.filter(|s| !s.is_empty()),
                                fallback_url: None,
                            });
                        }
                        model::Media::External
                        | model::Media::Record
                        | model::Media::RecordWithMedia { .. }
                        | model::Media::Other => {}
                    }
                }
                let sensitive = post
                    .labels
                    .iter()
                    .any(|label| SENSITIVE_LABEL.contains(&label.val.as_str()));
                Ok(Post {
                    id,
                    author,
                    author_id,
                    author_did,
                    text,
                    media,
                    sensitive,
                })
            }
            model::Thread::NotFound => Err(FetchError::NotFound),
            model::Thread::Blocked => Err(FetchError::Blocked),
        }
    }
}

impl From<Post> for Fetched {
    fn from(post: Post) -> Self {
        let url = post.url();
        let author_url = post.author_url();
        let caption = post.caption();
        let alias_cache_keys = post
            .author_did
            .as_deref()
            .map(str::to_ascii_lowercase)
            .filter(|did| *did != post.author_id.to_ascii_lowercase())
            .map(|did| vec![format!("bsky:{}/{}", did, post.id)])
            .unwrap_or_default();
        // A post has no title: its text is all content.
        Fetched::from_meta(
            "bsky",
            url,
            caption,
            PostMeta {
                author: post.author,
                author_url,
                title: String::new(),
                content: post.text,
                tags: String::new(),
            },
            post.media,
            post.sensitive,
        )
        .with_alias_keys(alias_cache_keys)
    }
}

const API_URL: &str = "https://public.api.bsky.app/xrpc/app.bsky.feed.getPostThread";
const SENSITIVE_LABEL: [&str; 4] = ["sexual", "nudity", "porn", "graphic-media"];

#[cfg(test)]
mod tests {
    use super::*;

    fn thread_json(post_json: serde_json::Value) -> serde_json::Value {
        serde_json::json!({ "thread": post_json })
    }

    #[test]
    fn pattern_matches_handle_and_did() {
        let cases = [
            (
                "https://bsky.app/profile/user.bsky.social/post/3laoveufjv224",
                "user.bsky.social",
                "3laoveufjv224",
            ),
            (
                "https://bsky.app/profile/did:plc:abc123def/post/3xxxx",
                "did:plc:abc123def",
                "3xxxx",
            ),
        ];
        for (url, handle, rkey) in cases {
            let caps = PATTERN.captures(url).unwrap_or_else(|| panic!("{url}"));
            assert_eq!(caps.get(1).unwrap().as_str(), handle);
            assert_eq!(caps.get(2).unwrap().as_str(), rkey);
        }
    }

    #[test]
    fn pattern_rejects_non_post_urls() {
        for url in [
            "https://bsky.app/profile/user.bsky.social",
            "https://bsky.app/profile/user.bsky.social/posts",
            "https://x.com/user/status/123",
        ] {
            assert!(!PATTERN.is_match(url), "{url}");
        }
    }

    /// A remux failure is a `MediaPrep`, which the fetch loop does not retry:
    /// replaying the post means downloading every HLS segment again, when the
    /// request that failed already got its second attempt in place
    /// ([`fetch_hls`]). The classes below are the ones still retried there.
    #[test]
    fn media_prep_failure_is_not_retried() {
        use crate::site::Site as _;
        assert!(!BskySite.is_retryable(&FetchError::MediaPrep(
            "bsky video remux failed: segment 400: 503".into()
        )));
        assert!(BskySite.is_retryable(&FetchError::Transient("429".into())));
    }

    #[test]
    fn from_json_images_with_missing_defaults() {
        let raw = thread_json(serde_json::json!({
            "$type": "app.bsky.feed.defs#threadViewPost",
            "post": {
                "author": { "handle": "user.bsky.social" },
                "record": { "$type": "app.bsky.feed.post", "text": "hello <world>" },
                "embed": {
                    "$type": "app.bsky.embed.images#view",
                    "images": [
                        { "thumb": "https://cdn.bsky.app/img/thumb", "fullsize": "https://cdn.bsky.app/img/full", "alt": "" }
                    ]
                }
            }
        }));
        let post = Post::from_json(&raw.to_string(), "3xxxx".into()).unwrap();
        let fetched: Fetched = post.into();
        assert_eq!(
            fetched.source_url,
            "https://bsky.app/profile/user.bsky.social/post/3xxxx"
        );
        assert_eq!(fetched.title, "");
        assert_eq!(fetched.content, "hello <world>");
        assert_eq!(fetched.media.len(), 1);
        assert!(!fetched.sensitive);
        // display_name absent -> falls back to handle
        assert!(
            fetched
                .caption
                .contains(">user.bsky.social</a>: hello &lt;world&gt;"),
            "caption: {}",
            fetched.caption
        );
    }

    #[test]
    fn from_json_sensitive_labels() {
        let raw = thread_json(serde_json::json!({
            "$type": "app.bsky.feed.defs#threadViewPost",
            "post": {
                "author": { "handle": "u.bsky.social", "displayName": "U" },
                "record": { "$type": "app.bsky.feed.post", "text": "x" },
                "labels": [{ "val": "porn" }]
            }
        }));
        let post = Post::from_json(&raw.to_string(), "3xxxx".into()).unwrap();
        assert!(post.sensitive);
    }

    #[test]
    fn from_json_blocked_and_not_found() {
        let blocked = thread_json(serde_json::json!({
            "$type": "app.bsky.feed.defs#blockedPost",
            "blocked": true
        }));
        assert!(matches!(
            Post::from_json(&blocked.to_string(), "3xxxx".into()),
            Err(FetchError::Blocked)
        ));

        let not_found = thread_json(serde_json::json!({
            "$type": "app.bsky.feed.defs#notFoundPost",
            "notFound": true
        }));
        assert!(matches!(
            Post::from_json(&not_found.to_string(), "3xxxx".into()),
            Err(FetchError::NotFound)
        ));
    }

    #[test]
    fn from_json_handles_quote_embeds_and_optional_video_thumbnail() {
        // 1. Quote-post only (app.bsky.embed.record#view) -> Ok, no media.
        let quote_only = thread_json(serde_json::json!({
            "$type": "app.bsky.feed.defs#threadViewPost",
            "post": {
                "author": { "handle": "u.bsky.social", "displayName": "U" },
                "record": { "$type": "app.bsky.feed.post", "text": "quoting" },
                "embed": {
                    "$type": "app.bsky.embed.record#view",
                    "record": { "$type": "app.bsky.embed.record#viewRecord" }
                }
            }
        }));
        let post = Post::from_json(&quote_only.to_string(), "3q".into()).unwrap();
        assert!(post.media.is_empty());

        // 2a. Quote-post with images (app.bsky.embed.recordWithMedia#view).
        let quote_with_images = thread_json(serde_json::json!({
            "$type": "app.bsky.feed.defs#threadViewPost",
            "post": {
                "author": { "handle": "u.bsky.social", "displayName": "U" },
                "record": { "$type": "app.bsky.feed.post", "text": "quoting with pics" },
                "embed": {
                    "$type": "app.bsky.embed.recordWithMedia#view",
                    "record": { "record": { "$type": "app.bsky.embed.record#viewRecord" } },
                    "media": {
                        "$type": "app.bsky.embed.images#view",
                        "images": [
                            { "thumb": "https://cdn.bsky.app/img/thumb", "fullsize": "https://cdn.bsky.app/img/full" }
                        ]
                    }
                }
            }
        }));
        let post = Post::from_json(&quote_with_images.to_string(), "3qi".into()).unwrap();
        assert_eq!(post.media.len(), 1);
        assert_eq!(post.media[0].url(), "https://cdn.bsky.app/img/full");

        // 2b. Quote-post with video.
        let quote_with_video = thread_json(serde_json::json!({
            "$type": "app.bsky.feed.defs#threadViewPost",
            "post": {
                "author": { "handle": "u.bsky.social", "displayName": "U" },
                "record": { "$type": "app.bsky.feed.post", "text": "quoting with video" },
                "embed": {
                    "$type": "app.bsky.embed.recordWithMedia#view",
                    "record": {},
                    "media": {
                        "$type": "app.bsky.embed.video#view",
                        "playlist": "https://video.bsky.app/pl.m3u8",
                        "thumbnail": "https://video.bsky.app/thumb.jpg"
                    }
                }
            }
        }));
        let post = Post::from_json(&quote_with_video.to_string(), "3qv".into()).unwrap();
        assert_eq!(post.media.len(), 1);
        assert_eq!(post.media[0].url(), "https://video.bsky.app/pl.m3u8");
        assert_eq!(
            post.media[0].thumbnail_url(),
            Some("https://video.bsky.app/thumb.jpg")
        );

        // 3. Video without thumbnail -> Ok, thumbnail_url == "".
        let video_no_thumb = thread_json(serde_json::json!({
            "$type": "app.bsky.feed.defs#threadViewPost",
            "post": {
                "author": { "handle": "u.bsky.social", "displayName": "U" },
                "record": { "$type": "app.bsky.feed.post", "text": "video" },
                "embed": {
                    "$type": "app.bsky.embed.video#view",
                    "playlist": "https://video.bsky.app/pl.m3u8"
                }
            }
        }));
        let post = Post::from_json(&video_no_thumb.to_string(), "3v".into()).unwrap();
        assert_eq!(post.media.len(), 1);
        assert_eq!(post.media[0].thumbnail_url(), None);

        // 4. Unknown future embed $type -> Ok, no media.
        let unknown_embed = thread_json(serde_json::json!({
            "$type": "app.bsky.feed.defs#threadViewPost",
            "post": {
                "author": { "handle": "u.bsky.social", "displayName": "U" },
                "record": { "$type": "app.bsky.feed.post", "text": "future" },
                "embed": {
                    "$type": "app.bsky.embed.future#view",
                    "anything": 123
                }
            }
        }));
        let post = Post::from_json(&unknown_embed.to_string(), "3f".into()).unwrap();
        assert!(post.media.is_empty());
    }

    /// The one live bsky check: a labelled post with photos — source URL,
    /// caption, media and the sensitive label all survive the parse. This
    /// replaced a second byte-identical live test whose URL is a *text-only*
    /// post, so neither copy pinned any media.
    #[tokio::test]
    #[ignore = "live network: requires outbound HTTPS to public.api.bsky.app"]
    async fn live_fetch_with_photos() {
        let url = "https://bsky.app/profile/fu-futa.bsky.social/post/3laoveufjv224";
        let fetched = fetch_from_url(url).await.unwrap();
        assert_eq!(fetched.source_url, url);
        assert!(!fetched.caption.is_empty());
        assert!(!fetched.media.is_empty(), "expected photos in {url}");
        assert!(fetched.sensitive, "expected a label on {url}");
    }

    #[test]
    fn normalizes_cache_key_handle_case_and_falls_back_missing_display_name() {
        assert_eq!(
            cache_key("https://bsky.app/profile/Alice.Bsky.Social/post/3abc"),
            Some("bsky:alice.bsky.social/3abc".to_string())
        );

        let missing_name = thread_json(serde_json::json!({
            "$type": "app.bsky.feed.defs#threadViewPost",
            "post": {
                "author": { "handle": "alice.bsky.social", "displayName": "   " },
                "record": { "$type": "app.bsky.feed.post", "text": "hi" }
            }
        }));
        let fetched: Fetched = Post::from_json(&missing_name.to_string(), "3abc".into())
            .unwrap()
            .into();
        assert!(
            fetched.caption.contains(">alice.bsky.social</a>"),
            "missing/blank displayName should fall back to handle: {}",
            fetched.caption
        );
        assert!(fetched.alias_cache_keys().is_empty());

        let with_did = thread_json(serde_json::json!({
            "$type": "app.bsky.feed.defs#threadViewPost",
            "post": {
                "author": {
                    "handle": "Alice.Bsky.Social",
                    "did": "did:plc:AbCdEf123",
                    "displayName": "Alice"
                },
                "record": { "$type": "app.bsky.feed.post", "text": "hi" }
            }
        }));
        let fetched: Fetched = Post::from_json(&with_did.to_string(), "3abc".into())
            .unwrap()
            .into();
        assert_eq!(
            fetched.alias_cache_keys(),
            &["bsky:did:plc:abcdef123/3abc".to_string()]
        );
    }
}
