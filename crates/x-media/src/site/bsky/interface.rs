use super::model;
use crate::media::Media;
use crate::site::{FetchError, Fetched, Site, SiteFuture};
use html_escape::encode_text;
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

fn is_hls_media(item: &Media) -> bool {
    matches!(item, Media::Video { url, .. } if url.contains("playlist") || url.ends_with(".m3u8"))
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
    // encode path — the temp file stays alive via `_keep_alive`). On any
    // failure the video item is dropped and the post degrades to its text.
    let mut media = Vec::with_capacity(fetched.media.len());
    // The remux warnings below name the post, not the CDN URL they were
    // working on: the media URL is derived from what the user pasted, and
    // `warn` is a level operators share.
    let key = cache_key(url).unwrap_or_else(|| "?".into());
    // A failed remux is remembered: if it leaves the post with no media at
    // all, returning `Ok` would read as "this post has no media". It is
    // reported as `FetchError::MediaPrep` rather than a transient failure —
    // the download legs already got their own retry in place ([`fetch_hls`]),
    // and the fetch loop's retry would only download every segment again to
    // fail the same way.
    let mut remux_failure: Option<String> = None;
    for item in fetched.media {
        if !is_hls_media(&item) {
            media.push(item);
            continue;
        }
        let url = item.url().to_string();
        match resolve_bsky_video(&url).await {
            Ok(Some((mp4_path, keep_alive))) => {
                let thumbnail_url = match &item {
                    Media::Video { thumbnail_url, .. } => thumbnail_url.clone(),
                    _ => String::new(),
                };
                media.push(Media::Video {
                    url: mp4_path.to_string_lossy().into_owned(),
                    thumbnail_url,
                    fallback_url: None,
                });
                fetched._keep_alive = Some(std::sync::Arc::new(keep_alive));
            }
            // No ffmpeg: a deployment gap, not a bad moment — retrying it
            // would only waste the fetch budget, so the post degrades (and an
            // all-video post reports the media type as unsupported).
            Ok(None) => log::warn!("bsky video remux unavailable for [key={key}]"),
            Err(e) => {
                log::warn!("bsky video remux failed for [key={key}]: {e}");
                remux_failure = Some(e);
            }
        }
    }
    if media.is_empty()
        && let Some(reason) = remux_failure
    {
        return Err(FetchError::MediaPrep(format!(
            "bsky video remux failed: {reason}"
        )));
    }
    fetched.media = media;
    Ok(fetched)
}

/// Cache key for a bsky URL: `"bsky:<handle>/<rkey>"`. The prefix is the
/// site id used for caption-format lookup and link-cache keys.
pub fn cache_key(url: &str) -> Option<String> {
    PATTERN
        .captures(url)
        .map(|caps| format!("bsky:{}/{}", caps[1].to_ascii_lowercase(), &caps[2]))
}

/// Segments fetched (and written) at once while remuxing an HLS video. Small
/// on purpose: a segment can be up to 20 MiB and segments stop downloading as
/// soon as the variant crosses [`MAX_HLS_TS_BYTES`], bounding peak memory.
const SEGMENT_CONCURRENCY: usize = 4;
/// Raw MPEG-TS budget per HLS variant before remuxing to MP4 (headroom for TS
/// packetization overhead over Telegram's 50 MiB upload cap; the final MP4 is
/// checked strictly against [`crate::site::MAX_TELEGRAM_VIDEO_BYTES`]).
const MAX_HLS_TS_BYTES: u64 = 55 * 1024 * 1024;

/// Parses `#EXT-X-STREAM-INF` variants from a master playlist, returning
/// `(bandwidth_bps, resolved_url)` pairs sorted highest-bitrate first.
fn parse_master_variants(master: &str, base_url: &str) -> Result<Vec<(u64, String)>, String> {
    let base = url::Url::parse(base_url).map_err(|e| format!("bsky video variant URL: {e}"))?;
    let mut variants = Vec::new();
    let mut lines = master.lines();
    while let Some(line) = lines.next() {
        if !line.starts_with("#EXT-X-STREAM-INF") {
            continue;
        }
        let bandwidth = line
            .split_once("BANDWIDTH=")
            .and_then(|(_, rest)| rest.split(|c: char| !c.is_ascii_digit()).next())
            .and_then(|n| n.parse::<u64>().ok())
            .unwrap_or(0);
        if let Some(uri) = lines
            .next()
            .map(str::trim)
            .filter(|u| !u.is_empty() && !u.starts_with('#'))
        {
            let resolved = base
                .join(uri)
                .map_err(|e| format!("bsky video variant URL: {e}"))?
                .to_string();
            variants.push((bandwidth, resolved));
        }
    }
    if variants.is_empty() {
        return Err("bsky video master playlist has no variants".to_string());
    }
    variants.sort_by_key(|a| std::cmp::Reverse(a.0));
    Ok(variants)
}

/// Total duration (seconds) declared by `#EXTINF` lines in a media playlist.
fn parse_playlist_duration_secs(variant: &str) -> f64 {
    variant
        .lines()
        .filter_map(|line| line.trim().strip_prefix("#EXTINF:"))
        .filter_map(|rest| rest.split(',').next())
        .filter_map(|secs| secs.trim().parse::<f64>().ok())
        .filter(|secs| secs.is_finite() && *secs > 0.0)
        .sum()
}

fn estimated_variant_bytes(bandwidth_bps: u64, duration_secs: f64) -> Option<u64> {
    if bandwidth_bps == 0 || !duration_secs.is_finite() || duration_secs <= 0.0 {
        return None;
    }
    Some(((bandwidth_bps as f64 / 8.0) * duration_secs) as u64)
}

/// Index into `variants` (sorted descending by bandwidth) of the highest
/// bitrate likely to stay within `max_bytes`, falling back to the lowest
/// bitrate variant if all exceed the estimate.
fn select_starting_variant_index(
    variants: &[(u64, String)],
    duration_secs: f64,
    max_bytes: u64,
) -> usize {
    variants
        .iter()
        .position(
            |(bw, _)| match estimated_variant_bytes(*bw, duration_secs) {
                Some(est) => est <= max_bytes,
                None => true,
            },
        )
        .unwrap_or_else(|| variants.len().saturating_sub(1))
}

/// The ffmpeg concat list for the downloaded segments, **in segment order**.
/// The downloads complete in completion order (`JoinSet`), and ffmpeg would
/// happily concatenate them in whatever order the list holds: an out-of-order
/// list produces a silently scrambled video, not an error.
fn concat_list(files: &mut [(usize, std::path::PathBuf)]) -> String {
    files.sort_by_key(|(i, _)| *i);
    files
        .iter()
        .map(|(_, path)| format!("file '{}'\n", path.to_string_lossy()))
        .collect()
}

/// One HLS fetch (a playlist or a segment) with an in-place retry for a
/// retryable class (transport, 429/5xx). These used to get their retry from the
/// outer fetch loop, which pays for it by replaying the whole post: master
/// playlist, variant playlist and every segment again. A segment failing near
/// the end of a 500-segment video meant downloading the entire thing twice
/// more, so the second attempt belongs on the request that actually failed.
async fn fetch_hls(url: &str, cap: u64) -> Result<bytes::Bytes, String> {
    match crate::site::download_media_limited(url, cap, crate::site::DOWNLOAD_TOTAL_TIMEOUT).await {
        Err(FetchError::RateLimited {
            retry_after_secs, ..
        }) => {
            tokio::time::sleep(std::time::Duration::from_secs(retry_after_secs)).await;
            crate::site::download_media_limited(url, cap, crate::site::DOWNLOAD_TOTAL_TIMEOUT)
                .await
                .map_err(|e| e.to_string())
        }
        Err(FetchError::Http(_) | FetchError::Transient(_)) => {
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            crate::site::download_media_limited(url, cap, crate::site::DOWNLOAD_TOTAL_TIMEOUT)
                .await
                .map_err(|e| e.to_string())
        }
        other => other.map_err(|e| e.to_string()),
    }
}

/// Downloads an HLS playlist (master or media) and remuxes its segments to a
/// single MP4 via ffmpeg within Telegram's 50 MiB limit. Returns the MP4 path
/// plus the temp dir that must stay alive until the file is uploaded.
/// `Ok(None)` when ffmpeg is missing.
///
/// Verified live (2026-08): bsky master playlists carry `#EXT-X-STREAM-INF`
/// variant lines (e.g. `720p/video.m3u8?session_id=…`), and the media
/// playlists are VOD MPEG-TS segments (`videoN.ts?…`) without EXT-X-MAP, so
/// a plain `-f concat -c copy` remux is valid.
async fn resolve_bsky_video(
    playlist_url: &str,
) -> Result<Option<(std::path::PathBuf, tempfile::TempDir)>, String> {
    if crate::site::ffmpeg_missing() {
        return Ok(None);
    }
    let master = fetch_hls(playlist_url, 1_048_576)
        .await
        .map_err(|e| format!("bsky video master playlist: {e}"))?;
    let master = String::from_utf8_lossy(&master);

    let (candidates, mut cached_first) = if master.contains("#EXT-X-STREAM-INF") {
        let variants = parse_master_variants(&master, playlist_url)?;
        let first_url = variants[0].1.clone();
        let first_bytes = fetch_hls(&first_url, 1_048_576)
            .await
            .map_err(|e| format!("bsky video media playlist: {e}"))?;
        let first_text = String::from_utf8_lossy(&first_bytes).into_owned();
        let duration_secs = parse_playlist_duration_secs(&first_text);
        let start_idx = select_starting_variant_index(&variants, duration_secs, MAX_HLS_TS_BYTES);
        let cached = if start_idx == 0 {
            Some(first_text)
        } else {
            log::debug!(
                "bsky skipping {} higher-bitrate variant(s) (duration={duration_secs:.1}s)",
                start_idx
            );
            None
        };
        (variants[start_idx..].to_vec(), cached)
    } else {
        (
            vec![(0, playlist_url.to_string())],
            Some(master.into_owned()),
        )
    };

    for (bandwidth, variant_url) in candidates {
        let variant = match cached_first.take() {
            Some(text) => text,
            None => {
                let bytes = fetch_hls(&variant_url, 1_048_576)
                    .await
                    .map_err(|e| format!("bsky video media playlist: {e}"))?;
                String::from_utf8_lossy(&bytes).into_owned()
            }
        };
        // Segment URIs: non-#, non-empty lines, resolved relative to the playlist.
        let base = url::Url::parse(&variant_url).map_err(|e| format!("bsky playlist URL: {e}"))?;
        let segments: Vec<String> = variant
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
            .map(|l| base.join(l).map(|u| u.to_string()))
            .collect::<Result<_, _>>()
            .map_err(|e| format!("bsky segment URL: {e}"))?;
        if segments.is_empty() {
            return Err("bsky video playlist has no segments".to_string());
        }
        if segments.len() > 500 {
            return Err("bsky video has too many segments".to_string());
        }

        let frames_dir = tempfile::Builder::new()
            .prefix(crate::TEMP_FILE_PREFIX)
            .tempdir()
            .map_err(|e| e.to_string())?;
        let out_dir = tempfile::Builder::new()
            .prefix(crate::TEMP_FILE_PREFIX)
            .tempdir()
            .map_err(|e| e.to_string())?;
        // Segments are fetched concurrently under a small bound, and written with
        // `tokio::fs` (a multi-megabyte `std::fs::write` blocks the executor
        // thread). Serially, a several-hundred-segment video made the user wait
        // for every round trip in turn — the dominant cost of a remux.
        let mut total: u64 = 0;
        let mut written: Vec<(usize, std::path::PathBuf)> = Vec::with_capacity(segments.len());
        let mut next = 0;
        let mut set = tokio::task::JoinSet::new();
        let mut exceeded_budget = false;
        loop {
            while set.len() < SEGMENT_CONCURRENCY && next < segments.len() {
                let i = next;
                next += 1;
                let seg = segments[i].clone();
                let path = frames_dir.path().join(format!("seg_{i:04}.ts"));
                set.spawn(async move {
                    let bytes = fetch_hls(&seg, 20 * 1024 * 1024)
                        .await
                        .map_err(|e| format!("bsky segment {i}: {e}"))?;
                    tokio::fs::write(&path, &bytes)
                        .await
                        .map_err(|e| format!("bsky segment {i}: {e}"))?;
                    Ok::<_, String>((i, bytes.len() as u64, path))
                });
            }
            let Some(joined) = set.join_next().await else {
                break;
            };
            let (i, len, path) =
                joined.map_err(|e| format!("bsky segment task panicked: {e}"))??;
            total += len;
            if total > MAX_HLS_TS_BYTES {
                exceeded_budget = true;
                break;
            }
            written.push((i, path));
        }
        drop(set);
        if exceeded_budget {
            log::debug!("bsky variant (bandwidth={bandwidth}) exceeded TS size cap; trying lower");
            continue;
        }
        let list = concat_list(&mut written);
        let list_path = frames_dir.path().join("list.txt");
        tokio::fs::write(&list_path, &list)
            .await
            .map_err(|e| e.to_string())?;

        let output = out_dir.path().join("video.mp4");
        let list_str = list_path.to_string_lossy().into_owned();
        let output_str = output.to_string_lossy().into_owned();
        tokio::task::spawn_blocking(move || {
            crate::site::run_ffmpeg(
                &[
                    "-y",
                    "-f",
                    "concat",
                    "-safe",
                    "0",
                    "-i",
                    &list_str,
                    "-c",
                    "copy",
                    "-movflags",
                    "+faststart",
                    &output_str,
                ],
                std::time::Duration::from_secs(300),
            )
        })
        .await
        .map_err(|e| format!("bsky remux worker panicked: {e}"))??;
        let out_size = tokio::fs::metadata(&output)
            .await
            .map_err(|e| format!("bsky mp4 metadata: {e}"))?
            .len();
        if out_size <= crate::site::MAX_TELEGRAM_VIDEO_BYTES {
            return Ok(Some((output, out_dir)));
        }
        log::debug!(
            "bsky variant (bandwidth={bandwidth}) remuxed to {out_size} bytes (> 50 MiB); trying lower"
        );
    }
    Err("bsky video exceeds Telegram 50 MiB upload limit".to_string())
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
        let json: serde_json::Value = serde_json::from_str(raw_json).map_err(FetchError::Json)?;
        let json: model::Info = serde_json::from_value(json).map_err(FetchError::Json)?;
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
                                url: image.fullsize,
                                thumbnail_url: Some(image.thumb),
                                fallback_url: None,
                            }));
                        }
                        model::Media::Video {
                            playlist,
                            thumbnail,
                        } => {
                            media.push(Media::Video {
                                url: playlist,
                                thumbnail_url: thumbnail.unwrap_or_default(),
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
        let render_data = Some(crate::site::RenderData {
            author: encode_text(&post.author).into_owned(),
            author_url: author_url.clone(),
            // A post has no title: its text is all content.
            title: String::new(),
            content: encode_text(&post.text).into_owned(),
            tags: String::new(),
        });
        let alias_cache_keys = post
            .author_did
            .as_deref()
            .map(str::to_ascii_lowercase)
            .filter(|did| *did != post.author_id.to_ascii_lowercase())
            .map(|did| vec![format!("bsky:{}/{}", did, post.id)])
            .unwrap_or_default();
        Fetched {
            source_url: url,
            caption: post.caption(),
            title: String::new(),
            content: post.text.clone(),
            media: post.media,
            sensitive: post.sensitive,
            site_id: "bsky",
            render_data,
            _keep_alive: None,
            alias_cache_keys,
        }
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

    /// The downloads finish in completion order; ffmpeg concatenates whatever
    /// order `list.txt` holds, so an unsorted list is a scrambled video rather
    /// than an error.
    #[test]
    fn concat_list_is_in_segment_order() {
        let mut files = vec![
            (2, std::path::PathBuf::from("/t/seg_0002.ts")),
            (0, std::path::PathBuf::from("/t/seg_0000.ts")),
            (1, std::path::PathBuf::from("/t/seg_0001.ts")),
        ];
        assert_eq!(
            concat_list(&mut files),
            "file '/t/seg_0000.ts'\nfile '/t/seg_0001.ts'\nfile '/t/seg_0002.ts'\n"
        );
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
        assert_eq!(post.media[0].thumbnail_url(), Some(""));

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

    #[test]
    fn selects_highest_hls_variant_estimated_under_budget() {
        let master = "\
#EXTM3U
#EXT-X-STREAM-INF:BANDWIDTH=1000000,RESOLUTION=640x360
360p/video.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=8000000,RESOLUTION=1920x1080
1080p/video.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=3500000,RESOLUTION=1280x720
720p/video.m3u8
";
        let variants =
            parse_master_variants(master, "https://video.bsky.app/master/playlist.m3u8").unwrap();
        assert_eq!(variants.len(), 3);
        assert_eq!(variants[0].0, 8_000_000);
        assert_eq!(
            variants[0].1,
            "https://video.bsky.app/master/1080p/video.m3u8"
        );
        assert_eq!(variants[1].0, 3_500_000);
        assert_eq!(variants[2].0, 1_000_000);

        let media = "\
#EXTM3U
#EXTINF:10.5,
seg0.ts
#EXTINF:59.5,
seg1.ts
#EXT-X-ENDLIST
";
        let duration = parse_playlist_duration_secs(media);
        assert!((duration - 70.0).abs() < 1e-6);

        // At 70s under 55 MiB:
        // - 8 Mbps ~= 70 MB (> 55 MiB) -> skip
        // - 3.5 Mbps ~= 30.6 MB (<= 55 MiB) -> pick index 1 (720p)
        assert_eq!(
            select_starting_variant_index(&variants, duration, MAX_HLS_TS_BYTES),
            1
        );

        // Short 10s clip: 8 Mbps ~= 10 MB -> pick index 0 (1080p)
        assert_eq!(
            select_starting_variant_index(&variants, 10.0, MAX_HLS_TS_BYTES),
            0
        );

        // Very long 600s clip: all exceed 55 MiB -> fall back to lowest variant (index 2)
        assert_eq!(
            select_starting_variant_index(&variants, 600.0, MAX_HLS_TS_BYTES),
            2
        );
    }
}
