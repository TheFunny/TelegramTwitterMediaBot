//! Payload → Telegram input types: `InputFile` selection (cached file id /
//! URL / local path), the per-kind `InputMedia` builders and the media-group
//! assembly with its caption rule.

use super::{MediaItemPayload, MediaRef, is_http_url};
use teloxide::types::{
    InputFile, InputMedia, InputMediaAnimation, InputMediaDocument, InputMediaPhoto,
    InputMediaVideo, ParseMode,
};

/// The item's media string, whether it is a URL/path or a file id — callers
/// that need the distinction match on [`MediaRef`] themselves.
pub(super) fn item_url(item: &MediaItemPayload) -> &str {
    match item.media_ref() {
        MediaRef::Source(media) | MediaRef::FileId(media) => media,
    }
}

/// Remote http(s) URLs are handed to Telegram to fetch; everything else
/// (e.g. a locally encoded ugoira MP4) is uploaded directly.
pub(super) fn input_file_for(media: &str) -> Result<InputFile, String> {
    if is_http_url(media) {
        let url = url::Url::parse(media).map_err(|e| format!("invalid media URL: {e}"))?;
        Ok(InputFile::url(url))
    } else if !std::path::Path::new(media).exists() {
        // A retried task may reference a temp file the original send's
        // TempDir already cleaned up; fail fast and permanent instead of
        // burning retries on a file that can never come back.
        Err(format!("local media file missing: {media}"))
    } else {
        Ok(InputFile::file(media))
    }
}

impl MediaItemPayload {
    /// The input for a send: a cached file id goes out as `InputFile::file_id`
    /// (no fetch, no upload), URLs go to Telegram, anything else is a local
    /// path (transient upload fallback).
    pub(super) fn input_file(&self) -> Result<InputFile, String> {
        match self.media_ref() {
            MediaRef::FileId(id) => Ok(InputFile::file_id(id.clone().into())),
            MediaRef::Source(media) => input_file_for(media),
        }
    }
}

/// Builds one media-group item around an already-selected file: the per-kind
/// `InputMedia` (same spoiler/caption handling) plus the video's thumbnail,
/// which Telegram takes as a separate upload/URL. The one place that dispatch
/// is written; callers only choose the `InputFile`.
pub(super) fn media_from(
    item: &MediaItemPayload,
    file: InputFile,
    caption: Option<&str>,
) -> Result<InputMedia, String> {
    let media = match item {
        MediaItemPayload::Photo { has_spoiler, .. } => {
            let mut media = InputMediaPhoto::new(file).parse_mode(ParseMode::Html);
            if let Some(caption) = caption {
                media = media.caption(caption);
            }
            if *has_spoiler {
                media = media.spoiler();
            }
            InputMedia::Photo(media)
        }
        MediaItemPayload::Video { has_spoiler, .. } => {
            let mut media = InputMediaVideo::new(file).parse_mode(ParseMode::Html);
            if let Some(caption) = caption {
                media = media.caption(caption);
            }
            if *has_spoiler {
                media = media.spoiler();
            }
            InputMedia::Video(media)
        }
        MediaItemPayload::Animation { has_spoiler, .. } => {
            let mut media = InputMediaAnimation::new(file).parse_mode(ParseMode::Html);
            if let Some(caption) = caption {
                media = media.caption(caption);
            }
            if *has_spoiler {
                media = media.spoiler();
            }
            InputMedia::Animation(media)
        }
        MediaItemPayload::Document { .. } => {
            let mut media = InputMediaDocument::new(file).parse_mode(ParseMode::Html);
            if let Some(caption) = caption {
                media = media.caption(caption);
            }
            InputMedia::Document(media)
        }
    };
    // The thumbnail comes off the item itself — only local multipart files are
    // attached because Telegram Bot API rejects remote HTTP(S) URLs on
    // `InputMediaVideo.thumbnail`.
    match (item.thumbnail_url(), media) {
        (Some(thumb), InputMedia::Video(video)) if !is_http_url(thumb) => {
            Ok(InputMedia::Video(video.thumbnail(input_file_for(thumb)?)))
        }
        (_, media) => Ok(media),
    }
}

/// Builds a media group from payloads; only the first item of the batch gets
/// the caption (Telegram rejects captions on later items).
pub(super) fn build_media_group(
    batch: &[MediaItemPayload],
    caption: Option<&str>,
) -> Result<Vec<InputMedia>, String> {
    batch
        .iter()
        .enumerate()
        .map(|(i, item)| {
            let item_caption = if i == 0 { caption } else { None };
            media_from(item, item.input_file()?, item_caption)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ctx::test_support::photo_item;
    use crate::send::{Delivery, Task};

    #[test]
    fn media_group_converts_animation_items_to_video() {
        let delivery = Delivery {
            chat_id: 1,
            reply_to_message_id: 2,
            edit_before_forward: false,
            forward_channel_id: None,
            notify_chat_id: Some(1),
            notify_message_id: Some(2),
            locale: None,
            ..Delivery::default()
        };
        let task = Task::from_items(
            delivery,
            "https://x.com/u/status/1".into(),
            "cap".into(),
            vec![
                photo_item("https://p/1.jpg", false, false),
                MediaItemPayload::Animation {
                    media: MediaRef::Source("https://v/1.mp4".into()),
                    has_spoiler: true,
                },
            ],
            None,
        );
        let Task::SendMediaSequence { media_batches, .. } = task else {
            panic!("multi-item task must build SendMediaSequence");
        };
        let built = build_media_group(&media_batches[0], Some("cap")).unwrap();
        assert!(
            built.iter().all(|m| !matches!(m, InputMedia::Animation(_))),
            "sendMediaGroup must never contain InputMedia::Animation"
        );
        assert!(matches!(
            &media_batches[0][1],
            MediaItemPayload::Video {
                has_spoiler: true,
                ..
            }
        ));
    }

    #[test]
    fn video_media_omits_remote_http_thumbnail_and_keeps_local_thumbnail() {
        let dir = tempfile::tempdir().unwrap();
        let thumb_path = dir.path().join("thumb.jpg");
        std::fs::write(&thumb_path, b"jpg").unwrap();

        let batch = vec![
            MediaItemPayload::Video {
                media: MediaRef::Source("https://v/1.mp4".into()),
                has_spoiler: false,
                thumbnail: Some("https://pbs.twimg.com/thumb.jpg".into()),
                fallback_url: None,
            },
            MediaItemPayload::Video {
                media: MediaRef::Source("https://v/2.mp4".into()),
                has_spoiler: false,
                thumbnail: Some(thumb_path.to_string_lossy().into_owned()),
                fallback_url: None,
            },
        ];
        let built = build_media_group(&batch, Some("cap")).unwrap();
        match &built[0] {
            InputMedia::Video(v) => assert!(
                v.thumbnail.is_none(),
                "remote HTTP thumbnail must be omitted from InputMediaVideo"
            ),
            other => panic!("expected Video, got {other:?}"),
        }
        assert!(
            matches!(
                &built[1],
                InputMedia::Video(v) if v.thumbnail.is_some()
            ),
            "local file thumbnail should still be attached"
        );
    }

    #[test]
    fn build_media_group_sets_caption_only_on_first_item_and_preserves_spoiler_and_file_id() {
        let batch = vec![
            photo_item("AgAC-file-1", true, true),
            photo_item("https://cdn.example/2.jpg", false, false),
        ];
        let built = build_media_group(&batch, Some("<b>cap</b>")).unwrap();
        match &built[0] {
            InputMedia::Photo(p) => {
                assert_eq!(p.caption.as_deref(), Some("<b>cap</b>"));
                assert_eq!(p.parse_mode, Some(ParseMode::Html));
                assert!(p.has_spoiler);
            }
            other => panic!("expected Photo, got {other:?}"),
        }
        match &built[1] {
            InputMedia::Photo(p) => {
                assert!(p.caption.is_none());
                assert_eq!(p.parse_mode, Some(ParseMode::Html));
                assert!(!p.has_spoiler);
            }
            other => panic!("expected Photo, got {other:?}"),
        }
    }

    #[test]
    fn input_file_for_rejects_invalid_url_and_missing_local_file() {
        assert!(
            input_file_for("http://[bad-url")
                .unwrap_err()
                .contains("invalid media URL")
        );
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("nope.mp4");
        assert!(
            input_file_for(missing.to_str().unwrap())
                .unwrap_err()
                .contains("local media file missing")
        );

        // Video with a missing local thumbnail path also surfaces an error.
        let missing_thumb = dir.path().join("nope_thumb.jpg");
        let video_bad_thumb = MediaItemPayload::Video {
            media: MediaRef::Source("https://v/1.mp4".into()),
            has_spoiler: false,
            thumbnail: Some(missing_thumb.to_string_lossy().into_owned()),
            fallback_url: None,
        };
        assert!(
            build_media_group(&[video_bad_thumb], None)
                .unwrap_err()
                .contains("local media file missing")
        );
    }
}
