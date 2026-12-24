//! Fetch error types and HTTP status classification shared by all site
//! adapters and media downloads.

use thiserror::Error;

#[derive(Debug, Error)]
pub enum FetchError {
    #[error("http error: {0}")]
    Http(reqwest::Error),
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
    /// A site-specific error (permanent by default; retryable errors use
    /// [`FetchError::Http`] / [`FetchError::Transient`] /
    /// [`FetchError::RateLimited`] / [`FetchError::RiskControl`]).
    #[error("{site} error: {error}")]
    Site {
        site: &'static str,
        #[source]
        error: Box<dyn std::error::Error + Send + Sync>,
    },
    #[error("not found")]
    NotFound,
    #[error("blocked")]
    Blocked,
    /// The URL matches a registered site that is disabled right now (pixiv
    /// without `PIXIV_REFRESH_TOKEN`, or after a failed login). Distinct from
    /// `Ok(None)` — an unsupported link — so the bot can tell the user why
    /// the link was not handled instead of silently ignoring it.
    #[error("{site} support is disabled")]
    Disabled { site: &'static str },
    /// The post exists but its content is withheld (twitter NSFW /
    /// age-restricted tweets come back as an empty `{}` from syndication).
    #[error("content withheld (sensitive)")]
    Sensitive,
    /// The post exists on the source site but its media is restricted
    /// (e.g. a banned or Gold-only Danbooru post whose `file_url` is omitted).
    #[error("{site} post is restricted")]
    Restricted { site: &'static str },
    /// A download exceeded the caller's size cap (see
    /// [`super::download_media_limited`]).
    #[error("media too large")]
    TooLarge,
    /// The post was fetched, but its media could not be prepared locally — a
    /// download or encode step that runs *after* the site's own response
    /// (bsky's HLS remux, say). Deliberately not retryable: the retry would
    /// replay the whole fetch, redoing the download work that just failed
    /// instead of the request that failed.
    #[error("media could not be prepared: {0}")]
    MediaPrep(String),
    /// A transient server-side failure (429 / 5xx); [`super::fetch`] retries
    /// these.
    #[error("transient: {0}")]
    Transient(String),
    /// A retryable anti-bot / risk-control rejection (e.g. bilibili `-352` or
    /// `412`). Separate from [`Self::Transient`] so callers such as telemetry
    /// alerts can match it structurally instead of parsing error strings.
    #[error("{site} risk control ({code})")]
    RiskControl { site: &'static str, code: String },
    /// The source answered 429 *with* a `Retry-After` and named its own
    /// delay: [`super::fetch`] sleeps at least that long instead of guessing
    /// one (capped by [`MAX_RETRY_AFTER_SECS`] — the header is server-supplied
    /// and must not park one of the fetch slots).
    #[error("{site} rate limited, retry after {retry_after_secs}s")]
    RateLimited {
        site: &'static str,
        retry_after_secs: u64,
    },
    /// A local I/O failure while streaming a download to disk
    /// (see [`super::download_media_to_file`]).
    #[error("io error: {0}")]
    Io(std::io::Error),
}

/// Cap on a server-supplied `Retry-After`: honored so a retry stops hammering
/// a source that asked for air, bounded so the same untrusted header cannot
/// park a fetch slot for an hour.
pub const MAX_RETRY_AFTER_SECS: u64 = 60;

impl From<reqwest::Error> for FetchError {
    fn from(err: reqwest::Error) -> Self {
        // Custom redirect policies reject unsafe targets with
        // `attempt.error(FetchError::Blocked)`, which reqwest wraps in a
        // redirect error. Unwrap it so blocked redirects stay permanent
        // instead of retrying as transient HTTP errors.
        if err.is_redirect() {
            let mut source = std::error::Error::source(&err);
            while let Some(s) = source {
                if matches!(s.downcast_ref::<FetchError>(), Some(FetchError::Blocked)) {
                    return FetchError::Blocked;
                }
                source = s.source();
            }
        }
        FetchError::Http(err)
    }
}

/// The error class for a non-success HTTP status, shared by the site
/// adapters, the media downloads and twitter's auth fallback: 404/410 mean
/// the post is gone (permanent), any other client error the source answers
/// on sight is a refusal (permanent too — three retries only delay the same
/// answer), 408/429/5xx are a bad moment retried by [`super::fetch`], and a
/// 429 that carries `Retry-After` keeps the delay the source asked for (the
/// seconds form only — a HTTP-date value parses to `None` and falls back to
/// the plain transient path).
/// `site` only names the adapter in the message (`"media"` for downloads);
/// a site whose statuses mean something else (bilibili's 412 risk control,
/// misskey's 400 with `NO_SUCH_NOTE`) maps those before falling back here.
pub fn status_error(site: &'static str, response: &reqwest::Response) -> FetchError {
    let retry_after = response
        .headers()
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<u64>().ok());
    classify_status(site, response.status(), retry_after)
}

/// [`status_error`]'s table, split out so tests reach it without building an
/// HTTP response — the retry delay only ever shapes the 429 arm.
pub(crate) fn classify_status(
    site: &'static str,
    status: reqwest::StatusCode,
    retry_after: Option<u64>,
) -> FetchError {
    match status.as_u16() {
        404 | 410 => FetchError::NotFound,
        code if status.is_client_error() && !matches!(code, 408 | 429) => FetchError::Blocked,
        429 => match retry_after {
            Some(retry_after_secs) => FetchError::RateLimited {
                site,
                retry_after_secs: retry_after_secs.min(MAX_RETRY_AFTER_SECS),
            },
            None => FetchError::Transient(format!("{site} status {status}")),
        },
        _ => FetchError::Transient(format!("{site} status {status}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::site::{Site, twitter};

    #[test]
    fn site_error_variant_displays_and_sources() {
        use std::error::Error as _;
        let err = FetchError::Site {
            site: "example",
            error: Box::new(std::io::Error::other("boom")),
        };
        assert_eq!(err.to_string(), "example error: boom");
        assert!(err.source().is_some());
        assert!(!twitter::TwitterSite.is_retryable(&err));
        assert!(twitter::TwitterSite.is_retryable(&FetchError::Transient("429".into())));
    }

    #[test]
    fn persistent_client_statuses_are_permanent() {
        use reqwest::StatusCode;
        assert!(matches!(
            classify_status("x", StatusCode::NOT_FOUND, None),
            FetchError::NotFound
        ));
        assert!(matches!(
            classify_status("x", StatusCode::GONE, None),
            FetchError::NotFound
        ));
        for blocked in [
            StatusCode::BAD_REQUEST,
            StatusCode::UNAUTHORIZED,
            StatusCode::FORBIDDEN,
            StatusCode::PAYLOAD_TOO_LARGE,
        ] {
            assert!(
                matches!(classify_status("x", blocked, None), FetchError::Blocked),
                "expected Blocked for {blocked}"
            );
        }
        for transient in [
            StatusCode::REQUEST_TIMEOUT,
            StatusCode::TOO_MANY_REQUESTS,
            StatusCode::INTERNAL_SERVER_ERROR,
            StatusCode::BAD_GATEWAY,
            StatusCode::SERVICE_UNAVAILABLE,
            StatusCode::GATEWAY_TIMEOUT,
        ] {
            assert!(
                matches!(
                    classify_status("x", transient, None),
                    FetchError::Transient(_)
                ),
                "expected Transient for {transient}"
            );
        }
        assert!(matches!(
            classify_status("media", StatusCode::BAD_REQUEST, None),
            FetchError::Blocked
        ));
        assert!(matches!(
            classify_status("x", StatusCode::TOO_MANY_REQUESTS, Some(12)),
            FetchError::RateLimited {
                retry_after_secs: 12,
                ..
            }
        ));
        assert!(matches!(
            classify_status("x", StatusCode::TOO_MANY_REQUESTS, Some(9999)),
            FetchError::RateLimited {
                retry_after_secs: MAX_RETRY_AFTER_SECS,
                ..
            }
        ));
    }
}
