//! Download-and-reupload fallback: when Telegram cannot fetch a media URL
//! itself (hotlink protection), the bot downloads the file, shrinks photos
//! that exceed Telegram's limits and uploads the batch via multipart.

use super::input_media::{input_file_for, item_url, media_from};
use super::{
    MediaItemPayload, MediaRef, SendError, Task, classify_to_send_error, retry_delay_seconds,
};
use crate::media_sender::MediaSender;
use crate::photo::{self, PhotoPrep};
use std::sync::LazyLock;
use teloxide::RequestError;
use teloxide::prelude::*;
use teloxide::types::{ChatId, InputFile, InputMedia, MessageId};
use tempfile::NamedTempFile;
use x_media::site::FetchError;

/// How many fallback items may be downloaded and processed at once, across the
/// whole process. A per-batch bound is not a memory bound: `URL_WORKERS` (8)
/// and the queue's workers (4) can each be inside a batch, so a per-batch three
/// allowed two dozen downloads in flight, each buffering a whole photo
/// (up to [`photo::MAX_PHOTO_DOWNLOAD_BYTES`]) before it is processed. This is
/// the only admission control on the media path; the send itself is paced by
/// the rate limiter.
const PREP_CONCURRENCY: usize = 6;
static PREP_SLOTS: LazyLock<tokio::sync::Semaphore> =
    LazyLock::new(|| tokio::sync::Semaphore::new(PREP_CONCURRENCY));

/// Telegram's multipart upload limit for everything that is not a photo:
/// its own docs on `sendVideo`/`sendAnimation`/`sendDocument` say 50 MB
/// (`RequestEntityTooLarge` is "larger than 50 MB"), while photos are the
/// 10 MiB [`photo::MAX_UPLOAD_BYTES`] case. Using the photo cap here refused
/// to even download a 10–50 MB video that Telegram itself would have
/// accepted, and a video has no smaller variant to fall back to — so the
/// post was lost.
pub(super) const MAX_MEDIA_UPLOAD_BYTES: u64 = 50 * 1024 * 1024;

/// Whole-transfer budget for one fallback download. The prep slot (and the
/// non-photo memory reservation) is held while this runs, and the idle window
/// alone lets a server drip one byte every 29 s forever — so this path caps
/// its own transfers well below the in-fetch default: 50 MiB in 300 s needs
/// about 1.4 Mbit/s, and a much slower link is better served by the retry
/// path toward the item's smaller fallback URL than by pinning a slot for
/// ten minutes.
/// ponytail: if slow-link reports show up, move the download out of the prep
/// slot (slot = decode/upload only) instead of raising this again.
const FALLBACK_DOWNLOAD_TOTAL: std::time::Duration = std::time::Duration::from_secs(300);

/// Infers a file extension from magic bytes so Telegram detects the mime type
/// on multipart uploads.
pub(super) fn sniff_ext(bytes: &[u8]) -> &'static str {
    if bytes.starts_with(&[0xFF, 0xD8]) {
        "jpg"
    } else if bytes.starts_with(b"\x89PNG") {
        "png"
    } else if bytes.starts_with(b"RIFF") && bytes.len() >= 12 && &bytes[8..12] == b"WEBP" {
        "webp"
    } else if bytes.starts_with(b"GIF8") {
        "gif"
    } else if bytes.len() >= 12 && &bytes[4..8] == b"ftyp" {
        "mp4"
    } else {
        "bin"
    }
}

#[derive(Debug)]
pub(super) enum FallbackError {
    Retryable {
        delay_seconds: f64,
    },
    Permanent {
        message: String,
    },
    /// The downloaded file exceeds the upload cap; the caller falls back to
    /// the item's smaller URL.
    MediaTooLarge,
}

/// Brings a downloaded photo within Telegram's limits via the pure-Rust
/// chain in [`crate::photo`] (no ffmpeg): dimension cap / upload cap
/// exceeded photos are decoded, downscaled with Lanczos3, PNG bit depth
/// reduced (>24-bit → 24-bit RGB, ≤24-bit untouched) and transcoded to JPEG
/// only if still too big. Anything that cannot be fixed falls back to the
/// item's smaller URL.
///
/// Downloads one media item to a temp file (deleted on drop), returning the
/// file plus the downloaded bytes (photos keep the bytes for
/// [`photo::prepare_photo`] — re-reading the file would double the I/O).
/// Network errors are retryable; size over the upload cap and other download
/// errors are not.
async fn download_to_temp(
    item: &MediaItemPayload,
    media_url: &str,
    key: &str,
    index: usize,
) -> Result<(NamedTempFile, bytes::Bytes), FallbackError> {
    // The caller narrows the media to a source URL before calling (its entry
    // guard rejects a file id), so there is nothing to match on here.
    // Photos are downloaded even over the upload cap so `prepare_photo` can
    // downscale / transcode them, up to their own download cap; videos and
    // animations are refused as soon as the declared size crosses their own
    // (larger) upload cap. The limit is that cap, not `cap + 1`: a file of
    // exactly the cap is admitted (`len > max_bytes` is false), and one byte
    // over is not — the same boundary the size probe this replaced drew.
    let is_photo = matches!(item, MediaItemPayload::Photo { .. });
    let limit = if is_photo {
        photo::MAX_PHOTO_DOWNLOAD_BYTES
    } else {
        MAX_MEDIA_UPLOAD_BYTES
    };
    // A non-photo body is buffered whole and charges the process-wide budget
    // for as long as this function holds it (one 64 MiB unit covers the cap):
    // `PREP_SLOTS` bounds how many are in flight, this bounds what they add
    // up to. Photos charge their own download cap for the same window — their
    // real cost (header probe + decode buffer) is charged again by the
    // prepare step right after, where both are actually held together.
    let _budget = Some(
        photo::reserve_memory(if is_photo {
            photo::MAX_PHOTO_DOWNLOAD_BYTES
        } else {
            MAX_MEDIA_UPLOAD_BYTES
        })
        .await,
    );
    let bytes = match x_media::site::download_media_limited(
        media_url,
        limit,
        FALLBACK_DOWNLOAD_TOTAL,
    )
    .await
    {
        Ok(bytes) => bytes,
        Err(e) => {
            let host = url::Url::parse(media_url)
                .ok()
                .and_then(|u| u.host_str().map(str::to_string));
            return Err(classify_download_error_with_ctx(
                e,
                key,
                index,
                host.as_deref(),
            ));
        }
    };
    let ext = sniff_ext(&bytes);
    let mut file = tempfile::Builder::new()
        .prefix(x_media::TEMP_FILE_PREFIX)
        .suffix(&format!(".{ext}"))
        .tempfile()
        .map_err(|e| FallbackError::Permanent {
            message: format!("temp file failed: {e}"),
        })?;
    // The write runs on a blocking thread: up to 50 MiB of sync disk I/O on
    // an executor thread would stall whatever else that worker runs (six prep
    // tasks could stall six threads at once on a slow volume). A write
    // failure is resource exhaustion far more often than a broken temp
    // dir (ENOSPC / EDQUOT), and that clears on its own — worth an attempt
    // instead of dropping the post on the first try. Creating the file (above)
    // stays permanent: a temp dir that cannot be created at all is a
    // deployment fault that should fail loudly and immediately. `Retryable`
    // carries no message, so the cause is logged here.
    let (written, file, bytes) = tokio::task::spawn_blocking(move || {
        use std::io::Write;
        let written = file.as_file_mut().write_all(&bytes);
        (written, file, bytes)
    })
    .await
    .map_err(|e| FallbackError::Permanent {
        message: format!("upload write worker panicked: {e}"),
    })?;
    written.map_err(|e| {
        log::error!("temp file write failed for [key={key}] item={index}: {e}");
        FallbackError::Retryable {
            delay_seconds: retry_delay_seconds(0),
        }
    })?;
    Ok((file, bytes))
}

/// Which failure class a media download belongs to. Transport errors and
/// server-side hiccups (429/5xx, see `download_media_limited`) are worth
/// another attempt; a 4xx means the media itself is gone or refused, and a
/// retry could only ask the same URL again.
#[cfg(test)]
fn classify_download_error(err: FetchError) -> FallbackError {
    classify_download_error_with_ctx(err, "?", 0, None)
}

fn classify_download_error_with_ctx(
    err: FetchError,
    key: &str,
    index: usize,
    host: Option<&str>,
) -> FallbackError {
    let host_suffix = match host {
        Some(host) => format!(" host={host}"),
        None => String::new(),
    };
    match err {
        FetchError::RateLimited {
            retry_after_secs, ..
        } => {
            log::warn!(
                "retryable media download rate limit for [key={key}] item={index}{host_suffix} (delay={retry_after_secs}s): {}",
                crate::handlers::log_escape(&err.to_string())
            );
            FallbackError::Retryable {
                delay_seconds: retry_after_secs as f64,
            }
        }
        FetchError::Http(_) | FetchError::Transient(_) | FetchError::RiskControl { .. } => {
            let delay_seconds = retry_delay_seconds(0);
            log::warn!(
                "retryable media download error for [key={key}] item={index}{host_suffix} (delay={delay_seconds:.1}s): {}",
                crate::handlers::log_escape(&err.to_string())
            );
            FallbackError::Retryable { delay_seconds }
        }
        FetchError::TooLarge => FallbackError::MediaTooLarge,
        e => FallbackError::Permanent {
            message: format!("download failed: {e}"),
        },
    }
}

/// Builds the media group item from an uploaded file.
fn media_from_file(
    item: &MediaItemPayload,
    path: std::path::PathBuf,
    caption: Option<&str>,
) -> Result<InputMedia, String> {
    media_from(item, InputFile::file(path), caption)
}

/// Builds the media group item from a (smaller) URL.
fn media_from_url(
    item: &MediaItemPayload,
    url: &str,
    caption: Option<&str>,
) -> Result<InputMedia, String> {
    media_from(item, input_file_for(url)?, caption)
}

/// Either an item ready for `sendMediaGroup` / `sendAnimation`, or a file
/// that must go out via `sendDocument` (e.g. a >20:1 aspect-ratio photo).
pub(super) enum PreparedMedia {
    GroupItem(Box<InputMedia>),
    Document(std::path::PathBuf),
}

/// One item prepared for the upload fallback: the ready-to-send media plus
/// the temp file that must stay on disk until the group request completes.
pub(super) struct PreparedItem {
    /// Original position in the batch (concurrent prep completes out of order).
    pub(super) index: usize,
    pub(super) media: PreparedMedia,
    pub(super) keep_alive: Option<NamedTempFile>,
}

/// Runs the memory-budgeted photo downscale/transcode pipeline on a downloaded
/// temp file. Returns `Ok(None)` when the photo must degrade to its smaller
/// fallback URL.
async fn prepare_photo_temp(
    item: &MediaItemPayload,
    file: NamedTempFile,
    bytes: bytes::Bytes,
    index: usize,
    caption: Option<&str>,
) -> Result<Option<PreparedItem>, FallbackError> {
    // Keep the permit inside the blocking closure. If the async future is
    // cancelled while `spawn_blocking` is still decoding, dropping the permit
    // here would undercount the process memory bound until that closure finishes.
    let (bytes, budget_bytes) = tokio::task::spawn_blocking(move || {
        let budget_bytes = photo::prepare_budget_bytes(&bytes);
        (bytes, budget_bytes)
    })
    .await
    .map_err(|e| FallbackError::Permanent {
        message: format!("photo worker panicked: {e}"),
    })?;
    let budget = photo::reserve_memory(budget_bytes).await;
    let prep = tokio::task::spawn_blocking(move || {
        let _budget = budget;
        photo::prepare_photo(file, &bytes)
    })
    .await
    .map_err(|e| FallbackError::Permanent {
        message: format!("photo worker panicked: {e}"),
    })?
    .map_err(|message| FallbackError::Permanent { message })?;
    match prep {
        PhotoPrep::Upload(upload) => {
            let path = upload.path().to_path_buf();
            let media = media_from_file(item, path, caption)
                .map_err(|message| FallbackError::Permanent { message })?;
            Ok(Some(PreparedItem {
                index,
                media: PreparedMedia::GroupItem(Box::new(media)),
                keep_alive: Some(upload),
            }))
        }
        PhotoPrep::SendAsDocument(upload) => {
            let path = upload.path().to_path_buf();
            Ok(Some(PreparedItem {
                index,
                media: PreparedMedia::Document(path),
                keep_alive: Some(upload),
            }))
        }
        PhotoPrep::UseFallback => Ok(None),
    }
}

/// Prepares a fallback URL item using `download_fn` when the host requires
/// site-specific headers that Telegram cannot send itself.
async fn prepare_fallback_item_with<F, Fut>(
    item: MediaItemPayload,
    fallback_url: &str,
    index: usize,
    caption: Option<&str>,
    download_fn: F,
) -> Result<PreparedItem, FallbackError>
where
    F: FnOnce(MediaItemPayload, String) -> Fut,
    Fut: std::future::Future<Output = Result<(NamedTempFile, bytes::Bytes), FallbackError>>,
{
    if !x_media::site::needs_media_headers(fallback_url)
        && !matches!(item, MediaItemPayload::Video { .. })
    {
        let media = media_from_url(&item, fallback_url, caption)
            .map_err(|message| FallbackError::Permanent { message })?;
        return Ok(PreparedItem {
            index,
            media: PreparedMedia::GroupItem(Box::new(media)),
            keep_alive: None,
        });
    }
    let (file, bytes) = match download_fn(item.clone(), fallback_url.to_string()).await {
        Ok(pair) => pair,
        Err(FallbackError::MediaTooLarge) => {
            return Err(FallbackError::Permanent {
                message: "fallback media exceeds Telegram upload limit".into(),
            });
        }
        Err(e) => return Err(e),
    };
    if matches!(item, MediaItemPayload::Photo { .. }) {
        return match prepare_photo_temp(&item, file, bytes, index, caption).await? {
            Some(prepared) => Ok(prepared),
            None => Err(FallbackError::Permanent {
                message: "fallback photo exceeds Telegram limits".into(),
            }),
        };
    }
    let path = file.path().to_path_buf();
    let media = media_from_file(&item, path, caption)
        .map_err(|message| FallbackError::Permanent { message })?;
    Ok(PreparedItem {
        index,
        media: PreparedMedia::GroupItem(Box::new(media)),
        keep_alive: Some(file),
    })
}

async fn prepare_fallback_item(
    item: MediaItemPayload,
    fallback_url: &str,
    index: usize,
    caption: Option<&str>,
    key: &str,
) -> Result<PreparedItem, FallbackError> {
    let key = key.to_string();
    prepare_fallback_item_with(
        item,
        fallback_url,
        index,
        caption,
        move |item, url| async move { download_to_temp(&item, &url, &key, index).await },
    )
    .await
}

/// Downloads / processes one media item for the upload fallback (see
/// [`send_batch_via_upload`]). Local files are uploaded directly; oversized
/// items fall back to their smaller URL; photos are downscaled/transcoded.
pub(super) async fn prepare_upload_item(
    item: MediaItemPayload,
    index: usize,
    caption: Option<&str>,
    key: &str,
) -> Result<PreparedItem, FallbackError> {
    // A file id is already Telegram's copy of an uploaded file: there is no
    // URL to re-fetch, and without this guard `item_url` presents the id as
    // a *path*, which fails at upload time with a confusing open error
    // instead of a classification. Re-upload cannot apply to it.
    if matches!(item.media_ref(), MediaRef::FileId(_)) {
        return Err(FallbackError::Permanent {
            message: "file id reached the upload fallback".into(),
        });
    }
    let media_url = item_url(&item);
    // Locally produced files (ugoira / bsky remux MP4): nothing to download
    // or shrink — upload the file directly. The send is a multipart upload,
    // so the only remaining failure is an upload-cap error, which is
    // permanent (a video cannot be re-encoded here).
    if !super::is_http_url(media_url) {
        let path = std::path::Path::new(media_url);
        let size = tokio::fs::metadata(path)
            .await
            .map_err(|e| FallbackError::Permanent {
                message: format!("local media unavailable: {e}"),
            })?
            .len();
        if size > MAX_MEDIA_UPLOAD_BYTES {
            return Err(FallbackError::Permanent {
                message: "local media exceeds Telegram upload limit".into(),
            });
        }
        let media = media_from_file(&item, path.to_path_buf(), caption)
            .map_err(|message| FallbackError::Permanent { message })?;
        return Ok(PreparedItem {
            index,
            media: PreparedMedia::GroupItem(Box::new(media)),
            keep_alive: None,
        });
    }
    // Whether a file is over the cap is settled by the download itself:
    // `download_media_limited` reads the declared Content-Length before any
    // body byte and aborts with `FetchError::TooLarge`, which arrives here as
    // `FallbackError::MediaTooLarge` — turned into the item's smaller URL by
    // the match below. A separate size probe used to issue a second GET of the
    // same URL for an answer this path already has (and issued it for photos,
    // whose answer was discarded one line later).
    match download_to_temp(&item, media_url, key, index).await {
        Ok((file, bytes)) => {
            if matches!(item, MediaItemPayload::Photo { .. }) {
                // Telegram rejects photos wider+taller than 10000 px combined
                // (PHOTO_INVALID_DIMENSIONS): downscale the downloaded file
                // before uploading; photos that cannot be brought within the
                // limits degrade to the smaller URL. CPU-heavy work runs off
                // the async executor thread.
                match prepare_photo_temp(&item, file, bytes, index, caption).await? {
                    Some(prepared) => Ok(prepared),
                    None => {
                        log::debug!(
                            "photo processing degraded to smaller variant for [key={key}] item={index}"
                        );
                        let url = item.fallback_url().ok_or_else(|| FallbackError::Permanent {
                            message: "photo dimensions exceed Telegram limits and no smaller variant is available"
                                .into(),
                        })?
                        .to_string();
                        prepare_fallback_item(item, &url, index, caption, key).await
                    }
                }
            } else {
                let path = file.path().to_path_buf();
                let media = media_from_file(&item, path, caption)
                    .map_err(|message| FallbackError::Permanent { message })?;
                Ok(PreparedItem {
                    index,
                    media: PreparedMedia::GroupItem(Box::new(media)),
                    keep_alive: Some(file),
                })
            }
        }
        Err(FallbackError::MediaTooLarge) => {
            log::debug!("media exceeded upload cap for [key={key}] item={index}; trying fallback");
            let url = item
                .fallback_url()
                .ok_or_else(|| FallbackError::Permanent {
                    message: "media too large".into(),
                })?
                .to_string();
            prepare_fallback_item(item, &url, index, caption, key).await
        }
        Err(e) => Err(e),
    }
}

/// Download-and-reupload fallback for one media batch. Files over the upload
/// cap are not downloaded/uploaded; the item falls back to its smaller URL
/// (which Telegram fetches itself). Items are prepared concurrently because the
/// downloads are network-bound, under one process-wide bound ([`PREP_SLOTS`] —
/// the URL and queue workers can each be inside a batch, so a per-batch bound
/// would multiply); the batch is then uploaded in its original order. Returns
/// the fallback-error without the task attached; callers wrap it with the
/// updated task state.
pub(super) async fn send_batch_via_upload(
    sender: &dyn MediaSender,
    chat_id: i64,
    reply_to: i64,
    batch: &[MediaItemPayload],
    caption: Option<&str>,
    task: Task,
) -> Result<Vec<Message>, SendError> {
    let key = task
        .source_url()
        .map(crate::handlers::log_key)
        .unwrap_or_else(|| "?".into());
    let mut set = tokio::task::JoinSet::new();
    for (i, item) in batch.iter().enumerate() {
        let item_caption = if i == 0 {
            caption.map(str::to_string)
        } else {
            None
        };
        let item = item.clone();
        let key = key.clone();
        set.spawn(async move {
            let _permit = PREP_SLOTS.acquire().await.expect("upload semaphore closed");
            prepare_upload_item(item, i, item_caption.as_deref(), &key).await
        });
    }
    let mut prepared: Vec<Option<PreparedMedia>> = (0..batch.len()).map(|_| None).collect();
    let mut keep_alive: Vec<NamedTempFile> = Vec::new();
    while let Some(joined) = set.join_next().await {
        let item = match joined {
            Ok(Ok(item)) => item,
            // Dropping the JoinSet aborts the remaining prep tasks; their
            // temp files are cleaned up on drop (short-circuit like before).
            Ok(Err(e)) => return Err(SendError::from_fallback(e, task.clone())),
            Err(e) => {
                return Err(SendError::Permanent {
                    message: format!("upload worker panicked: {e}"),
                    task: Box::new(task),
                });
            }
        };
        let PreparedItem {
            index,
            media,
            keep_alive: file_opt,
        } = item;
        if let Some(file) = file_opt {
            keep_alive.push(file);
        }
        prepared[index] = Some(media);
    }
    let ordered: Vec<(usize, PreparedMedia)> = prepared
        .into_iter()
        .enumerate()
        .map(|(i, m)| (i, m.expect("every upload item was prepared")))
        .collect();
    let result = deliver_prepared_batch(sender, chat_id, reply_to, ordered, caption).await;
    drop(keep_alive);
    match result {
        Ok(messages) => Ok(messages),
        Err(partial) => {
            let mut task = task;
            advance_partial_batch(&mut task, &partial.sent, &partial.sent_indices);
            Err(classify_to_send_error(
                &partial.error,
                task,
                "upload failed",
            ))
        }
    }
}

/// Failure from [`deliver_prepared_batch`] carrying any messages (and their
/// positions inside the batch) that already reached Telegram before the error.
#[derive(Debug)]
struct PartialDeliveryError {
    error: RequestError,
    sent: Vec<Message>,
    sent_indices: Vec<usize>,
}

/// Removes already-delivered items from the current batch and records their
/// message ids on `task` so a queued retry resumes with only the remaining
/// items instead of re-sending documents/albums that already arrived.
fn advance_partial_batch(task: &mut Task, sent: &[Message], sent_indices: &[usize]) {
    if sent_indices.is_empty() {
        return;
    }
    if let Task::SendMediaSequence {
        media_batches,
        batch_index,
        sent_message_ids,
        ..
    } = task
    {
        sent_message_ids.extend(sent.iter().map(|m| m.id.0 as i64));
        if let Some(batch) = media_batches.get_mut(*batch_index) {
            let mut idx = 0usize;
            batch.retain(|_| {
                let keep = !sent_indices.contains(&idx);
                idx += 1;
                keep
            });
            if batch.is_empty() {
                *batch_index += 1;
            }
        }
    }
}

/// Sends a prepared upload batch, splitting any >20:1 document items out of
/// `sendMediaGroup` while keeping the caption on `sent[0]` so
/// `edit_before_forward` targets the captioned message.
async fn deliver_prepared_batch(
    sender: &dyn MediaSender,
    chat_id: i64,
    reply_to: i64,
    ordered: Vec<(usize, PreparedMedia)>,
    caption: Option<&str>,
) -> Result<Vec<Message>, PartialDeliveryError> {
    let first_is_doc = matches!(ordered.first(), Some((_, PreparedMedia::Document(_))));
    let mut group_items = Vec::new();
    let mut group_indices = Vec::new();
    let mut doc_paths = Vec::new();
    for (index, item) in ordered {
        match item {
            PreparedMedia::GroupItem(media) => {
                group_items.push(*media);
                group_indices.push(index);
            }
            PreparedMedia::Document(path) => doc_paths.push((index, path)),
        }
    }

    let chat = ChatId(chat_id);
    let reply = MessageId(reply_to as i32);
    let mut sent = Vec::with_capacity(group_items.len() + doc_paths.len());
    let mut sent_indices = Vec::with_capacity(group_items.len() + doc_paths.len());
    let mut docs = doc_paths.into_iter();

    if first_is_doc && let Some((index, first_doc)) = docs.next() {
        match sender
            .send_document(chat, reply, caption, InputFile::file(first_doc))
            .await
        {
            Ok(message) => {
                sent.push(message);
                sent_indices.push(index);
            }
            Err(error) => {
                return Err(PartialDeliveryError {
                    error,
                    sent,
                    sent_indices,
                });
            }
        }
    }
    if !group_items.is_empty() {
        match sender.send_media_group(chat, reply, group_items).await {
            Ok(messages) => {
                sent.extend(messages);
                sent_indices.extend(group_indices);
            }
            Err(error) => {
                return Err(PartialDeliveryError {
                    error,
                    sent,
                    sent_indices,
                });
            }
        }
    }
    for (index, doc_path) in docs {
        match sender
            .send_document(chat, reply, None, InputFile::file(doc_path))
            .await
        {
            Ok(message) => {
                sent.push(message);
                sent_indices.push(index);
            }
            Err(error) => {
                return Err(PartialDeliveryError {
                    error,
                    sent,
                    sent_indices,
                });
            }
        }
    }
    Ok(sent)
}

#[cfg(test)]
mod download_class_tests {
    use super::*;

    #[test]
    fn download_errors_split_by_whether_a_retry_can_help() {
        // Transport failure and a server-side hiccup: try again.
        assert!(matches!(
            classify_download_error(FetchError::Transient("media status 503".into())),
            FallbackError::Retryable { .. }
        ));
        // The media is gone / the host refuses us: a retry repeats the 4xx.
        assert!(matches!(
            classify_download_error(FetchError::NotFound),
            FallbackError::Permanent { .. }
        ));
        assert!(matches!(
            classify_download_error(FetchError::Blocked),
            FallbackError::Permanent { .. }
        ));
        // Over the cap: degrade to the smaller URL, never retry.
        assert!(matches!(
            classify_download_error(FetchError::TooLarge),
            FallbackError::MediaTooLarge
        ));
    }

    #[test]
    fn rate_limited_media_keeps_the_server_delay() {
        match classify_download_error(FetchError::RateLimited {
            site: "media",
            retry_after_secs: 60,
        }) {
            FallbackError::Retryable { delay_seconds } => assert_eq!(delay_seconds, 60.0),
            _ => panic!("expected retryable rate limit"),
        }
    }

    #[tokio::test]
    async fn a_file_id_item_is_refused_before_any_download() {
        let item = MediaItemPayload::Photo {
            media: MediaRef::FileId("AgACAgIAAx".into()),
            has_spoiler: false,
            fallback_url: None,
        };
        match prepare_upload_item(item, 0, None, "test:1").await {
            Err(FallbackError::Permanent { .. }) => {}
            Err(_) => panic!("expected a permanent classification, got a different error"),
            Ok(_) => panic!("a file id must be refused, not prepared"),
        }
    }

    #[tokio::test]
    async fn oversized_local_media_is_refused_before_upload() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("video.mp4");
        let handle = std::fs::File::create(&file).unwrap();
        handle.set_len(MAX_MEDIA_UPLOAD_BYTES + 1).unwrap();
        drop(handle);
        let item = MediaItemPayload::Video {
            media: MediaRef::Source(file.to_string_lossy().into_owned()),
            has_spoiler: false,
            thumbnail: None,
            fallback_url: None,
        };
        assert!(matches!(
            prepare_upload_item(item, 0, None, "test:1").await,
            Err(FallbackError::Permanent { .. })
        ));
    }

    #[tokio::test]
    async fn hotlink_protected_fallback_url_is_uploaded_instead_of_url_sent() {
        fn tiny_jpeg() -> Vec<u8> {
            let rgb = vec![120u8; 4 * 4 * 3];
            let mut out = Vec::new();
            jpeg_encoder::Encoder::new(&mut out, 90)
                .encode(&rgb, 4, 4, jpeg_encoder::ColorType::Rgb)
                .unwrap();
            out
        }

        let item = MediaItemPayload::Photo {
            media: MediaRef::Source("https://i.pximg.net/img-original/img/1.jpg".into()),
            has_spoiler: false,
            fallback_url: Some("https://i.pximg.net/img-master/img/1_master1200.jpg".into()),
        };

        // 1. Hotlink-protected fallback URL (pximg.net) must be downloaded and
        //    uploaded (keep_alive.is_some() + attach/file InputFile, not URL).
        let prepared = prepare_fallback_item_with(
            item.clone(),
            "https://i.pximg.net/img-master/img/1_master1200.jpg",
            0,
            Some("cap"),
            |_item, _url| async move {
                let bytes = tiny_jpeg();
                let mut file = tempfile::Builder::new()
                    .prefix(x_media::TEMP_FILE_PREFIX)
                    .suffix(".jpg")
                    .tempfile()
                    .unwrap();
                std::io::Write::write_all(file.as_file_mut(), &bytes).unwrap();
                Ok((file, bytes::Bytes::from(bytes)))
            },
        )
        .await
        .expect("hotlink fallback must succeed via local upload");
        assert!(
            prepared.keep_alive.is_some(),
            "pximg.net fallback must upload a local temp file, not hand URL to Telegram"
        );
        let PreparedMedia::GroupItem(ref media) = prepared.media else {
            panic!("expected GroupItem for normal pximg photo");
        };
        let json = serde_json::to_value(media.as_ref()).unwrap();
        assert!(
            !json["media"].as_str().unwrap_or("").starts_with("http"),
            "uploaded fallback must not serialize as remote URL: {json}"
        );

        // 2. Non-hotlink fallback URL (pbs.twimg.com) keeps URL path without downloading.
        let tw_item = MediaItemPayload::Photo {
            media: MediaRef::Source("https://pbs.twimg.com/media/1.jpg?name=orig".into()),
            has_spoiler: false,
            fallback_url: Some("https://pbs.twimg.com/media/1.jpg".into()),
        };
        let tw_prepared = prepare_fallback_item_with(
            tw_item,
            "https://pbs.twimg.com/media/1.jpg",
            0,
            None,
            |_item, _url| async move { panic!("non-hotlink fallback must not download") },
        )
        .await
        .unwrap();
        assert!(tw_prepared.keep_alive.is_none());
        assert!(matches!(
            tw_prepared.media,
            PreparedMedia::GroupItem(ref m)
                if serde_json::to_value(m.as_ref()).unwrap()["media"] == "https://pbs.twimg.com/media/1.jpg"
        ));

        // 3. Fallback download returning MediaTooLarge must map to Permanent,
        //    never escaping as FallbackError::MediaTooLarge.
        let err = match prepare_fallback_item_with(
            item,
            "https://i.pximg.net/img-master/img/1_master1200.jpg",
            0,
            None,
            |_item, _url| async move { Err(FallbackError::MediaTooLarge) },
        )
        .await
        {
            Err(e) => e,
            Ok(_) => panic!("expected Permanent error"),
        };
        assert!(matches!(err, FallbackError::Permanent { .. }));
    }

    #[tokio::test]
    async fn deliver_prepared_batch_routes_extreme_photos_via_send_document() {
        use crate::media_sender::test_support::{MockSender, Outcome};

        let dir = tempfile::tempdir().unwrap();
        let p1 = dir.path().join("doc1.png");
        let p2 = dir.path().join("pic.jpg");
        std::fs::write(&p1, b"png").unwrap();
        std::fs::write(&p2, b"jpg").unwrap();

        // Single >20:1 document item uses send_document with caption (no send_media_group).
        let sender = MockSender::scripted(vec![Outcome::DocumentOk], || {
            teloxide::RequestError::Io(std::io::Error::other("unused").into())
        });
        let sent = deliver_prepared_batch(
            &sender,
            1,
            2,
            vec![(0, PreparedMedia::Document(p1.clone()))],
            Some("hello cap"),
        )
        .await
        .unwrap();
        assert_eq!(sent.len(), 1);
        assert_eq!(sender.calls(), vec!["send_document"]);
        assert_eq!(sender.captions(), vec!["hello cap"]);

        // Mixed [Document, GroupItem]: Document sent first with caption, then group without duplicate caption.
        let group_photo = media_from(
            &MediaItemPayload::Photo {
                media: MediaRef::Source("https://a/b.jpg".into()),
                has_spoiler: false,
                fallback_url: None,
            },
            InputFile::file(p2.clone()),
            None,
        )
        .unwrap();
        let sender = MockSender::scripted(vec![Outcome::DocumentOk, Outcome::GroupOk], || {
            teloxide::RequestError::Io(std::io::Error::other("unused").into())
        });
        deliver_prepared_batch(
            &sender,
            1,
            2,
            vec![
                (0, PreparedMedia::Document(p1.clone())),
                (1, PreparedMedia::GroupItem(Box::new(group_photo))),
            ],
            Some("first cap"),
        )
        .await
        .unwrap();
        assert_eq!(sender.calls(), vec!["send_document", "send_media_group"]);
        assert_eq!(sender.captions(), vec!["first cap"]);

        // Document send error propagates with no partial progress.
        let err_sender = MockSender::scripted(vec![Outcome::DocumentErr], || {
            teloxide::RequestError::Api(teloxide::ApiError::Unknown("Bad Request".into()))
        });
        let partial = deliver_prepared_batch(
            &err_sender,
            1,
            2,
            vec![(0, PreparedMedia::Document(p1.clone()))],
            Some("cap"),
        )
        .await
        .expect_err("document error propagates");
        assert!(partial.sent.is_empty());
        assert!(partial.sent_indices.is_empty());

        // Partial mixed delivery ([Document ok, GroupItem retryable err]):
        // records the sent document and trims it from the retry task so the
        // retry only delivers the remaining group item.
        let group_photo = media_from(
            &MediaItemPayload::Photo {
                media: MediaRef::Source("https://a/b.jpg".into()),
                has_spoiler: false,
                fallback_url: None,
            },
            InputFile::file(p2.clone()),
            None,
        )
        .unwrap();
        let partial_sender =
            MockSender::scripted(vec![Outcome::DocumentOk, Outcome::GroupErr], || {
                teloxide::RequestError::RetryAfter(teloxide::types::Seconds::from_seconds(5))
            });
        let partial = deliver_prepared_batch(
            &partial_sender,
            1,
            2,
            vec![
                (0, PreparedMedia::Document(p1)),
                (1, PreparedMedia::GroupItem(Box::new(group_photo))),
            ],
            Some("first cap"),
        )
        .await
        .expect_err("second call fails");
        assert_eq!(partial.sent.len(), 1);
        assert_eq!(partial.sent_indices, vec![0]);

        let mut task = Task::SendMediaSequence {
            meta: super::super::SendMeta {
                chat_id: 1,
                reply_to_message_id: 2,
                caption: "first cap".into(),
                source_url: "https://x.com/u/status/1".into(),
                edit_before_forward: false,
                forward_channel_id: None,
                notify_chat_id: Some(1),
                notify_message_id: Some(2),
                cache_data: None,
                locale: None,
            },
            media_batches: vec![vec![
                MediaItemPayload::Photo {
                    media: MediaRef::Source("https://a/tall.png".into()),
                    has_spoiler: false,
                    fallback_url: None,
                },
                MediaItemPayload::Photo {
                    media: MediaRef::Source("https://a/b.jpg".into()),
                    has_spoiler: false,
                    fallback_url: None,
                },
            ]],
            batch_index: 0,
            sent_message_ids: vec![],
        };
        advance_partial_batch(&mut task, &partial.sent, &partial.sent_indices);
        match task {
            Task::SendMediaSequence {
                media_batches,
                batch_index,
                sent_message_ids,
                ..
            } => {
                assert_eq!(batch_index, 0);
                assert_eq!(sent_message_ids, vec![MockSender::SENT_ID]);
                assert_eq!(media_batches[0].len(), 1);
                assert_eq!(item_url(&media_batches[0][0]), "https://a/b.jpg");
            }
            other => panic!("expected SendMediaSequence, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn video_fallback_url_downloads_and_uploads_locally() {
        let video_item = MediaItemPayload::Video {
            media: MediaRef::Source("https://video.twimg.com/high.mp4".into()),
            has_spoiler: false,
            thumbnail: None,
            fallback_url: Some("https://video.twimg.com/mid.mp4".into()),
        };
        let prepared = prepare_fallback_item_with(
            video_item,
            "https://video.twimg.com/mid.mp4",
            0,
            Some("cap"),
            |_item, url| async move {
                assert_eq!(url, "https://video.twimg.com/mid.mp4");
                let bytes = b"\x00\x00\x00\x18ftypisom".to_vec();
                let mut file = tempfile::Builder::new()
                    .prefix(x_media::TEMP_FILE_PREFIX)
                    .suffix(".mp4")
                    .tempfile()
                    .unwrap();
                std::io::Write::write_all(file.as_file_mut(), &bytes).unwrap();
                Ok((file, bytes::Bytes::from(bytes)))
            },
        )
        .await
        .expect("video fallback must download and upload locally");
        assert!(
            prepared.keep_alive.is_some(),
            "video fallback must keep local temp file instead of delegating remote URL"
        );
    }
}
