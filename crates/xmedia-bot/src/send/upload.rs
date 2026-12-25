//! Download-and-reupload fallback: when Telegram cannot fetch a media URL
//! itself (hotlink protection), the bot downloads the file, shrinks photos
//! that exceed Telegram's limits and uploads the batch via multipart.

use super::input_media::{input_file_for, item_url, media_from};
use super::{
    MediaItemPayload, MediaRef, OriginalDocItem, SendError, Task, classify_to_send_error,
    retry_delay_seconds,
};
use crate::media_sender::{ForwardOptions, MediaSender};
use crate::photo::{self, PhotoPrep};
use std::sync::LazyLock;
use teloxide::RequestError;
use teloxide::prelude::*;
use teloxide::types::{ChatId, InputFile, InputMedia, InputMediaDocument, MessageId, ParseMode};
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

/// Cumulative file-byte budget for one `sendMediaGroup` multipart upload.
/// Telegram caps the *entire* HTTP POST body at 50 MB (`RequestEntityTooLarge`),
/// not each attachment individually — a 7–10 photo album of 8–10 MiB originals
/// passes every per-photo 10 MiB check yet totals 60–100 MiB and fails with
/// 413. Splitting groups at 45 MiB keeps each request well below both 50 MB
/// decimal and 50 MiB binary limits after multipart framing, JSON metadata,
/// and caption overhead.
pub(super) const MAX_MEDIA_GROUP_UPLOAD_BYTES: u64 = 45 * 1024 * 1024;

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

/// A downloaded fallback item ready for preparation: photos stay in memory
/// under a held memory-budget permit until `photo::prepare_photo` decides
/// whether to write original bytes, transcode, or fall back (avoiding a wasted
/// write for WebP/oversized/unsupported inputs); videos and animations stream
/// directly to a temp file without buffering up to 50 MiB in RAM.
enum DownloadedMedia {
    Photo {
        bytes: bytes::Bytes,
        budget: tokio::sync::OwnedSemaphorePermit,
    },
    Streamed {
        file: NamedTempFile,
        ext: &'static str,
        bytes_written: u64,
    },
}

/// Downloads one fallback media item:
/// - **Photos** buffer in memory (capped at [`photo::MAX_PHOTO_DOWNLOAD_BYTES`])
///   under a held memory reservation so [`prepare_photo_bytes`] can inspect the
///   header before deciding whether and what to write to disk.
/// - **Videos / animations** stream straight to a temp file (capped at
///   [`MAX_MEDIA_UPLOAD_BYTES`]), sniffing the magic header from the first
///   chunk so 50 MiB bodies never occupy RAM or the photo memory budget.
async fn download_media_for_upload(
    item: &MediaItemPayload,
    media_url: &str,
    key: &str,
    index: usize,
) -> Result<DownloadedMedia, FallbackError> {
    let classify = |e: FetchError| {
        let host = url::Url::parse(media_url)
            .ok()
            .and_then(|u| u.host_str().map(str::to_string));
        classify_download_error_with_ctx(e, key, index, host.as_deref())
    };
    if matches!(item, MediaItemPayload::Photo { .. }) {
        let budget = photo::reserve_memory(photo::MAX_PHOTO_DOWNLOAD_BYTES).await;
        let bytes = x_media::site::download_media_limited(
            media_url,
            photo::MAX_PHOTO_DOWNLOAD_BYTES,
            FALLBACK_DOWNLOAD_TOTAL,
        )
        .await
        .map_err(classify)?;
        return Ok(DownloadedMedia::Photo { bytes, budget });
    }

    let file = tokio::task::spawn_blocking(|| {
        tempfile::Builder::new()
            .prefix(x_media::TEMP_FILE_PREFIX)
            .tempfile()
    })
    .await
    .map_err(|e| FallbackError::Permanent {
        message: format!("temp file worker panicked: {e}"),
    })?
    .map_err(|e| FallbackError::Permanent {
        message: format!("temp file failed: {e}"),
    })?;
    let std_file = file
        .as_file()
        .try_clone()
        .map_err(|e| FallbackError::Permanent {
            message: format!("temp file failed: {e}"),
        })?;
    let mut out = tokio::fs::File::from_std(std_file);
    let streamed = x_media::site::download_media_to_file_with_timeout(
        media_url,
        MAX_MEDIA_UPLOAD_BYTES,
        FALLBACK_DOWNLOAD_TOTAL,
        &mut out,
    )
    .await
    .map_err(classify)?;
    drop(out);
    let ext = sniff_ext(streamed.head_bytes());
    Ok(DownloadedMedia::Streamed {
        file,
        ext,
        bytes_written: streamed.bytes_written,
    })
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
        FetchError::Http(_)
        | FetchError::Transient(_)
        | FetchError::RiskControl { .. }
        | FetchError::Io(_) => {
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

/// Builds the media group item from an uploaded file with an explicit sniffed
/// filename extension (used for streamed temp files whose path carries no
/// extension).
fn media_from_streamed_file(
    item: &MediaItemPayload,
    path: std::path::PathBuf,
    ext: &str,
    caption: Option<&str>,
) -> Result<InputMedia, String> {
    media_from(
        item,
        InputFile::file(path).file_name(format!("media.{ext}")),
        caption,
    )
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

/// Either an item ready for `sendMediaGroup` / `sendAnimation` (with the
/// multipart file bytes it contributes toward Telegram's 50 MB request limit;
/// `0` for remote URLs / cached file ids), or a file that must go out via
/// `sendDocument` (e.g. a >20:1 aspect-ratio photo or a `Document` payload).
pub(super) enum PreparedMedia {
    GroupItem {
        media: Box<InputMedia>,
        upload_bytes: u64,
    },
    Document(InputFile),
}

/// Byte size of a locally attached video thumbnail, if any (`0` when absent or
/// a remote URL, which `input_media::media_from` omits).
async fn local_thumbnail_bytes(item: &MediaItemPayload) -> u64 {
    match item.thumbnail_url() {
        Some(thumb) if !super::is_http_url(thumb) => tokio::fs::metadata(thumb)
            .await
            .map(|m| m.len())
            .unwrap_or(0),
        _ => 0,
    }
}

/// One item prepared for the upload fallback: the ready-to-send media plus
/// the temp file that must stay on disk until the group request completes.
pub(super) struct PreparedItem {
    /// Original position in the batch (concurrent prep completes out of order).
    pub(super) index: usize,
    pub(super) media: PreparedMedia,
    pub(super) keep_alive: Option<NamedTempFile>,
}

/// Runs the memory-budgeted photo downscale/transcode pipeline directly on the
/// in-memory downloaded bytes, writing a temp file at most once. Returns
/// `Ok(None)` when the photo must degrade to its smaller fallback URL.
async fn prepare_photo_bytes(
    item: &MediaItemPayload,
    bytes: bytes::Bytes,
    budget: tokio::sync::OwnedSemaphorePermit,
    index: usize,
    caption: Option<&str>,
) -> Result<Option<PreparedItem>, FallbackError> {
    // Single header inspection in memory (microseconds) yields both the memory
    // budget and the execution plan; `prepare_inspected_photo` reuses it
    // without re-parsing headers or re-computing plans.
    let inspected =
        photo::inspect_photo(&bytes).map_err(|message| FallbackError::Permanent { message })?;
    let budget = photo::upgrade_memory_reservation(budget, inspected.budget_bytes()).await;
    // Keep the permit inside the blocking closure. If the async future is
    // cancelled while `spawn_blocking` is still decoding, dropping the permit
    // here would undercount the process memory bound until that closure finishes.
    let (prep, upload_bytes) = tokio::task::spawn_blocking(move || {
        let _budget = budget;
        let prep = photo::prepare_inspected_photo(&bytes, inspected)?;
        let upload_bytes = match &prep {
            PhotoPrep::Upload(file) | PhotoPrep::SendAsDocument(file) => {
                file.as_file().metadata().map(|m| m.len()).unwrap_or(0)
            }
            PhotoPrep::UseFallback => 0,
        };
        Ok::<_, String>((prep, upload_bytes))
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
                media: PreparedMedia::GroupItem {
                    media: Box::new(media),
                    upload_bytes,
                },
                keep_alive: Some(upload),
            }))
        }
        PhotoPrep::SendAsDocument(upload) => {
            let path = upload.path().to_path_buf();
            Ok(Some(PreparedItem {
                index,
                media: PreparedMedia::Document(InputFile::file(path)),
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
    Fut: std::future::Future<Output = Result<DownloadedMedia, FallbackError>>,
{
    if !x_media::site::needs_media_headers(fallback_url)
        && !matches!(item, MediaItemPayload::Video { .. })
    {
        let media = media_from_url(&item, fallback_url, caption)
            .map_err(|message| FallbackError::Permanent { message })?;
        return Ok(PreparedItem {
            index,
            media: PreparedMedia::GroupItem {
                media: Box::new(media),
                upload_bytes: 0,
            },
            keep_alive: None,
        });
    }
    let downloaded = match download_fn(item.clone(), fallback_url.to_string()).await {
        Ok(downloaded) => downloaded,
        Err(FallbackError::MediaTooLarge) => {
            return Err(FallbackError::Permanent {
                message: "fallback media exceeds Telegram upload limit".into(),
            });
        }
        Err(e) => return Err(e),
    };
    match downloaded {
        DownloadedMedia::Photo { bytes, budget } => {
            match prepare_photo_bytes(&item, bytes, budget, index, caption).await? {
                Some(prepared) => Ok(prepared),
                None => Err(FallbackError::Permanent {
                    message: "fallback photo exceeds Telegram limits".into(),
                }),
            }
        }
        DownloadedMedia::Streamed {
            file,
            ext,
            bytes_written,
        } => {
            let path = file.path().to_path_buf();
            let upload_bytes = bytes_written.saturating_add(local_thumbnail_bytes(&item).await);
            let media = media_from_streamed_file(&item, path, ext, caption)
                .map_err(|message| FallbackError::Permanent { message })?;
            Ok(PreparedItem {
                index,
                media: PreparedMedia::GroupItem {
                    media: Box::new(media),
                    upload_bytes,
                },
                keep_alive: Some(file),
            })
        }
    }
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
        move |item, url| async move { download_media_for_upload(&item, &url, &key, index).await },
    )
    .await
}

/// Downloads / processes one media item for the upload fallback (see
/// [`send_batch_via_upload`]). Cached `FileId` items pass straight through
/// (Telegram natively mixes `file_id` and `attach://` uploads inside one
/// `sendMediaGroup`), local files are uploaded directly, oversized items fall
/// back to their smaller URL, and photos are downscaled/transcoded.
pub(super) async fn prepare_upload_item(
    item: MediaItemPayload,
    index: usize,
    caption: Option<&str>,
    key: &str,
) -> Result<PreparedItem, FallbackError> {
    if let MediaRef::FileId(id) = item.media_ref() {
        let file = InputFile::file_id(id.clone().into());
        if matches!(item, MediaItemPayload::Document { .. }) {
            return Ok(PreparedItem {
                index,
                media: PreparedMedia::Document(file),
                keep_alive: None,
            });
        }
        let upload_bytes = local_thumbnail_bytes(&item).await;
        let media = media_from(&item, file, caption)
            .map_err(|message| FallbackError::Permanent { message })?;
        return Ok(PreparedItem {
            index,
            media: PreparedMedia::GroupItem {
                media: Box::new(media),
                upload_bytes,
            },
            keep_alive: None,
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
        if matches!(item, MediaItemPayload::Document { .. }) {
            return Ok(PreparedItem {
                index,
                media: PreparedMedia::Document(InputFile::file(path.to_path_buf())),
                keep_alive: None,
            });
        }
        let upload_bytes = size.saturating_add(local_thumbnail_bytes(&item).await);
        let media = media_from_file(&item, path.to_path_buf(), caption)
            .map_err(|message| FallbackError::Permanent { message })?;
        return Ok(PreparedItem {
            index,
            media: PreparedMedia::GroupItem {
                media: Box::new(media),
                upload_bytes,
            },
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
    match download_media_for_upload(&item, media_url, key, index).await {
        Ok(DownloadedMedia::Photo { bytes, budget }) => {
            // Telegram rejects photos wider+taller than 10000 px combined
            // (PHOTO_INVALID_DIMENSIONS): inspect headers in memory and
            // downscale/transcode before writing a single temp file; photos
            // that cannot be brought within limits degrade to the smaller URL.
            match prepare_photo_bytes(&item, bytes, budget, index, caption).await? {
                Some(prepared) => Ok(prepared),
                None => {
                    log::debug!(
                        "photo processing degraded to smaller variant for [key={key}] item={index}"
                    );
                    let url = item
                        .fallback_url()
                        .ok_or_else(|| FallbackError::Permanent {
                            message: "photo dimensions exceed Telegram limits and no smaller variant is available"
                                .into(),
                        })?
                        .to_string();
                    prepare_fallback_item(item, &url, index, caption, key).await
                }
            }
        }
        Ok(DownloadedMedia::Streamed {
            file,
            ext,
            bytes_written,
        }) => {
            let path = file.path().to_path_buf();
            if matches!(item, MediaItemPayload::Document { .. }) {
                return Ok(PreparedItem {
                    index,
                    media: PreparedMedia::Document(
                        InputFile::file(path).file_name(format!("media.{ext}")),
                    ),
                    keep_alive: Some(file),
                });
            }
            let upload_bytes = bytes_written.saturating_add(local_thumbnail_bytes(&item).await);
            let media = media_from_streamed_file(&item, path, ext, caption)
                .map_err(|message| FallbackError::Permanent { message })?;
            Ok(PreparedItem {
                index,
                media: PreparedMedia::GroupItem {
                    media: Box::new(media),
                    upload_bytes,
                },
                keep_alive: Some(file),
            })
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
) -> Result<Vec<(usize, Message)>, SendError> {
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

/// Failure from [`deliver_prepared_batch`] carrying any `(batch_index, message)`
/// pairs and delivered batch positions that already reached Telegram before the
/// error.
#[derive(Debug)]
struct PartialDeliveryError {
    error: RequestError,
    sent: Vec<(usize, Message)>,
    sent_indices: Vec<usize>,
}

/// Removes already-delivered items from the current batch and records their
/// message ids and [`SentMediaItem`](crate::state::SentMediaItem) snapshots on
/// `task` so a queued retry resumes with only the remaining items without
/// re-sending documents/albums that already arrived or losing forwarding
/// metadata for them.
fn advance_partial_batch(task: &mut Task, sent: &[(usize, Message)], sent_indices: &[usize]) {
    if sent_indices.is_empty() {
        return;
    }
    if let Task::SendMediaSequence {
        meta,
        media_batches,
        batch_index,
        sent_message_ids,
        sent_items,
    } = task
    {
        sent_message_ids.extend(sent.iter().map(|(_, m)| m.id.0 as i64));
        if let Some(batch) = media_batches.get_mut(*batch_index) {
            super::collect_sent_items_indexed(sent, batch, meta.cache_data.as_ref(), sent_items);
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

/// Splits consecutive `sendMediaGroup` items into sub-groups whose cumulative
/// uploaded file bytes stay within `max_bytes`. Each sub-group always takes at
/// least one item (so a single video between `max_bytes` and
/// [`MAX_MEDIA_UPLOAD_BYTES`] still goes out on its own), preserving order and
/// keeping any caption on the first item of the first sub-group.
fn partition_group_by_bytes(
    items: Vec<(usize, InputMedia, u64)>,
    max_bytes: u64,
) -> Vec<(Vec<InputMedia>, Vec<usize>)> {
    let mut chunks = Vec::new();
    let mut cur_items = Vec::new();
    let mut cur_indices = Vec::new();
    let mut cur_bytes: u64 = 0;

    for (index, media, upload_bytes) in items {
        if !cur_items.is_empty() && cur_bytes.saturating_add(upload_bytes) > max_bytes {
            chunks.push((
                std::mem::take(&mut cur_items),
                std::mem::take(&mut cur_indices),
            ));
            cur_bytes = 0;
        }
        cur_bytes = cur_bytes.saturating_add(upload_bytes);
        cur_items.push(media);
        cur_indices.push(index);
    }
    if !cur_items.is_empty() {
        chunks.push((cur_items, cur_indices));
    }
    chunks
}

/// Sends a prepared upload batch, splitting any >20:1 document items out of
/// `sendMediaGroup` and partitioning multipart media groups so no single
/// request exceeds [`MAX_MEDIA_GROUP_UPLOAD_BYTES`], while keeping the caption
/// on `sent[0]` so `edit_before_forward` targets the captioned message. Returns
/// `(batch_index, Message)` pairs in delivery order so callers can map each
/// message back to its original `batch[idx]` item even when documents and
/// albums are interleaved.
async fn deliver_prepared_batch(
    sender: &dyn MediaSender,
    chat_id: i64,
    reply_to: i64,
    ordered: Vec<(usize, PreparedMedia)>,
    caption: Option<&str>,
) -> Result<Vec<(usize, Message)>, PartialDeliveryError> {
    let first_is_doc = matches!(ordered.first(), Some((_, PreparedMedia::Document(_))));
    let mut group_items = Vec::new();
    let mut doc_files = Vec::new();
    for (index, item) in ordered {
        match item {
            PreparedMedia::GroupItem {
                media,
                upload_bytes,
            } => {
                group_items.push((index, *media, upload_bytes));
            }
            PreparedMedia::Document(file) => doc_files.push((index, file)),
        }
    }

    let chat = ChatId(chat_id);
    let reply = Some(MessageId(reply_to as i32));
    let opts = ForwardOptions::default();
    let mut sent = Vec::with_capacity(group_items.len() + doc_files.len());
    let mut sent_indices = Vec::with_capacity(group_items.len() + doc_files.len());
    let mut docs = doc_files.into_iter();

    if first_is_doc && let Some((index, first_doc)) = docs.next() {
        match sender
            .send_document(chat, reply, opts, caption, first_doc)
            .await
        {
            Ok(message) => {
                sent.push((index, message));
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
    let group_chunks = partition_group_by_bytes(group_items, MAX_MEDIA_GROUP_UPLOAD_BYTES);
    if group_chunks.len() > 1 {
        log::debug!(
            "splitting multipart media group chat={chat_id} into {} sub-groups to stay within {}B limit",
            group_chunks.len(),
            MAX_MEDIA_GROUP_UPLOAD_BYTES
        );
    }
    for (chunk_items, chunk_indices) in group_chunks {
        match sender
            .send_media_group(chat, reply, opts, chunk_items)
            .await
        {
            Ok(messages) => {
                sent.extend(chunk_indices.iter().copied().zip(messages));
                sent_indices.extend(chunk_indices);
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
    for (index, doc_file) in docs {
        match sender
            .send_document(chat, reply, opts, None, doc_file)
            .await
        {
            Ok(message) => {
                sent.push((index, message));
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

/// Derives a safe filename for an uploaded lossless original document from its
/// source URL path, falling back to `original_<idx>.<ext>` using the sniffed
/// extension when the URL has no usable basename.
pub(super) fn original_filename(url: &str, ext: &str, idx: usize) -> String {
    let from_url = url::Url::parse(url)
        .ok()
        .and_then(|parsed| {
            parsed
                .path_segments()
                .and_then(|mut segs| segs.next_back().map(str::to_string))
        })
        .map(|seg| {
            seg.chars()
                .filter(|c| !c.is_control() && *c != '/' && *c != '\\')
                .collect::<String>()
        })
        .filter(|s| !s.is_empty() && s != "." && s != "..");
    match from_url {
        Some(name) if name.contains('.') => name,
        Some(stem) => format!("{stem}.{ext}"),
        None => format!("original_{}.{ext}", idx + 1),
    }
}

struct PreparedOriginalDoc {
    index: usize,
    file: NamedTempFile,
    file_name: String,
    bytes_written: u64,
}

async fn download_original_file(
    url: &str,
    key: &str,
    index: usize,
) -> Result<(NamedTempFile, &'static str, u64), FallbackError> {
    let classify = |e: FetchError| {
        let host = url::Url::parse(url)
            .ok()
            .and_then(|u| u.host_str().map(str::to_string));
        classify_download_error_with_ctx(e, key, index, host.as_deref())
    };
    let file = tokio::task::spawn_blocking(|| {
        tempfile::Builder::new()
            .prefix(x_media::TEMP_FILE_PREFIX)
            .tempfile()
    })
    .await
    .map_err(|e| FallbackError::Permanent {
        message: format!("temp file worker panicked: {e}"),
    })?
    .map_err(|e| FallbackError::Permanent {
        message: format!("temp file failed: {e}"),
    })?;
    let std_file = file
        .as_file()
        .try_clone()
        .map_err(|e| FallbackError::Permanent {
            message: format!("temp file failed: {e}"),
        })?;
    let mut out = tokio::fs::File::from_std(std_file);
    let streamed = x_media::site::download_media_to_file_with_timeout(
        url,
        MAX_MEDIA_UPLOAD_BYTES,
        FALLBACK_DOWNLOAD_TOTAL,
        &mut out,
    )
    .await
    .map_err(classify)?;
    drop(out);
    let ext = sniff_ext(streamed.head_bytes());
    Ok((file, ext, streamed.bytes_written))
}

async fn prepare_original_doc(
    item: OriginalDocItem,
    index: usize,
    key: &str,
) -> Result<PreparedOriginalDoc, FallbackError> {
    match download_original_file(&item.url, key, index).await {
        Ok((file, ext, bytes_written)) => Ok(PreparedOriginalDoc {
            index,
            file,
            file_name: original_filename(&item.url, ext, index),
            bytes_written,
        }),
        Err(FallbackError::MediaTooLarge) => {
            let Some(fallback) = item.fallback_url.as_deref() else {
                return Err(FallbackError::Permanent {
                    message: "original file exceeds Telegram 50 MiB document upload limit".into(),
                });
            };
            log::debug!(
                "original file exceeded 50 MiB for [key={key}] item={index}; trying fallback"
            );
            let (file, ext, bytes_written) = download_original_file(fallback, key, index)
                .await
                .map_err(|err| match err {
                    FallbackError::MediaTooLarge => FallbackError::Permanent {
                        message: "fallback original file exceeds Telegram 50 MiB limit".into(),
                    },
                    other => other,
                })?;
            Ok(PreparedOriginalDoc {
                index,
                file,
                file_name: original_filename(fallback, ext, index),
                bytes_written,
            })
        }
        Err(err) => Err(err),
    }
}

/// Streams a batch of lossless original photos (bypassing photo compression)
/// and delivers them as `Document` messages/albums under
/// [`MAX_MEDIA_GROUP_UPLOAD_BYTES`]. Returns the count of delivered items on
/// success, or `(delivered_so_far, SendError)` on failure so the caller can
/// advance `item_offset` without duplicating already-sent files.
pub(super) async fn forward_originals_batch(
    sender: &dyn MediaSender,
    to_chat_id: i64,
    opts: ForwardOptions,
    batch: &[OriginalDocItem],
    caption: Option<&str>,
    key: &str,
    build_resume_task: impl Fn(usize) -> Task,
) -> Result<usize, SendError> {
    let mut set = tokio::task::JoinSet::new();
    for (i, item) in batch.iter().enumerate() {
        let item = item.clone();
        let key = key.to_string();
        set.spawn(async move {
            let _permit = PREP_SLOTS.acquire().await.expect("upload semaphore closed");
            prepare_original_doc(item, i, &key).await
        });
    }
    let mut prepared: Vec<Option<PreparedOriginalDoc>> = (0..batch.len()).map(|_| None).collect();
    while let Some(joined) = set.join_next().await {
        let doc = match joined {
            Ok(Ok(doc)) => doc,
            Ok(Err(err)) => return Err(SendError::from_fallback(err, build_resume_task(0))),
            Err(e) => {
                return Err(SendError::Permanent {
                    message: format!("original upload worker panicked: {e}"),
                    task: Box::new(build_resume_task(0)),
                });
            }
        };
        let idx = doc.index;
        prepared[idx] = Some(doc);
    }
    let docs: Vec<PreparedOriginalDoc> = prepared
        .into_iter()
        .map(|d| d.expect("every original doc was prepared"))
        .collect();

    // Partition into sub-groups staying under Telegram's 50 MB total multipart cap.
    let mut partitions: Vec<Vec<PreparedOriginalDoc>> = Vec::new();
    let mut current: Vec<PreparedOriginalDoc> = Vec::new();
    let mut current_bytes: u64 = 0;
    for doc in docs {
        if !current.is_empty()
            && current_bytes.saturating_add(doc.bytes_written) > MAX_MEDIA_GROUP_UPLOAD_BYTES
        {
            partitions.push(std::mem::take(&mut current));
            current_bytes = 0;
        }
        current_bytes = current_bytes.saturating_add(doc.bytes_written);
        current.push(doc);
    }
    if !current.is_empty() {
        partitions.push(current);
    }

    let chat = ChatId(to_chat_id);
    let mut delivered = 0usize;
    let mut caption_pending = caption.filter(|c| !c.is_empty());
    for part in partitions {
        let count = part.len();
        let part_caption = caption_pending.take();
        if count == 1 {
            let doc = &part[0];
            let file = InputFile::file(doc.file.path()).file_name(doc.file_name.clone());
            if let Err(err) = sender
                .send_document(chat, None, opts, part_caption, file)
                .await
            {
                return Err(classify_to_send_error(
                    &err,
                    build_resume_task(delivered),
                    "original document upload failed",
                ));
            }
        } else {
            // In Telegram document albums, placing the caption on the last item
            // renders it cleanly underneath the whole album.
            let last_idx = count - 1;
            let media: Vec<InputMedia> = part
                .iter()
                .enumerate()
                .map(|(i, doc)| {
                    let file = InputFile::file(doc.file.path()).file_name(doc.file_name.clone());
                    let mut doc_media = InputMediaDocument::new(file).parse_mode(ParseMode::Html);
                    if i == last_idx
                        && let Some(cap) = part_caption
                    {
                        doc_media = doc_media.caption(cap);
                    }
                    InputMedia::Document(doc_media)
                })
                .collect();
            if let Err(err) = sender.send_media_group(chat, None, opts, media).await {
                return Err(classify_to_send_error(
                    &err,
                    build_resume_task(delivered),
                    "original document album upload failed",
                ));
            }
        }
        delivered += count;
    }
    Ok(delivered)
}

#[cfg(test)]
mod tests {
    use super::super::fixtures::default_meta;
    use super::*;
    use crate::ctx::test_support::{api_error, photo_item};
    use crate::media_sender::test_support::{MockSender, Outcome};

    #[test]
    fn sniff_ext_detects_formats() {
        assert_eq!(sniff_ext(&[0xFF, 0xD8, 0xFF, 0xE0]), "jpg");
        assert_eq!(sniff_ext(b"\x89PNG\r\n\x1a\n"), "png");
        assert_eq!(sniff_ext(b"RIFF\x00\x00\x00\x00WEBPVP8 "), "webp");
        assert_eq!(sniff_ext(b"GIF89a"), "gif");
        assert_eq!(sniff_ext(b"\x00\x00\x00\x18ftypisom"), "mp4");
        assert_eq!(sniff_ext(b"something else"), "bin");
    }

    #[test]
    fn original_filename_preserves_basename_and_falls_back_cleanly() {
        assert_eq!(
            original_filename(
                "https://i.pximg.net/img-original/img/2026/01/01/12345_p0.png",
                "png",
                0
            ),
            "12345_p0.png"
        );
        assert_eq!(
            original_filename(
                "https://pbs.twimg.com/media/ABC123?format=png&name=orig",
                "png",
                0
            ),
            "ABC123.png"
        );
        assert_eq!(
            original_filename("https://example.com/", "jpg", 2),
            "original_3.jpg"
        );
    }

    #[test]
    fn download_errors_split_by_whether_a_retry_can_help() {
        // Transport failure, disk write failure, and a server-side hiccup: try again.
        assert!(matches!(
            classify_download_error(FetchError::Transient("media status 503".into())),
            FallbackError::Retryable { .. }
        ));
        assert!(matches!(
            classify_download_error(FetchError::Io(std::io::Error::other("enospc"))),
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
    async fn file_id_items_pass_through_prepare_upload_item_preserving_kind_caption_and_spoiler() {
        // Photo with spoiler + caption -> GroupItem, upload_bytes = 0, no temp file.
        let photo = photo_item("AgACAgIAAx", true, true);
        let prepared = prepare_upload_item(photo, 2, Some("<b>cap</b>"), "test:1")
            .await
            .expect("photo file_id must pass through");
        assert_eq!(prepared.index, 2);
        assert!(prepared.keep_alive.is_none());
        match prepared.media {
            PreparedMedia::GroupItem {
                media,
                upload_bytes,
            } => {
                assert_eq!(upload_bytes, 0);
                match *media {
                    InputMedia::Photo(p) => {
                        assert!(p.has_spoiler);
                        assert_eq!(p.caption.as_deref(), Some("<b>cap</b>"));
                        assert_eq!(p.parse_mode, Some(ParseMode::Html));
                        assert_eq!(
                            serde_json::to_value(&p.media).unwrap().as_str(),
                            Some("AgACAgIAAx")
                        );
                    }
                    other => panic!("expected InputMedia::Photo, got {other:?}"),
                }
            }
            PreparedMedia::Document(_) => panic!("expected GroupItem for Photo"),
        }

        // Video with local thumbnail -> GroupItem preserving spoiler & local thumb size.
        let dir = tempfile::tempdir().unwrap();
        let thumb = dir.path().join("thumb.jpg");
        std::fs::write(&thumb, b"12345").unwrap();
        let video = MediaItemPayload::Video {
            media: MediaRef::FileId("BAAC-video".into()),
            has_spoiler: true,
            thumbnail: Some(thumb.to_string_lossy().into_owned()),
            fallback_url: None,
        };
        let prepared = prepare_upload_item(video, 1, None, "test:1")
            .await
            .expect("video file_id must pass through");
        assert!(prepared.keep_alive.is_none());
        match prepared.media {
            PreparedMedia::GroupItem {
                media,
                upload_bytes,
            } => {
                assert_eq!(upload_bytes, 5);
                match *media {
                    InputMedia::Video(v) => {
                        assert!(v.has_spoiler);
                        assert!(v.caption.is_none());
                        assert!(v.thumbnail.is_some());
                        assert_eq!(
                            serde_json::to_value(&v.media).unwrap().as_str(),
                            Some("BAAC-video")
                        );
                    }
                    other => panic!("expected InputMedia::Video, got {other:?}"),
                }
            }
            PreparedMedia::Document(_) => panic!("expected GroupItem for Video"),
        }

        // Animation -> GroupItem preserving caption & spoiler.
        let anim = MediaItemPayload::Animation {
            media: MediaRef::FileId("CgAC-anim".into()),
            has_spoiler: true,
        };
        let prepared = prepare_upload_item(anim, 0, Some("gif cap"), "test:1")
            .await
            .expect("animation file_id must pass through");
        assert!(prepared.keep_alive.is_none());
        match prepared.media {
            PreparedMedia::GroupItem {
                media,
                upload_bytes,
            } => {
                assert_eq!(upload_bytes, 0);
                match *media {
                    InputMedia::Animation(a) => {
                        assert!(a.has_spoiler);
                        assert_eq!(a.caption.as_deref(), Some("gif cap"));
                        assert_eq!(
                            serde_json::to_value(&a.media).unwrap().as_str(),
                            Some("CgAC-anim")
                        );
                    }
                    other => panic!("expected InputMedia::Animation, got {other:?}"),
                }
            }
            PreparedMedia::Document(_) => panic!("expected GroupItem for Animation"),
        }

        // Document -> PreparedMedia::Document(file_id) so it is never illegally
        // mixed with photo/video items in one sendMediaGroup.
        let doc = MediaItemPayload::Document {
            media: MediaRef::FileId("BQAC-doc".into()),
        };
        let prepared = prepare_upload_item(doc, 3, Some("doc cap"), "test:1")
            .await
            .expect("document file_id must pass through");
        assert_eq!(prepared.index, 3);
        assert!(prepared.keep_alive.is_none());
        match prepared.media {
            PreparedMedia::Document(file) => {
                assert_eq!(
                    serde_json::to_value(&file).unwrap().as_str(),
                    Some("BQAC-doc")
                );
            }
            PreparedMedia::GroupItem { .. } => panic!("expected PreparedMedia::Document"),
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

        let missing = MediaItemPayload::Video {
            media: MediaRef::Source(
                dir.path()
                    .join("missing.mp4")
                    .to_string_lossy()
                    .into_owned(),
            ),
            has_spoiler: false,
            thumbnail: None,
            fallback_url: None,
        };
        assert!(matches!(
            prepare_upload_item(missing, 0, None, "test:1").await,
            Err(FallbackError::Permanent { message }) if message.contains("local media unavailable")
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
                let budget = photo::reserve_memory(photo::MAX_PHOTO_DOWNLOAD_BYTES).await;
                Ok(DownloadedMedia::Photo {
                    bytes: bytes::Bytes::from(bytes),
                    budget,
                })
            },
        )
        .await
        .expect("hotlink fallback must succeed via local upload");
        assert!(
            prepared.keep_alive.is_some(),
            "pximg.net fallback must upload a local temp file, not hand URL to Telegram"
        );
        let PreparedMedia::GroupItem {
            ref media,
            upload_bytes,
        } = prepared.media
        else {
            panic!("expected GroupItem for normal pximg photo");
        };
        assert!(upload_bytes > 0, "local photo upload must record file size");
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
            PreparedMedia::GroupItem {
                media: ref m,
                upload_bytes: 0,
            } if serde_json::to_value(m.as_ref()).unwrap()["media"] == "https://pbs.twimg.com/media/1.jpg"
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
        let dir = tempfile::tempdir().unwrap();
        let p1 = dir.path().join("doc1.png");
        let p2 = dir.path().join("pic.jpg");
        std::fs::write(&p1, b"png").unwrap();
        std::fs::write(&p2, b"jpg").unwrap();

        // Single >20:1 document item uses send_document with caption (no send_media_group).
        let sender = MockSender::ok(vec![Outcome::DocumentOk]);
        let sent = deliver_prepared_batch(
            &sender,
            1,
            2,
            vec![(0, PreparedMedia::Document(InputFile::file(p1.clone())))],
            Some("hello cap"),
        )
        .await
        .unwrap();
        assert_eq!(sent.len(), 1);
        assert_eq!(sender.calls(), vec!["send_document"]);
        assert_eq!(sender.captions(), vec!["hello cap"]);

        // Mixed [Document, GroupItem]: Document sent first with caption, then group without duplicate caption.
        let group_photo = media_from(
            &photo_item("https://a/b.jpg", false, false),
            InputFile::file(p2.clone()),
            None,
        )
        .unwrap();
        let sender = MockSender::ok(vec![Outcome::DocumentOk, Outcome::GroupOk]);
        deliver_prepared_batch(
            &sender,
            1,
            2,
            vec![
                (0, PreparedMedia::Document(InputFile::file(p1.clone()))),
                (
                    1,
                    PreparedMedia::GroupItem {
                        media: Box::new(group_photo),
                        upload_bytes: 3,
                    },
                ),
            ],
            Some("first cap"),
        )
        .await
        .unwrap();
        assert_eq!(sender.calls(), vec!["send_document", "send_media_group"]);
        assert_eq!(sender.captions(), vec!["first cap"]);

        // Document send error propagates with no partial progress.
        let err_sender =
            MockSender::scripted(vec![Outcome::DocumentErr], || api_error("Bad Request"));
        let partial = deliver_prepared_batch(
            &err_sender,
            1,
            2,
            vec![(0, PreparedMedia::Document(InputFile::file(p1.clone())))],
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
            &photo_item("https://a/b.jpg", false, false),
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
                (0, PreparedMedia::Document(InputFile::file(p1))),
                (
                    1,
                    PreparedMedia::GroupItem {
                        media: Box::new(group_photo),
                        upload_bytes: 3,
                    },
                ),
            ],
            Some("first cap"),
        )
        .await
        .expect_err("second call fails");
        assert_eq!(partial.sent.len(), 1);
        assert_eq!(partial.sent_indices, vec![0]);

        let mut task = Task::SendMediaSequence {
            meta: default_meta("first cap"),
            media_batches: vec![vec![
                photo_item("https://a/tall.png", false, false),
                photo_item("https://a/b.jpg", false, false),
            ]],
            batch_index: 0,
            sent_message_ids: vec![],
            sent_items: vec![],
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
                let bytes = b"\x00\x00\x00\x18ftypisom";
                let mut file = tempfile::Builder::new()
                    .prefix(x_media::TEMP_FILE_PREFIX)
                    .tempfile()
                    .unwrap();
                std::io::Write::write_all(file.as_file_mut(), bytes).unwrap();
                Ok(DownloadedMedia::Streamed {
                    file,
                    ext: sniff_ext(bytes),
                    bytes_written: bytes.len() as u64,
                })
            },
        )
        .await
        .expect("video fallback must download and upload locally");
        assert!(
            prepared.keep_alive.is_some(),
            "video fallback must keep local temp file instead of delegating remote URL"
        );
        assert!(matches!(
            prepared.media,
            PreparedMedia::GroupItem {
                upload_bytes: 12,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn deliver_prepared_batch_splits_large_multipart_groups_by_byte_budget() {
        let dir = tempfile::tempdir().unwrap();
        let make_photo = |i: usize, size: u64, cap: Option<&str>| {
            let path = dir.path().join(format!("p{i}.jpg"));
            std::fs::write(&path, b"jpg").unwrap();
            let media = media_from(
                &photo_item(&format!("https://i.pximg.net/p{i}.jpg"), false, false),
                InputFile::file(path),
                cap,
            )
            .unwrap();
            (
                i,
                PreparedMedia::GroupItem {
                    media: Box::new(media),
                    upload_bytes: size,
                },
            )
        };

        // Simulates a 7-page Pixiv artwork where every page is 8.5 MiB (~59.5 MiB
        // total): every photo passes the 10 MiB per-photo limit, yet all 7 in one
        // multipart request would exceed Telegram's 50 MB total limit.
        // At 45 MiB per group: 5 photos (42.5 MiB) + 2 photos (17 MiB).
        const PHOTO_BYTES: u64 = 8_500_000;
        let ordered: Vec<_> = (0..7)
            .map(|i| make_photo(i, PHOTO_BYTES, (i == 0).then_some("pixiv cap")))
            .collect();

        let sender = MockSender::ok(vec![Outcome::GroupOk, Outcome::GroupOk]);
        deliver_prepared_batch(&sender, 1, 2, ordered, Some("pixiv cap"))
            .await
            .unwrap();
        assert_eq!(sender.calls(), vec!["send_media_group", "send_media_group"]);
        assert_eq!(sender.group_sizes(), vec![5, 2]);
        assert_eq!(
            sender.captions(),
            vec!["pixiv cap"],
            "caption stays on the first item of the first sub-group only"
        );

        // Partial failure on the second sub-group records indices 0..5 as sent
        // so `advance_partial_batch` resumes with only items 5 and 6.
        let ordered: Vec<_> = (0..7)
            .map(|i| make_photo(i, PHOTO_BYTES, (i == 0).then_some("pixiv cap")))
            .collect();
        let partial_sender =
            MockSender::scripted(vec![Outcome::GroupOk, Outcome::GroupErr], || {
                teloxide::RequestError::RetryAfter(teloxide::types::Seconds::from_seconds(5))
            });
        let partial = deliver_prepared_batch(&partial_sender, 1, 2, ordered, Some("pixiv cap"))
            .await
            .expect_err("second sub-group fails");
        assert_eq!(partial.sent_indices, vec![0, 1, 2, 3, 4]);
        let mut meta = default_meta("pixiv cap");
        meta.source_url = "https://www.pixiv.net/artworks/153106624".into();
        let mut task = Task::SendMediaSequence {
            meta,
            media_batches: vec![
                (0..7)
                    .map(|i| photo_item(&format!("https://i.pximg.net/p{i}.jpg"), false, false))
                    .collect(),
            ],
            batch_index: 0,
            sent_message_ids: vec![],
            sent_items: vec![],
        };
        advance_partial_batch(&mut task, &partial.sent, &partial.sent_indices);
        match task {
            Task::SendMediaSequence {
                media_batches,
                batch_index,
                ..
            } => {
                assert_eq!(batch_index, 0);
                let remaining: Vec<&str> = media_batches[0].iter().map(item_url).collect();
                assert_eq!(
                    remaining,
                    vec!["https://i.pximg.net/p5.jpg", "https://i.pximg.net/p6.jpg"]
                );
            }
            other => panic!("expected SendMediaSequence, got {other:?}"),
        }

        // Single oversized item (> 45 MiB, <= 50 MiB, e.g. a 48 MiB video) still
        // goes out alone without stalling or merging with neighbors.
        let ordered = vec![
            make_photo(0, 48 * 1024 * 1024, Some("big")),
            make_photo(1, 2 * 1024 * 1024, None),
        ];
        let sender = MockSender::ok(vec![Outcome::GroupOk, Outcome::GroupOk]);
        deliver_prepared_batch(&sender, 1, 2, ordered, Some("big"))
            .await
            .unwrap();
        assert_eq!(sender.group_sizes(), vec![1, 1]);

        // Items within budget stay in a single media group.
        let ordered = vec![
            make_photo(0, 10_000_000, Some("small")),
            make_photo(1, 10_000_000, None),
            make_photo(2, 10_000_000, None),
        ];
        let sender = MockSender::ok(vec![Outcome::GroupOk]);
        deliver_prepared_batch(&sender, 1, 2, ordered, Some("small"))
            .await
            .unwrap();
        assert_eq!(sender.group_sizes(), vec![3]);
    }

    #[tokio::test]
    async fn deliver_prepared_batch_handles_trailing_and_multiple_documents_and_full_advance() {
        let dir = tempfile::tempdir().unwrap();
        let d1 = dir.path().join("doc1.png");
        let d2 = dir.path().join("doc2.png");
        let pic = dir.path().join("pic.jpg");
        std::fs::write(&d1, b"png").unwrap();
        std::fs::write(&d2, b"png2").unwrap();
        std::fs::write(&pic, b"jpg").unwrap();

        // 1. [GroupItem, Document]: group sends with caption, trailing document sends without caption.
        let group_photo = media_from(
            &photo_item("https://a/pic.jpg", false, false),
            InputFile::file(pic.clone()),
            Some("cap"),
        )
        .unwrap();
        let sender = MockSender::ok(vec![Outcome::GroupOk, Outcome::DocumentOk]);
        let sent = deliver_prepared_batch(
            &sender,
            1,
            2,
            vec![
                (
                    0,
                    PreparedMedia::GroupItem {
                        media: Box::new(group_photo),
                        upload_bytes: 3,
                    },
                ),
                (1, PreparedMedia::Document(InputFile::file(d1.clone()))),
            ],
            Some("cap"),
        )
        .await
        .unwrap();
        assert_eq!(
            sent.len(),
            1,
            "mock group returns [] plus 1 document message"
        );
        assert_eq!(sender.calls(), vec!["send_media_group", "send_document"]);
        assert_eq!(sender.captions(), vec!["cap"]);

        // 2. Trailing document error records group item as already delivered.
        let group_photo = media_from(
            &photo_item("https://a/pic.jpg", false, false),
            InputFile::file(pic),
            Some("cap"),
        )
        .unwrap();
        let err_sender = MockSender::scripted(vec![Outcome::GroupOk, Outcome::DocumentErr], || {
            api_error("Bad Request")
        });
        let partial = deliver_prepared_batch(
            &err_sender,
            1,
            2,
            vec![
                (
                    0,
                    PreparedMedia::GroupItem {
                        media: Box::new(group_photo),
                        upload_bytes: 3,
                    },
                ),
                (1, PreparedMedia::Document(InputFile::file(d1.clone()))),
            ],
            Some("cap"),
        )
        .await
        .expect_err("trailing document fails");
        assert_eq!(partial.sent_indices, vec![0]);

        // 3. [Document, Document]: first carries caption, second does not.
        let docs_sender = MockSender::ok(vec![Outcome::DocumentOk, Outcome::DocumentOk]);
        let sent = deliver_prepared_batch(
            &docs_sender,
            1,
            2,
            vec![
                (0, PreparedMedia::Document(InputFile::file(d1))),
                (1, PreparedMedia::Document(InputFile::file(d2))),
            ],
            Some("doc cap"),
        )
        .await
        .unwrap();
        assert_eq!(sent.len(), 2);
        assert_eq!(docs_sender.calls(), vec!["send_document", "send_document"]);
        assert_eq!(docs_sender.captions(), vec!["doc cap"]);

        // 4. `advance_partial_batch` increments `batch_index` when all items in the batch were sent.
        let mut task = Task::SendMediaSequence {
            meta: default_meta("cap"),
            media_batches: vec![
                vec![
                    photo_item("https://a/1.jpg", false, false),
                    photo_item("https://a/2.jpg", false, false),
                ],
                vec![photo_item("https://a/3.jpg", false, false)],
            ],
            batch_index: 0,
            sent_message_ids: vec![],
            sent_items: vec![],
        };
        advance_partial_batch(&mut task, &sent, &[0, 1]);
        match task {
            Task::SendMediaSequence {
                media_batches,
                batch_index,
                sent_message_ids,
                ..
            } => {
                assert_eq!(batch_index, 1);
                assert!(media_batches[0].is_empty());
                assert_eq!(sent_message_ids.len(), 2);
            }
            other => panic!("expected SendMediaSequence, got {other:?}"),
        }
    }

    /// H9 regression: `deliver_prepared_batch` sends groups before trailing
    /// documents (reordering `[Photo0, TallDoc1, Video2]` and
    /// `[TallDoc0, TallDoc1, Photo2]`), yet indexed collection must pair every
    /// delivered message with its original `batch[idx]` item while keeping the
    /// captioned message at `forward_message_ids[0]`.
    #[tokio::test]
    async fn reordered_document_and_group_batches_preserve_item_pairing() {
        use crate::link_cache::CachedMediaKind;

        let dir = tempfile::tempdir().unwrap();
        let p0 = dir.path().join("p0.jpg");
        let d1 = dir.path().join("tall1.png");
        let v2 = dir.path().join("v2.mp4");
        let d0 = dir.path().join("tall0.png");
        let p2 = dir.path().join("p2.jpg");
        for path in [&p0, &d1, &v2, &d0, &p2] {
            std::fs::write(path, b"bytes").unwrap();
        }

        // Case 1: [Photo0, TallDoc1, Video2]
        // Delivery order: group [Photo0 (id=100), Video2 (id=101)], then doc TallDoc1 (id=102).
        let batch1 = vec![
            MediaItemPayload::Photo {
                media: MediaRef::Source("https://cdn/photo0.jpg".into()),
                has_spoiler: false,
                fallback_url: Some("https://cdn/photo0_small.jpg".into()),
            },
            MediaItemPayload::Photo {
                media: MediaRef::Source("https://cdn/tall1.png".into()),
                has_spoiler: false,
                fallback_url: None,
            },
            MediaItemPayload::Video {
                media: MediaRef::Source("https://cdn/video2.mp4".into()),
                has_spoiler: false,
                thumbnail: Some("https://cdn/video2_thumb.jpg".into()),
                fallback_url: None,
            },
        ];
        let ordered1 = vec![
            (
                0,
                PreparedMedia::GroupItem {
                    media: Box::new(
                        media_from(&batch1[0], InputFile::file(p0.clone()), Some("cap")).unwrap(),
                    ),
                    upload_bytes: 5,
                },
            ),
            (1, PreparedMedia::Document(InputFile::file(d1.clone()))),
            (
                2,
                PreparedMedia::GroupItem {
                    media: Box::new(
                        media_from(&batch1[2], InputFile::file(v2.clone()), None).unwrap(),
                    ),
                    upload_bytes: 5,
                },
            ),
        ];
        let sender1 = MockSender::ok(vec![Outcome::GroupOkTyped, Outcome::DocumentOkTyped]);
        let delivered1 = deliver_prepared_batch(&sender1, 1, 2, ordered1, Some("cap"))
            .await
            .unwrap();
        assert_eq!(sender1.calls(), vec!["send_media_group", "send_document"]);
        // Delivery order keeps the captioned Photo0 first (`id = 100`).
        let delivered_indices1: Vec<usize> = delivered1.iter().map(|(i, _)| *i).collect();
        let forward_ids1: Vec<i64> = delivered1.iter().map(|(_, m)| m.id.0 as i64).collect();
        assert_eq!(delivered_indices1, vec![0, 2, 1]);
        assert_eq!(forward_ids1, vec![100, 101, 102]);

        let mut cached1 = Vec::new();
        super::super::collect_file_ids_indexed(&delivered1, &batch1, None, &mut cached1);
        assert_eq!(
            cached1.len(),
            2,
            "TallDoc1 delivered as Document has no photo file_id and must not steal Video2"
        );
        assert_eq!(cached1[0].kind, CachedMediaKind::Photo);
        assert_eq!(cached1[0].file_id, "photo-fid-100");
        assert_eq!(cached1[0].url, "https://cdn/photo0.jpg");
        assert_eq!(cached1[1].kind, CachedMediaKind::Video);
        assert_eq!(cached1[1].file_id, "video-fid-101");
        assert_eq!(cached1[1].url, "https://cdn/video2.mp4");
        assert_eq!(
            cached1[1].thumbnail_url.as_deref(),
            Some("https://cdn/video2_thumb.jpg")
        );

        let mut sent_items1 = Vec::new();
        super::super::collect_sent_items_indexed(&delivered1, &batch1, None, &mut sent_items1);
        assert_eq!(sent_items1.len(), 3);
        assert_eq!(sent_items1[0].message_id, 100);
        assert_eq!(sent_items1[0].kind, CachedMediaKind::Photo);
        assert_eq!(sent_items1[0].file_id, "photo-fid-100");
        assert_eq!(sent_items1[0].source_url, "https://cdn/photo0.jpg");
        assert!(!sent_items1[0].is_document);

        assert_eq!(sent_items1[1].message_id, 102);
        assert_eq!(sent_items1[1].kind, CachedMediaKind::Photo);
        assert_eq!(sent_items1[1].file_id, "doc-fid-102");
        assert_eq!(sent_items1[1].source_url, "https://cdn/tall1.png");
        assert!(sent_items1[1].is_document);

        assert_eq!(sent_items1[2].message_id, 101);
        assert_eq!(sent_items1[2].kind, CachedMediaKind::Video);
        assert_eq!(sent_items1[2].file_id, "video-fid-101");
        assert_eq!(sent_items1[2].source_url, "https://cdn/video2.mp4");
        assert!(!sent_items1[2].is_document);

        // Case 2: [TallDoc0, TallDoc1, Photo2]
        // Delivery order: leading doc TallDoc0 (id=100, captioned), group [Photo2 (id=101)],
        // trailing doc TallDoc1 (id=102).
        let batch2 = vec![
            photo_item("https://cdn/tall0.png", false, false),
            photo_item("https://cdn/tall1.png", false, false),
            photo_item("https://cdn/photo2.jpg", false, false),
        ];
        let ordered2 = vec![
            (0, PreparedMedia::Document(InputFile::file(d0))),
            (1, PreparedMedia::Document(InputFile::file(d1))),
            (
                2,
                PreparedMedia::GroupItem {
                    media: Box::new(media_from(&batch2[2], InputFile::file(p2), None).unwrap()),
                    upload_bytes: 5,
                },
            ),
        ];
        let sender2 = MockSender::ok(vec![
            Outcome::DocumentOkTyped,
            Outcome::GroupOkTyped,
            Outcome::DocumentOkTyped,
        ]);
        let delivered2 = deliver_prepared_batch(&sender2, 1, 2, ordered2, Some("cap"))
            .await
            .unwrap();
        assert_eq!(
            sender2.calls(),
            vec!["send_document", "send_media_group", "send_document"]
        );
        assert_eq!(sender2.captions(), vec!["cap"]);
        let delivered_indices2: Vec<usize> = delivered2.iter().map(|(i, _)| *i).collect();
        let forward_ids2: Vec<i64> = delivered2.iter().map(|(_, m)| m.id.0 as i64).collect();
        assert_eq!(delivered_indices2, vec![0, 2, 1]);
        assert_eq!(forward_ids2, vec![100, 101, 102]);

        let mut cached2 = Vec::new();
        super::super::collect_file_ids_indexed(&delivered2, &batch2, None, &mut cached2);
        assert_eq!(cached2.len(), 1);
        assert_eq!(cached2[0].kind, CachedMediaKind::Photo);
        assert_eq!(cached2[0].file_id, "photo-fid-101");
        assert_eq!(cached2[0].url, "https://cdn/photo2.jpg");

        let mut sent_items2 = Vec::new();
        super::super::collect_sent_items_indexed(&delivered2, &batch2, None, &mut sent_items2);
        assert_eq!(sent_items2.len(), 3);
        assert_eq!(sent_items2[0].message_id, 100);
        assert_eq!(sent_items2[0].file_id, "doc-fid-100");
        assert_eq!(sent_items2[0].source_url, "https://cdn/tall0.png");
        assert!(sent_items2[0].is_document);

        assert_eq!(sent_items2[1].message_id, 102);
        assert_eq!(sent_items2[1].file_id, "doc-fid-102");
        assert_eq!(sent_items2[1].source_url, "https://cdn/tall1.png");
        assert!(sent_items2[1].is_document);

        assert_eq!(sent_items2[2].message_id, 101);
        assert_eq!(sent_items2[2].file_id, "photo-fid-101");
        assert_eq!(sent_items2[2].source_url, "https://cdn/photo2.jpg");
        assert!(!sent_items2[2].is_document);
    }

    /// H10 regression: when a split upload batch succeeds on sub-batch 1 and
    /// fails retryably on sub-batch 2, `advance_partial_batch` retains
    /// sub-batch 1's `sent_items` so the subsequent retry completes with all
    /// items' forwarding metadata intact.
    #[tokio::test]
    async fn split_batch_partial_failure_retains_sent_items_across_retry() {
        use crate::ctx::test_support::TestStores;
        use crate::link_cache::CachedMediaKind;

        let dir = tempfile::tempdir().unwrap();
        const PHOTO_BYTES: u64 = 8_500_000;
        let ordered: Vec<_> = (0..7)
            .map(|i| {
                let path = dir.path().join(format!("p{i}.jpg"));
                std::fs::write(&path, b"jpg").unwrap();
                let media = media_from(
                    &photo_item(&format!("https://i.pximg.net/p{i}.jpg"), false, false),
                    InputFile::file(path),
                    (i == 0).then_some("pixiv cap"),
                )
                .unwrap();
                (
                    i,
                    PreparedMedia::GroupItem {
                        media: Box::new(media),
                        upload_bytes: PHOTO_BYTES,
                    },
                )
            })
            .collect();

        let partial_sender =
            MockSender::scripted(vec![Outcome::GroupOkTyped, Outcome::GroupErr], || {
                teloxide::RequestError::RetryAfter(teloxide::types::Seconds::from_seconds(5))
            });
        let partial = deliver_prepared_batch(&partial_sender, 1, 2, ordered, Some("pixiv cap"))
            .await
            .expect_err("second sub-group fails");
        assert_eq!(partial.sent_indices, vec![0, 1, 2, 3, 4]);
        assert_eq!(partial.sent.len(), 5);

        let mut meta = default_meta("pixiv cap");
        meta.source_url = "https://www.pixiv.net/artworks/153106624".into();
        let mut task = Task::SendMediaSequence {
            meta,
            media_batches: vec![
                (0..7)
                    .map(|i| photo_item(&format!("https://i.pximg.net/p{i}.jpg"), false, false))
                    .collect(),
            ],
            batch_index: 0,
            sent_message_ids: vec![],
            sent_items: vec![],
        };
        advance_partial_batch(&mut task, &partial.sent, &partial.sent_indices);

        match &task {
            Task::SendMediaSequence {
                media_batches,
                batch_index,
                sent_message_ids,
                sent_items,
                ..
            } => {
                assert_eq!(*batch_index, 0);
                assert_eq!(sent_message_ids, &vec![100, 101, 102, 103, 104]);
                assert_eq!(sent_items.len(), 5);
                for (i, item) in sent_items.iter().enumerate() {
                    assert_eq!(item.message_id, 100 + i as i64);
                    assert_eq!(item.kind, CachedMediaKind::Photo);
                    assert_eq!(item.file_id, format!("photo-fid-{}", 100 + i));
                    assert_eq!(item.source_url, format!("https://i.pximg.net/p{i}.jpg"));
                    assert!(!item.is_document);
                }
                assert_eq!(media_batches[0].len(), 2);
            }
            other => panic!("expected SendMediaSequence, got {other:?}"),
        }

        // Resuming the remaining 2 items appends them onto the retained 5.
        let retry_sender = MockSender::ok(vec![Outcome::GroupOkTyped]);
        let stores = TestStores::new();
        let retry_ctx = stores.ctx(&retry_sender);
        let outcome = super::super::send_media_sequence_with(&retry_ctx, &task, |_| false)
            .await
            .expect("retry of remaining sub-batch should succeed");
        assert!(retry_sender.captions().is_empty());
        assert_eq!(outcome.message_ids, vec![100, 101, 102, 103, 104, 100, 101]);
        assert_eq!(outcome.sent_items.len(), 7);
        let urls: Vec<&str> = outcome
            .sent_items
            .iter()
            .map(|s| s.source_url.as_str())
            .collect();
        assert_eq!(
            urls,
            vec![
                "https://i.pximg.net/p0.jpg",
                "https://i.pximg.net/p1.jpg",
                "https://i.pximg.net/p2.jpg",
                "https://i.pximg.net/p3.jpg",
                "https://i.pximg.net/p4.jpg",
                "https://i.pximg.net/p5.jpg",
                "https://i.pximg.net/p6.jpg",
            ]
        );
    }
}
