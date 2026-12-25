//! The Telegram error policy: which failures the send paths retry, which are
//! permanent, and which the download-and-reupload fallback owns. A status a
//! *site* answers with is classified in `x_media::site`; this is the Bot API's
//! side of the same question.

use super::upload::FallbackError;
use super::{Task, retry_delay_seconds};
use crate::handlers::{log_escape, log_key};
use teloxide::{ApiError, RequestError};

/// User-facing error when a Telegram request hits our post-connect client
/// timeout (`SEND_REQUEST_TIMEOUT`): Telegram has no idempotency key and may
/// still deliver the media after the client disconnects, so we stop instead of
/// auto-retrying and duplicating messages.
pub(crate) const POST_CONNECT_TIMEOUT_MESSAGE: &str =
    "timed out waiting for Telegram (it may still have been delivered)";

/// Telegram's servers failed to fetch a media URL (hotlink protection etc.):
/// these errors are handled by the download-and-reupload fallback, NOT by a
/// queue retry (resending the URL cannot succeed).
pub fn is_media_fetch_failure(e: &ApiError) -> bool {
    let description = e.to_string().to_lowercase();
    // Server-side 5xx errors such as `504 Gateway Timeout` also contain
    // `"timeout"` but are not URL-fetch failures: routing them through the
    // immediate download-and-reupload fallback would resend a request Telegram
    // may already have accepted.
    if is_server_error_text(&description) {
        return false;
    }
    const MARKERS: [&str; 9] = [
        "webpage_media_empty",
        "media_empty",
        "empty_web_media",
        "webpage_curl_failed",
        "timeout",
        // Oversized photos (width + height > 10000 px) are rejected on URL
        // sends too; route them to the download-and-resize fallback.
        "photo_invalid_dimensions",
        // Telegram refused to fetch the URL it was handed. Single-media URL
        // sends answer with this one (the media-group verbs use the
        // `webpage_*`/`media_empty` markers above), and it is exactly the
        // case the download-and-reupload fallback exists for.
        "failed to get http url content",
        // Non-Pixiv `.webp` or `application/octet-stream` photo URLs are
        // rejected by Telegram's URL fetcher; route them to the upload
        // fallback so `photo::decode_and_process_webp` / magic-byte sniffing
        // can re-encode them.
        "wrong type of the web page content",
        "photo_ext_invalid",
    ];
    MARKERS.iter().any(|marker| description.contains(marker))
}

/// True when a permanent send failure indicates that the cached Telegram
/// `file_id` or cached media URL itself is stale, invalid, or rejected by
/// Telegram — as opposed to an unrelated recipient, chat, caption, timeout, or
/// retry-exhaustion error that must NOT degrade or evict a healthy shared
/// `LinkCache` entry.
pub(crate) fn is_cache_invalidating_error(reason: &str) -> bool {
    let lower = reason.to_ascii_lowercase();
    const MARKERS: [&str; 25] = [
        // Stale / invalid Telegram file_id or file reference.
        "wrong file identifier",
        "wrong remote file identifier",
        "wrong file_id",
        "invalid file_id",
        "invalid file",
        "wrong persistent file id",
        "file_reference",
        "file reference",
        "type of file mismatch",
        // Telegram media / URL fetch or media-validity rejections (including
        // the `classify_to_send_error` label when upload fallback is skipped
        // for all-`FileId` batches or fails on re-upload).
        "media fetch failed",
        "webpage_media_empty",
        "media_empty",
        "empty_web_media",
        "webpage_curl_failed",
        "failed to get http url content",
        "wrong type of the web page content",
        "photo_invalid_dimensions",
        "photo_ext_invalid",
        "photo_save_file_invalid",
        "wrong http url",
        "group send failed",
        // Upload fallback / media-limit failures on degraded cached URLs.
        "download failed:",
        "local media",
        "exceeds telegram",
        "request entity too large",
    ];
    MARKERS.iter().any(|marker| lower.contains(marker))
}

/// Telegram reported the media file as too large (HTTP 413 on multipart
/// upload, or a "too large" message for URL-fetched media). These errors are
/// handled by the size-check fallback (use a smaller media URL), NOT by a
/// queue retry.
pub fn is_size_error(e: &ApiError) -> bool {
    if matches!(e, ApiError::RequestEntityTooLarge) {
        return true;
    }
    let description = e.to_string().to_lowercase();
    ["too large", "too big"]
        .iter()
        .any(|marker| description.contains(marker))
}

/// Task-free classification of a Telegram request error. The callers attach
/// the (updated) task when building a [`SendError`].
pub enum Classification {
    Retryable {
        delay_seconds: f64,
    },
    Permanent {
        message: String,
    },
    /// Handled by the download fallback, not a queue retry.
    MediaFetchFailure,
}

/// Pure decision for `RequestError::Network`: a connect-phase failure (DNS,
/// refused, connect timeout) never reached Telegram and is safe to retry,
/// whereas a post-connect timeout fired after the request was already on the
/// wire and risks duplicating non-idempotent media deliveries if retried.
pub(super) fn classify_network_error(is_timeout: bool, is_connect: bool) -> Classification {
    if is_timeout && !is_connect {
        Classification::Permanent {
            message: POST_CONNECT_TIMEOUT_MESSAGE.into(),
        }
    } else {
        Classification::Retryable {
            delay_seconds: retry_delay_seconds(0),
        }
    }
}

pub fn classify_request_error(e: &RequestError) -> Classification {
    match e {
        RequestError::RetryAfter(seconds) => Classification::Retryable {
            delay_seconds: seconds.seconds() as f64,
        },
        RequestError::Network(err) => classify_network_error(err.is_timeout(), err.is_connect()),
        // A 5xx from the API — or from a proxy in front of it — is transient.
        // teloxide only sleeps 10s on a server error and then parses whatever
        // body came back, so by the time we see the error the HTTP status is
        // gone: a JSON 5xx body arrives as an unknown description, an HTML
        // error page as `InvalidJson`. Both used to be Permanent, which
        // dead-lettered a post over a Telegram-side blip.
        RequestError::Api(api) if is_server_error_text(&api.to_string()) => {
            Classification::Retryable {
                delay_seconds: retry_delay_seconds(0),
            }
        }
        RequestError::Api(api) if is_media_fetch_failure(api) => Classification::MediaFetchFailure,
        RequestError::Api(api) => Classification::Permanent {
            message: api.to_string(),
        },
        // An unparsable body can only come from something that is not the Bot
        // API (which always answers JSON): a 5xx/error page from an
        // intermediary, cut off mid-response. A JSON body that merely does not
        // match the expected type cannot be fixed by retrying, so that case
        // stays permanent.
        RequestError::InvalidJson { raw, .. } if !raw.trim_start().starts_with('{') => {
            Classification::Retryable {
                delay_seconds: retry_delay_seconds(0),
            }
        }
        RequestError::MigrateToChatId(_)
        | RequestError::InvalidJson { .. }
        | RequestError::Io(_) => Classification::Permanent {
            message: e.to_string(),
        },
    }
}

/// Descriptions a 5xx carries when its body *is* JSON (teloxide keeps only the
/// description text, never the status code). Matched like the media-fetch
/// markers below; anything unmatched stays permanent, so a new permanent API
/// error is not retried just because it is unfamiliar.
fn is_server_error_text(description: &str) -> bool {
    const MARKERS: [&str; 4] = [
        "server error",
        "bad gateway",
        "gateway timeout",
        "service unavailable",
    ];
    let description = description.to_lowercase();
    MARKERS.iter().any(|marker| description.contains(marker))
}

/// Task boxed to keep the error size within `result_large_err` limits.
#[derive(Debug)]
pub enum SendError {
    Retryable { delay_seconds: f64, task: Box<Task> },
    Permanent { message: String, task: Box<Task> },
}
fn key_suffix(task: &Task) -> String {
    match task.source_url().map(log_key) {
        Some(key) => format!(" for [key={key}]"),
        None => String::new(),
    }
}

pub(crate) fn classify_to_send_error(
    e: &RequestError,
    task: Task,
    fetch_failure_label: &str,
) -> SendError {
    let (timeout, connect) = match e {
        RequestError::Network(err) => (err.is_timeout(), err.is_connect()),
        _ => (false, false),
    };
    match classify_request_error(e) {
        Classification::Retryable { delay_seconds } => {
            log::warn!(
                "retryable Telegram request error{} (timeout={timeout}, connect={connect}, delay={delay_seconds:.1}s): {}",
                key_suffix(&task),
                log_escape(&e.to_string())
            );
            SendError::Retryable {
                delay_seconds,
                task: Box::new(task),
            }
        }
        Classification::Permanent { message } => {
            if timeout && !connect {
                log::warn!(
                    "post-connect Telegram request timeout{}; not retrying to avoid duplicate sends: {}",
                    key_suffix(&task),
                    log_escape(&e.to_string())
                );
            }
            SendError::Permanent {
                message,
                task: Box::new(task),
            }
        }
        Classification::MediaFetchFailure => SendError::Permanent {
            message: fetch_failure_label.into(),
            task: Box::new(task),
        },
    }
}

impl SendError {
    /// Attaches the (updated) task to a task-free [`FallbackError`] from the
    /// download/upload pipeline. [`FallbackError::MediaTooLarge`] never
    /// escapes the pipeline (it is handled by falling back to the smaller
    /// URL), so it is unreachable here.
    pub(super) fn from_fallback(f: FallbackError, task: Task) -> SendError {
        match f {
            FallbackError::Retryable { delay_seconds } => SendError::Retryable {
                delay_seconds,
                task: Box::new(task),
            },
            FallbackError::Permanent { message } => SendError::Permanent {
                message,
                task: Box::new(task),
            },
            FallbackError::MediaTooLarge => unreachable!("handled inside the upload fallback"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use teloxide::types::{ChatId, Seconds};

    #[test]
    fn is_media_fetch_failure_matches_markers() {
        for description in [
            "Bad Request: WEBPAGE_MEDIA_EMPTY",
            "Bad Request: media_empty",
            "Bad Request: EMPTY_WEB_MEDIA",
            "Bad Request: webpage_curl_failed",
            "Bad Request: request timeout",
            "Bad Request: PHOTO_INVALID_DIMENSIONS: width and height must be <= 10000",
            "Bad Request: failed to get HTTP URL content",
            "Bad Request: wrong type of the web page content",
            "Bad Request: PHOTO_EXT_INVALID",
        ] {
            let api = ApiError::Unknown(description.to_string());
            assert!(is_media_fetch_failure(&api), "{description}");
            assert!(
                matches!(
                    classify_request_error(&RequestError::Api(api)),
                    Classification::MediaFetchFailure
                ),
                "{description}"
            );
        }
        for description in [
            "Bad Request: message is not modified",
            "Forbidden: bot was blocked by the user",
        ] {
            let api = ApiError::Unknown(description.to_string());
            assert!(!is_media_fetch_failure(&api), "{description}");
        }
    }

    #[test]
    fn is_size_error_matches_known_errors() {
        let e = ApiError::RequestEntityTooLarge;
        assert!(is_size_error(&e), "{e:?}");
        for description in [
            "Bad Request: file is too large",
            "Bad Request: media is too big",
            "Bad Request: url file size is too big",
        ] {
            let api = ApiError::Unknown(description.to_string());
            assert!(is_size_error(&api), "{description}");
        }
        for description in [
            "Bad Request: WEBPAGE_MEDIA_EMPTY",
            "Bad Request: message is not modified",
        ] {
            let api = ApiError::Unknown(description.to_string());
            assert!(!is_size_error(&api), "{description}");
        }
    }

    #[test]
    fn classification_mapping() {
        let e = RequestError::RetryAfter(Seconds::from_seconds(7));
        assert!(matches!(
            classify_request_error(&e),
            Classification::Retryable { delay_seconds } if delay_seconds == 7.0
        ));
        let e = RequestError::Api(ApiError::Unknown("Bad Request: something".into()));
        assert!(matches!(
            classify_request_error(&e),
            Classification::Permanent { .. }
        ));
        let e = RequestError::Api(ApiError::Unknown("Bad Request: WEBPAGE_MEDIA_EMPTY".into()));
        assert!(matches!(
            classify_request_error(&e),
            Classification::MediaFetchFailure
        ));
        let e = RequestError::Api(ApiError::Unknown("Internal Server Error".into()));
        assert!(matches!(
            classify_request_error(&e),
            Classification::Retryable { .. }
        ));
        let e = RequestError::InvalidJson {
            source: std::sync::Arc::new(
                serde_json::from_str::<serde_json::Value>("<html>502</html>").unwrap_err(),
            ),
            raw: "<html>502 Bad Gateway</html>".into(),
        };
        assert!(matches!(
            classify_request_error(&e),
            Classification::Retryable { .. }
        ));
        let e = RequestError::InvalidJson {
            source: std::sync::Arc::new(
                serde_json::from_str::<serde_json::Value>("x").unwrap_err(),
            ),
            raw: "{\"ok\":true,\"result\":true}".into(),
        };
        assert!(matches!(
            classify_request_error(&e),
            Classification::Permanent { .. }
        ));
        let e = RequestError::MigrateToChatId(ChatId(123));
        assert!(matches!(
            classify_request_error(&e),
            Classification::Permanent { .. }
        ));
        let e = RequestError::Io(std::sync::Arc::new(std::io::Error::other("broken pipe")));
        assert!(matches!(
            classify_request_error(&e),
            Classification::Permanent { .. }
        ));
        for desc in ["502 Bad Gateway", "503 Service Unavailable"] {
            let e = RequestError::Api(ApiError::Unknown(desc.into()));
            assert!(
                matches!(classify_request_error(&e), Classification::Retryable { .. }),
                "{desc}"
            );
        }
    }

    #[test]
    fn classify_to_send_error_and_from_fallback_preserve_class_and_labels() {
        use super::super::fixtures::sequence_task;

        let task = sequence_task("https://x.com/u/status/1");
        assert!(matches!(
            classify_to_send_error(
                &RequestError::RetryAfter(Seconds::from_seconds(4)),
                task.clone(),
                "custom label"
            ),
            SendError::Retryable { delay_seconds, .. } if delay_seconds == 4.0
        ));
        assert!(matches!(
            classify_to_send_error(
                &RequestError::Api(ApiError::Unknown("Bad Request: WEBPAGE_MEDIA_EMPTY".into())),
                task.clone(),
                "custom label"
            ),
            SendError::Permanent { message, .. } if message == "custom label"
        ));
        assert!(matches!(
            classify_to_send_error(
                &RequestError::Api(ApiError::Unknown("Forbidden: blocked".into())),
                task.clone(),
                "custom label"
            ),
            SendError::Permanent { message, .. } if message.contains("Forbidden: blocked")
        ));

        assert!(matches!(
            SendError::from_fallback(FallbackError::Retryable { delay_seconds: 9.0 }, task.clone()),
            SendError::Retryable { delay_seconds, .. } if delay_seconds == 9.0
        ));
        assert!(matches!(
            SendError::from_fallback(
                FallbackError::Permanent {
                    message: "too big".into()
                },
                task
            ),
            SendError::Permanent { message, .. } if message == "too big"
        ));
    }

    #[test]
    fn gateway_timeout_is_not_a_media_fetch_failure() {
        for description in ["Gateway Timeout", "504 Gateway Timeout"] {
            let api = ApiError::Unknown(description.to_string());
            assert!(
                !is_media_fetch_failure(&api),
                "504 must not trigger immediate reupload fallback: {description}"
            );
            assert!(matches!(
                classify_request_error(&RequestError::Api(api)),
                Classification::Retryable { .. }
            ));
        }
        assert!(is_media_fetch_failure(&ApiError::Unknown(
            "Bad Request: request timeout".into()
        )));
    }

    #[test]
    fn post_connect_timeout_is_permanent_while_connect_failures_retry() {
        match classify_network_error(true, false) {
            Classification::Permanent { message } => {
                assert_eq!(message, POST_CONNECT_TIMEOUT_MESSAGE);
            }
            _ => panic!("post-connect timeout must not auto-retry"),
        }
        assert!(matches!(
            classify_network_error(true, true),
            Classification::Retryable { .. }
        ));
        assert!(matches!(
            classify_network_error(false, true),
            Classification::Retryable { .. }
        ));
        assert!(matches!(
            classify_network_error(false, false),
            Classification::Retryable { .. }
        ));
    }

    #[tokio::test]
    async fn real_reqwest_post_connect_timeout_does_not_retry() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hold = tokio::spawn(async move {
            let (_socket, _) = listener.accept().await.unwrap();
            tokio::time::sleep(Duration::from_secs(5)).await;
        });

        let client = reqwest::Client::builder()
            .no_proxy()
            .connect_timeout(Duration::from_secs(2))
            .timeout(Duration::from_millis(50))
            .build()
            .unwrap();
        let timeout_err = client
            .get(format!("http://{addr}/"))
            .send()
            .await
            .unwrap_err();
        hold.abort();
        assert!(timeout_err.is_timeout());
        assert!(!timeout_err.is_connect());

        let req_err = RequestError::Network(std::sync::Arc::new(timeout_err));
        match classify_request_error(&req_err) {
            Classification::Permanent { message } => {
                assert_eq!(message, POST_CONNECT_TIMEOUT_MESSAGE);
            }
            _ => panic!("real post-connect timeout must classify as Permanent"),
        }

        let closed_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let closed_addr = closed_listener.local_addr().unwrap();
        drop(closed_listener);
        let connect_err = client
            .get(format!("http://{closed_addr}/"))
            .send()
            .await
            .unwrap_err();
        assert!(connect_err.is_connect());
        let req_err = RequestError::Network(std::sync::Arc::new(connect_err));
        assert!(matches!(
            classify_request_error(&req_err),
            Classification::Retryable { .. }
        ));
    }

    #[test]
    fn is_cache_invalidating_error_separates_media_failures_from_chat_and_timeout_errors() {
        for invalidating in [
            "Bad Request: wrong file identifier/HTTP URL specified",
            "Bad Request: wrong remote file identifier specified: Wrong string length",
            "Bad Request: FILE_REFERENCE_EXPIRED",
            "Bad Request: WEBPAGE_MEDIA_EMPTY",
            "Bad Request: wrong type of the web page content",
            "Bad Request: PHOTO_EXT_INVALID",
            "media fetch failed",
            "download failed: post not found",
            "local media file missing: /tmp/a.mp4",
        ] {
            assert!(
                is_cache_invalidating_error(invalidating),
                "expected cache-invalidating: {invalidating}"
            );
        }

        for non_invalidating in [
            "Forbidden: bot was blocked by the user",
            "Forbidden: user is deactivated",
            "Bad Request: chat not found",
            "Bad Request: can't parse entities: Can't find end of the entity",
            "Bad Request: message is not modified",
            "Bad Request: message caption is too long",
            POST_CONNECT_TIMEOUT_MESSAGE,
            "task failed after 2 retries",
        ] {
            assert!(
                !is_cache_invalidating_error(non_invalidating),
                "must NOT invalidate healthy shared cache: {non_invalidating}"
            );
        }
    }
}
