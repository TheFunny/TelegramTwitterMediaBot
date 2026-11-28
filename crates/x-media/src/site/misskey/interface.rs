//! Site adapter for misskey.io notes: URL pattern, API fetch and
//! normalization into [`Fetched`] (see [`crate::site::Site`]).

use super::model;
use crate::media::Media;
use crate::site::{FetchError, Fetched, RenderData, Site, SiteFuture};
use html_escape::encode_text;
use regex::Regex;
use std::sync::LazyLock;

const API_URL: &str = "https://misskey.io/api/notes/show";

/// Registry entry for the misskey.io adapter (see [`crate::site::Site`]).
pub struct MisskeySite;

impl Site for MisskeySite {
    fn id(&self) -> &'static str {
        "misskey"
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

pub static PATTERN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(?:https?://)?misskey\.io/notes/([\w.\-~]+)").unwrap());

fn is_webm_mime(mime: &str) -> bool {
    mime.split(';')
        .next()
        .is_some_and(|base| base.trim().eq_ignore_ascii_case("video/webm"))
}

/// Alignment flags (one per `Fetched::media` element) indicating which items
/// originate from `video/webm` DriveFiles.
fn webm_item_flags(note: &model::Note) -> Vec<bool> {
    effective(note)
        .files
        .iter()
        .filter_map(|file| {
            media_from_file(file)
                .map(|_| file.mime_type.starts_with("video/") && is_webm_mime(&file.mime_type))
        })
        .collect()
}

fn strip_webm_for_inline(note: model::Note) -> Fetched {
    let flags = webm_item_flags(&note);
    let mut fetched: Fetched = note.into();
    let mut iter = flags.into_iter();
    fetched.media.retain(|_| !iter.next().unwrap_or(false));
    fetched
}

pub async fn fetch_inline_from_url(url: &str) -> Result<Fetched, FetchError> {
    let caps = PATTERN.captures(url).ok_or(FetchError::NotFound)?;
    let note_id = caps.get(1).ok_or(FetchError::NotFound)?.as_str();
    let note = fetch(note_id).await?;
    Ok(strip_webm_for_inline(note))
}

fn transcode_webm_ffmpeg(
    in_path: &std::path::Path,
    out_path: &std::path::Path,
    extra_video_args: &[&str],
    audio_bitrate: &str,
) -> Result<u64, String> {
    let in_str = in_path.to_string_lossy().into_owned();
    let out_str = out_path.to_string_lossy().into_owned();
    let mut args = vec![
        "-y",
        "-i",
        &in_str,
        "-vf",
        "scale=trunc(iw/2)*2:trunc(ih/2)*2",
        "-c:v",
        "libx264",
        "-pix_fmt",
        "yuv420p",
        "-preset",
        "veryfast",
    ];
    args.extend_from_slice(extra_video_args);
    args.extend_from_slice(&[
        "-c:a",
        "aac",
        "-b:a",
        audio_bitrate,
        "-movflags",
        "+faststart",
        &out_str,
    ]);
    crate::site::run_ffmpeg(&args, std::time::Duration::from_secs(300))?;
    std::fs::metadata(out_path)
        .map(|m| m.len())
        .map_err(|e| format!("misskey mp4 metadata: {e}"))
}

async fn transcode_webm_to_mp4(
    url: &str,
    out_dir: &std::path::Path,
    idx: usize,
) -> Result<std::path::PathBuf, String> {
    let in_file = tempfile::Builder::new()
        .prefix(crate::TEMP_FILE_PREFIX)
        .suffix(".webm")
        .tempfile()
        .map_err(|e| format!("temp webm failed: {e}"))?;
    let mut in_out = tokio::fs::File::from_std(
        in_file
            .as_file()
            .try_clone()
            .map_err(|e| format!("temp webm clone failed: {e}"))?,
    );
    crate::site::download_media_to_file(url, 100 * 1024 * 1024, &mut in_out)
        .await
        .map_err(|e| format!("misskey webm download: {e}"))?;
    drop(in_out);

    let output = out_dir.join(format!("webm_{idx}.mp4"));
    let out_clone = output.clone();
    tokio::task::spawn_blocking(move || {
        let size = transcode_webm_ffmpeg(in_file.path(), &out_clone, &["-crf", "23"], "128k")?;
        if size <= crate::site::MAX_TELEGRAM_VIDEO_BYTES {
            return Ok(out_clone);
        }
        let fit_size = match crate::site::probe_duration_secs_ffmpeg(in_file.path()) {
            Some(duration) if duration > 0.0 => {
                let video_kbps = ((((44 * 1024 * 1024) as f64 * 8.0 / duration) / 1000.0) - 96.0)
                    .clamp(150.0, 15_000.0) as u64;
                let bv = format!("{video_kbps}k");
                let maxrate = format!("{}k", video_kbps * 5 / 4);
                let bufsize = format!("{}k", video_kbps * 2);
                transcode_webm_ffmpeg(
                    in_file.path(),
                    &out_clone,
                    &["-b:v", &bv, "-maxrate", &maxrate, "-bufsize", &bufsize],
                    "96k",
                )?
            }
            _ => transcode_webm_ffmpeg(in_file.path(), &out_clone, &["-crf", "30"], "96k")?,
        };
        if fit_size > crate::site::MAX_TELEGRAM_VIDEO_BYTES {
            return Err("misskey webm mp4 exceeds Telegram 50 MiB upload limit".to_string());
        }
        Ok(out_clone)
    })
    .await
    .map_err(|e| format!("misskey transcode worker panicked: {e}"))?
}

pub async fn fetch_from_url(url: &str) -> Result<Fetched, FetchError> {
    let caps = PATTERN.captures(url).ok_or(FetchError::NotFound)?;
    let note_id = caps.get(1).ok_or(FetchError::NotFound)?.as_str();
    let note = fetch(note_id).await?;
    let flags = webm_item_flags(&note);
    let mut fetched: Fetched = note.into();
    if !flags.iter().any(|&b| b) || crate::site::ffmpeg_missing() {
        return Ok(fetched);
    }

    let key = cache_key(url).unwrap_or_else(|| "?".into());
    let out_dir = tempfile::Builder::new()
        .prefix(crate::TEMP_FILE_PREFIX)
        .tempdir()
        .map_err(|e| FetchError::MediaPrep(format!("misskey webm tempdir: {e}")))?;
    let mut media = Vec::with_capacity(fetched.media.len());
    let mut any_transcoded = false;
    let mut failure: Option<String> = None;

    for (idx, (item, is_webm)) in fetched.media.into_iter().zip(flags).enumerate() {
        if !is_webm {
            media.push(item);
            continue;
        }
        let thumbnail_url = match &item {
            Media::Video { thumbnail_url, .. } => thumbnail_url.clone(),
            _ => String::new(),
        };
        match transcode_webm_to_mp4(item.url(), out_dir.path(), idx).await {
            Ok(mp4_path) => {
                any_transcoded = true;
                media.push(Media::Video {
                    url: mp4_path.to_string_lossy().into_owned(),
                    thumbnail_url,
                    fallback_url: None,
                });
            }
            Err(e) => {
                log::warn!("misskey webm transcode failed for [key={key}]: {e}");
                failure = Some(e);
            }
        }
    }
    if media.is_empty()
        && let Some(reason) = failure
    {
        return Err(FetchError::MediaPrep(format!(
            "misskey webm transcode failed: {reason}"
        )));
    }
    if any_transcoded {
        fetched._keep_alive = Some(std::sync::Arc::new(out_dir));
    }
    fetched.media = media;
    Ok(fetched)
}

/// Cache key for a misskey URL: `"misskey:<note id>"`. The prefix is the
/// site id used for caption-format lookup and link-cache keys.
pub fn cache_key(url: &str) -> Option<String> {
    PATTERN
        .captures(url)
        .map(|caps| format!("misskey:{}", &caps[1]))
}

/// Fetches a note from misskey.io by id. The API answers client failures
/// with HTTP 400 + `{"error":{"code":...}}` (NO_SUCH_NOTE → NotFound);
/// every other non-success status falls through to the shared classes in
/// [`crate::site::status_error`] — persistent 4xx permanent, 429/5xx retried.
pub async fn fetch(note_id: &str) -> Result<model::Note, FetchError> {
    let response = crate::site::CLIENT
        .post(API_URL)
        .json(&serde_json::json!({ "noteId": note_id }))
        .send()
        .await?;
    let status = response.status();
    if !status.is_success() {
        return Err(match status.as_u16() {
            400 => not_found_or_invalid(response).await,
            // The local fallback used to disagree with the center: a misskey
            // 404 came back Transient here and was fetched three more times
            // for a note that is simply gone.
            _ => crate::site::status_error("misskey", &response),
        });
    }
    crate::site::response_json(response, "misskey").await
}

/// Maps a 400 response: NO_SUCH_NOTE is permanent NotFound, any other 400 is
/// a site error (permanent — retrying a rejected request cannot succeed).
async fn not_found_or_invalid(response: reqwest::Response) -> FetchError {
    match crate::site::response_json::<serde_json::Value>(response, "misskey").await {
        Ok(v) if v["error"]["code"] == "NO_SUCH_NOTE" => FetchError::NotFound,
        _ => FetchError::Site {
            site: "misskey",
            error: "note rejected (invalid param or private note)".into(),
        },
    }
}

/// The note whose content matters: a renote shell has no text/files of its
/// own — the embedded renote carries them.
fn effective(note: &model::Note) -> &model::Note {
    match &note.renote {
        Some(renote) if note.files.is_empty() => renote,
        _ => note,
    }
}

impl From<model::Note> for Fetched {
    fn from(note: model::Note) -> Self {
        let note = &note;
        let content = effective(note);
        let url = format!("https://misskey.io/notes/{}", note.id);
        let author = content
            .user
            .name
            .as_deref()
            .filter(|n| !n.is_empty())
            .unwrap_or(&content.user.username)
            .to_string();
        let host = content
            .user
            .host
            .as_deref()
            .map(str::trim)
            .filter(|h| !h.is_empty() && !h.chars().any(|c| c.is_whitespace() || c == '/'));
        let author_url = match host {
            Some(host) => format!("https://misskey.io/@{}@{host}", content.user.username),
            None => format!("https://misskey.io/@{}", content.user.username),
        };
        let cw = content.cw.as_deref().unwrap_or_default();
        // Notes carry hashtags inline in the text (no structured tags array);
        // a CW note gets the marker prefixed so recipients see the spoiler.
        let mut text = cw.to_string();
        if !cw.is_empty() && !text.ends_with(' ') {
            text.push(' ');
        }
        text.push_str(content.text.as_deref().unwrap_or_default().trim());
        let text = text.trim().to_string();

        let caption = crate::site::caption(&url, &author_url, &author, &text);
        let sensitive = content.cw.is_some() || content.files.iter().any(|f| f.is_sensitive);
        let media: Vec<Media> = content.files.iter().filter_map(media_from_file).collect();

        Fetched {
            source_url: url.clone(),
            caption,
            // A note has no title: its text (CW marker included) is content.
            title: String::new(),
            content: text.clone(),
            media,
            sensitive,
            site_id: "misskey",
            render_data: Some(RenderData {
                author: encode_text(&author).into_owned(),
                author_url: author_url.clone(),
                title: String::new(),
                content: encode_text(&text).into_owned(),
                tags: String::new(),
            }),
            _keep_alive: None,
            alias_cache_keys: Vec::new(),
        }
    }
}

/// Maps a Misskey DriveFile to a [`Media`] item; unknown/audio/other types
/// are skipped (twitter's `_ => {}` precedent). GIF must be matched before
/// the generic image arm.
fn media_from_file(file: &model::DriveFile) -> Option<Media> {
    match file.mime_type.as_str() {
        "image/gif" => Some(Media::Animated {
            url: file.url.clone(),
            thumbnail_url: file.thumbnail_url.clone().unwrap_or_default(),
        }),
        mime if mime.starts_with("image/") => Some(Media::Illustration {
            url: file.url.clone(),
            thumbnail_url: file.thumbnail_url.clone(),
            fallback_url: None,
        }),
        mime if mime.starts_with("video/") => Some(Media::Video {
            url: file.url.clone(),
            thumbnail_url: file.thumbnail_url.clone().unwrap_or_default(),
            fallback_url: None,
        }),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn note_json(json: serde_json::Value) -> model::Note {
        serde_json::from_value(json).unwrap()
    }

    fn base_note() -> serde_json::Value {
        serde_json::json!({
            "id": "aotihl10lqrs015s",
            "text": "hello",
            "user": { "name": "ミロン", "username": "donyan47897", "host": null },
            "files": []
        })
    }

    #[test]
    fn pattern_matches_misskey_note_urls() {
        for url in [
            "https://misskey.io/notes/aotihl10lqrs015s",
            "http://misskey.io/notes/aotihl10lqrs015s",
            "misskey.io/notes/aotihl10lqrs015s",
        ] {
            assert!(PATTERN.is_match(url), "{url}");
        }
        for url in [
            "https://misskey.io/",
            "https://misskey.io/@user",
            "https://misskey.io/notes/",
            "https://x.com/user/status/123",
        ] {
            assert!(!PATTERN.is_match(url), "{url}");
        }
    }

    #[test]
    fn cache_key_normalizes_variants() {
        assert_eq!(
            cache_key("https://misskey.io/notes/aotihl10lqrs015s"),
            Some("misskey:aotihl10lqrs015s".to_string())
        );
    }

    #[test]
    fn from_json_image_file() {
        let mut note = base_note();
        note["files"] = serde_json::json!([{
            "type": "image/webp",
            "url": "https://media.misskeyusercontent.jp/io/a.webp",
            "thumbnailUrl": "https://media.misskeyusercontent.jp/io/t.webp",
            "isSensitive": true,
            "name": "pic.webp"
        }]);
        let fetched: Fetched = note_json(note).into();
        assert_eq!(
            fetched.source_url,
            "https://misskey.io/notes/aotihl10lqrs015s"
        );
        assert_eq!(fetched.site_id, "misskey");
        assert_eq!(fetched.title, "");
        assert_eq!(fetched.content, "hello");
        assert!(fetched.sensitive);
        assert_eq!(fetched.media.len(), 1);
        match &fetched.media[0] {
            Media::Illustration {
                url,
                thumbnail_url,
                fallback_url,
            } => {
                assert_eq!(url, "https://media.misskeyusercontent.jp/io/a.webp");
                assert_eq!(
                    thumbnail_url.as_deref(),
                    Some("https://media.misskeyusercontent.jp/io/t.webp")
                );
                assert!(fallback_url.is_none());
            }
            other => panic!("expected illustration, got {other:?}"),
        }
    }

    #[test]
    fn from_json_gif_video_and_skip_audio() {
        let mut note = base_note();
        note["files"] = serde_json::json!([
            { "type": "audio/mpeg", "url": "https://m/a.mp3", "isSensitive": false },
            { "type": "image/gif", "url": "https://m/a.gif", "isSensitive": false },
            { "type": "video/webm", "url": "https://m/a.webm", "isSensitive": false }
        ]);
        let fetched: Fetched = note_json(note).into();
        assert_eq!(fetched.media.len(), 2);
        assert!(
            matches!(&fetched.media[0], Media::Animated { url, .. } if url == "https://m/a.gif")
        );
        assert!(matches!(&fetched.media[1], Media::Video { url, .. } if url == "https://m/a.webm"));
        // No thumbnailUrl → empty string, not a broken URL.
        match &fetched.media[1] {
            Media::Video { thumbnail_url, .. } => assert_eq!(thumbnail_url, ""),
            other => panic!("expected video, got {other:?}"),
        }
        assert!(!fetched.sensitive);
    }

    #[test]
    fn from_json_cw_marks_sensitive_and_prefixes_title() {
        let mut note = base_note();
        note["cw"] = serde_json::json!("spoiler");
        note["text"] = serde_json::json!("body");
        let fetched: Fetched = note_json(note).into();
        assert!(fetched.sensitive);
        assert_eq!(fetched.title, "");
        assert_eq!(fetched.content, "spoiler body");
    }

    #[test]
    fn from_json_author_falls_back_to_username() {
        let mut note = base_note();
        note["user"] = serde_json::json!({ "name": null, "username": "donyan47897", "host": null });
        let fetched: Fetched = note_json(note).into();
        assert!(
            fetched.caption.contains("donyan47897"),
            "{}",
            fetched.caption
        );
        assert!(fetched.caption.contains("https://misskey.io/@donyan47897"));
    }

    #[test]
    fn from_json_renote_uses_embedded_content() {
        let note = serde_json::json!({
            "id": "shell0000000000",
            "text": null,
            "user": { "name": "shell", "username": "shelluser", "host": null },
            "files": [],
            "renote": {
                "id": "inner000000000",
                "text": "inner text",
                "user": { "name": "inner", "username": "inneruser", "host": null },
                "files": [
                    { "type": "image/png", "url": "https://m/i.png", "isSensitive": false }
                ]
            }
        });
        let fetched: Fetched = note_json(note).into();
        assert_eq!(fetched.title, "");
        assert_eq!(fetched.content, "inner text");
        assert_eq!(fetched.media.len(), 1);
        // The source URL still points at the renote shell the user posted.
        assert_eq!(
            fetched.source_url,
            "https://misskey.io/notes/shell0000000000"
        );
    }

    #[test]
    fn caption_layout_matches_bsky() {
        let fetched: Fetched = note_json(base_note()).into();
        assert_eq!(
            fetched.caption,
            "https://misskey.io/notes/aotihl10lqrs015s\n<a href=\"https://misskey.io/@donyan47897\">ミロン</a>: hello"
        );
    }

    #[test]
    fn caption_without_text_has_no_dangling_colon() {
        let mut note = base_note();
        note["text"] = serde_json::json!(null);
        let fetched: Fetched = note_json(note).into();
        assert_eq!(
            fetched.caption,
            "https://misskey.io/notes/aotihl10lqrs015s\n<a href=\"https://misskey.io/@donyan47897\">ミロン</a>"
        );
    }

    #[tokio::test]
    #[ignore = "live network: requires outbound HTTPS to misskey.io"]
    async fn live_fetch_reference_note() {
        let fetched = fetch_from_url("https://misskey.io/notes/aotihl10lqrs015s")
            .await
            .unwrap();
        assert_eq!(fetched.site_id, "misskey");
        assert_eq!(fetched.media.len(), 1);
        assert!(fetched.sensitive);
        assert!(!fetched.caption.is_empty());
    }

    #[test]
    fn federated_author_url_includes_host_while_local_does_not() {
        let mut federated = base_note();
        federated["user"] = serde_json::json!({
            "name": "Fed",
            "username": "alice",
            "host": "mastodon.social"
        });
        let fed_fetched: Fetched = note_json(federated).into();
        assert!(
            fed_fetched
                .caption
                .contains("https://misskey.io/@alice@mastodon.social"),
            "{}",
            fed_fetched.caption
        );

        let local_fetched: Fetched = note_json(base_note()).into();
        assert!(
            local_fetched
                .caption
                .contains("https://misskey.io/@donyan47897\""),
            "{}",
            local_fetched.caption
        );
    }

    #[test]
    fn webm_mime_detection_and_inline_stripping() {
        assert!(is_webm_mime("video/webm"));
        assert!(is_webm_mime("video/webm; codecs=vp9,opus"));
        assert!(is_webm_mime(" VIDEO/WEBM "));
        assert!(!is_webm_mime("video/mp4"));

        let mut note = base_note();
        note["files"] = serde_json::json!([
            { "type": "image/png", "url": "https://m/p.png", "isSensitive": false },
            { "type": "video/webm; codecs=vp9", "url": "https://m/w.webm", "isSensitive": false },
            { "type": "video/mp4", "url": "https://m/v.mp4", "isSensitive": false },
            { "type": "image/gif", "url": "https://m/g.gif", "isSensitive": false }
        ]);
        let inline = strip_webm_for_inline(note_json(note));
        let urls: Vec<&str> = inline.media.iter().map(|m| m.url()).collect();
        assert_eq!(
            urls,
            vec!["https://m/p.png", "https://m/v.mp4", "https://m/g.gif"]
        );
    }
}
