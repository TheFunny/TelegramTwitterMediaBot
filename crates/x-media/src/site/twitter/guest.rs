//! Anonymous tweet fetcher using X's guest token and GraphQL
//! `TweetResultByRestId` endpoint (replaces the obfuscation-gated public
//! `cdn.syndication.twimg.com/tweet-result` endpoint).
//!
//! Flow:
//! 1. Activate and cache an anonymous `guest_token` via
//!    `POST https://api.x.com/1.1/guest/activate.json` using X's public web
//!    Bearer token (no login or cookies required).
//! 2. Fetch `GET https://api.x.com/graphql/{QUERY_ID}/TweetResultByRestId` with
//!    `x-guest-token`. Each guest token carries ~500 req / 15 min; on 401/403/429
//!    or a bad-guest-token GraphQL error (code 239), the cached token is
//!    invalidated and refreshed once automatically.
//! 3. Reuse [`super::graphql::normalize_tweet_result`] and
//!    [`super::graphql::extract_tweet`] for text/media normalization.
//!    Deleted/missing tweets (`tweetResult: {}`) map to [`FetchError::NotFound`];
//!    logged-out withholding (`TweetTombstone` without a deletion reason, or
//!    `TweetUnavailable` with `NsfwLoggedOut`) maps to [`FetchError::Sensitive`]
//!    so the caller can fall back to the authenticated `TweetDetail` endpoint
//!    when `TWITTER_AUTH_TOKEN` is set.
//!
//! # Caveats
//! - X occasionally rotates GraphQL query IDs; if requests start returning 404,
//!   update [`TWEET_RESULT_BY_REST_ID_QUERY_ID`] (see FxEmbed/FxEmbed).

use std::sync::LazyLock;
use std::time::Duration;

use serde_json::{Value, json};

use crate::site::{ExpiringToken, FetchError};

use super::graphql::{
    PUBLIC_BEARER, TombstonePolicy, classify_graphql_errors, extract_tweet, features_json_with,
    graphql_request, normalize_tweet_result,
};
use super::interface::Tweet;

const GUEST_ACTIVATE_URL: &str = "https://api.x.com/1.1/guest/activate.json";

/// `TweetResultByRestId` query id (from FxEmbed; verified 2026-12).
const TWEET_RESULT_BY_REST_ID_QUERY_ID: &str = "f2sagi1jweVHFkTUIHzmMQ";

/// Proactively refresh guest tokens before X's ~3h server-side expiry.
const GUEST_TOKEN_TTL: Duration = Duration::from_secs(2 * 3600);

static GUEST_TOKEN: ExpiringToken<String> = ExpiringToken::new();

fn variables(id: &str) -> Value {
    json!({
        "tweetId": id,
        "withCommunity": false,
        "includePromotedContent": false,
        "withVoice": false,
    })
}

/// Serialized GraphQL `features` parameter for `TweetResultByRestId` (static;
/// built once instead of allocating a 23-key JSON map on every request).
static FEATURES_JSON: LazyLock<String> = LazyLock::new(|| {
    features_json_with(&[
        ("rweb_video_timestamps_enabled", true),
        ("responsive_web_graphql_exclude_directive_enabled", true),
    ])
});

/// Serialized GraphQL `fieldToggles` parameter (static).
static FIELD_TOGGLES_JSON: LazyLock<String> = LazyLock::new(|| {
    json!({
        "withArticleRichContentState": true,
        "withArticlePlainText": false,
        "withGrokAnalyze": false,
        "withDisallowedReplyControls": false,
    })
    .to_string()
});

fn parse_guest_token(body: &str) -> Result<String, FetchError> {
    let json: Value = serde_json::from_str(body)?;
    json.get("guest_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .ok_or_else(|| FetchError::Transient("missing guest_token in activate response".into()))
}

async fn activate_guest_token() -> Result<String, FetchError> {
    let response = crate::site::CLIENT
        .post(GUEST_ACTIVATE_URL)
        .header("authorization", PUBLIC_BEARER)
        .send()
        .await?;
    let status = response.status();
    if !status.is_success() {
        log::warn!("twitter guest activate: HTTP {status}");
        return Err(crate::site::status_error("twitter guest", &response));
    }
    let text = crate::site::response_text(response, "twitter guest").await?;
    parse_guest_token(&text)
}

async fn get_guest_token() -> Result<String, FetchError> {
    GUEST_TOKEN
        .get_or_refresh(|| async {
            let token = activate_guest_token().await?;
            Ok((token, GUEST_TOKEN_TTL))
        })
        .await
}

fn invalidate_guest_token(stale: &str) {
    GUEST_TOKEN.invalidate_if_eq(stale);
}

enum GuestAttempt {
    Done(Result<Tweet, FetchError>),
    /// The cached guest token was rejected or rate-limited; caller should
    /// invalidate it and retry once with a fresh token.
    RefreshToken(FetchError),
}

fn is_bad_guest_token_errors(errors: &[Value]) -> bool {
    errors.iter().any(|e| {
        e.get("code").and_then(Value::as_i64) == Some(239)
            || e.get("message")
                .and_then(Value::as_str)
                .is_some_and(|m| m.to_ascii_lowercase().contains("guest token"))
    })
}

fn is_nsfw_logged_out_errors(errors: &[Value]) -> bool {
    errors.iter().any(|e| {
        e.get("message")
            .and_then(Value::as_str)
            .is_some_and(|m| m.to_ascii_lowercase().contains("nsfwloggedout"))
    })
}

async fn fetch_once_with_token(id: &str, guest_token: &str) -> GuestAttempt {
    let vars = variables(id).to_string();
    let response = match graphql_request(format!(
        "https://api.x.com/graphql/{TWEET_RESULT_BY_REST_ID_QUERY_ID}/TweetResultByRestId"
    ))
    .query(&[
        ("variables", vars.as_str()),
        ("features", FEATURES_JSON.as_str()),
        ("fieldToggles", FIELD_TOGGLES_JSON.as_str()),
    ])
    .header("x-guest-token", guest_token)
    .send()
    .await
    {
        Ok(resp) => resp,
        Err(e) => return GuestAttempt::Done(Err(e.into())),
    };

    let status = response.status();
    if !status.is_success() {
        let err = crate::site::status_error("twitter guest", &response);
        if matches!(status.as_u16(), 401 | 403 | 429) {
            log::debug!(
                "twitter guest fetch [key=twitter:{id}]: HTTP {status}; refreshing guest token"
            );
            return GuestAttempt::RefreshToken(err);
        }
        log::warn!("twitter guest fetch [key=twitter:{id}]: HTTP {status}");
        return GuestAttempt::Done(Err(err));
    }

    let text = match crate::site::response_text(response, "twitter guest").await {
        Ok(t) => t,
        Err(e) => return GuestAttempt::Done(Err(e)),
    };
    let json: Value = match serde_json::from_str(&text) {
        Ok(v) => v,
        Err(e) => return GuestAttempt::Done(Err(e.into())),
    };

    if let Some(errors) = json.get("errors").and_then(Value::as_array)
        && !errors.is_empty()
        && is_bad_guest_token_errors(errors)
    {
        let err = classify_graphql_errors(errors);
        log::debug!("twitter guest fetch [key=twitter:{id}]: bad guest token error; refreshing");
        return GuestAttempt::RefreshToken(err);
    }

    let tweet = parse_guest_tweet_result(json).and_then(extract_tweet);
    GuestAttempt::Done(tweet)
}

/// Fetches a tweet anonymously via `TweetResultByRestId` using a cached guest
/// token (refreshed once on token rejection or per-token rate limiting).
pub async fn fetch(id: &str) -> Result<Tweet, FetchError> {
    id.parse::<u64>().map_err(|_| FetchError::NotFound)?;
    let token = get_guest_token().await?;
    match fetch_once_with_token(id, &token).await {
        GuestAttempt::Done(result) => result,
        GuestAttempt::RefreshToken(_first_err) => {
            invalidate_guest_token(&token);
            let fresh_token = get_guest_token().await?;
            match fetch_once_with_token(id, &fresh_token).await {
                GuestAttempt::Done(result) => result,
                GuestAttempt::RefreshToken(err) => Err(err),
            }
        }
    }
}

/// Parses and classifies a `TweetResultByRestId` response body:
/// - Inspects `data.tweetResult.result` first so partial top-level GraphQL
///   `errors` (e.g. a suspended quoted-tweet author) do not abort a valid
///   focal tweet. Bad-guest-token errors are checked earlier in
///   [`fetch_once_with_token`] so stale tokens still refresh.
/// - When `data` yields no focal tweet, `errors` with `NsfwLoggedOut` →
///   `Sensitive`; other GraphQL errors use [`classify_graphql_errors`].
/// - `data.tweetResult` missing entirely → `Transient` (unexpected payload /
///   rotated query shape, not a deleted tweet).
/// - `data.tweetResult` empty (`{}`) → `NotFound` (deleted / non-existent ID).
/// - `TweetTombstone` without a deletion reason or with an age-restricted
///   reason, or `TweetUnavailable` with an NSFW/age reason → `Sensitive`.
/// - `TweetTombstone` with a deletion/suspension reason or other
///   `TweetUnavailable` → `NotFound`.
fn parse_guest_tweet_result(mut json: Value) -> Result<Value, FetchError> {
    let partial_error_count = json
        .get("errors")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);

    let has_tweet_result = json.pointer("/data/tweetResult").is_some();
    if let Some(result) = json
        .pointer_mut("/data/tweetResult/result")
        .filter(|v| v.as_object().is_some_and(|m| !m.is_empty()))
    {
        let outcome = normalize_tweet_result(result, TombstonePolicy::Guest);
        if outcome.is_ok() && partial_error_count > 0 {
            log::debug!(
                "twitter guest fetch: ignoring {partial_error_count} partial GraphQL error(s) alongside focal tweet"
            );
        }
        return outcome;
    }

    if let Some(errors) = json.get("errors").and_then(Value::as_array)
        && !errors.is_empty()
    {
        if is_nsfw_logged_out_errors(errors) {
            return Err(FetchError::Sensitive);
        }
        let err = classify_graphql_errors(errors);
        log::warn!("twitter guest fetch failed: {err}");
        return Err(err);
    }

    if has_tweet_result {
        Err(FetchError::NotFound)
    } else {
        Err(FetchError::Transient(
            "unexpected guest GraphQL body".to_string(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::super::graphql::tests::sample_tweet_result;
    use super::*;

    fn envelope(result: Value) -> Value {
        json!({ "data": { "tweetResult": { "result": result } } })
    }

    #[test]
    fn parse_guest_token_extracts_non_empty_token() {
        assert_eq!(
            parse_guest_token(r#"{"guest_token":"2134257863900237970"}"#).unwrap(),
            "2134257863900237970"
        );
        assert!(matches!(
            parse_guest_token(r#"{"guest_token":""}"#),
            Err(FetchError::Transient(_))
        ));
        assert!(matches!(
            parse_guest_token(r#"{}"#),
            Err(FetchError::Transient(_))
        ));
    }

    #[test]
    fn parses_guest_graphql_tweet_into_fetched() {
        let result = parse_guest_tweet_result(envelope(sample_tweet_result())).unwrap();
        let tweet = extract_tweet(result).unwrap();
        let fetched: crate::site::Fetched = tweet.into();
        assert_eq!(
            fetched.source_url,
            "https://x.com/nsfw_author/status/2083868672721039569"
        );
        assert_eq!(fetched.content, "nsfw content");
        assert_eq!(fetched.media.len(), 2);
    }

    #[test]
    fn empty_tweet_result_is_not_found_while_missing_envelope_is_transient() {
        assert!(matches!(
            parse_guest_tweet_result(json!({ "data": { "tweetResult": {} } })),
            Err(FetchError::NotFound)
        ));
        assert!(matches!(
            parse_guest_tweet_result(json!({ "foo": 1 })),
            Err(FetchError::Transient(_))
        ));
    }

    #[test]
    fn bare_and_age_restricted_tombstones_map_to_sensitive() {
        // Real guest response for withheld/NSFW live tweets (`2087851366253555752`).
        assert!(matches!(
            parse_guest_tweet_result(envelope(json!({ "__typename": "TweetTombstone" }))),
            Err(FetchError::Sensitive)
        ));
        assert!(matches!(
            parse_guest_tweet_result(envelope(json!({
                "__typename": "TweetTombstone",
                "tombstone": {}
            }))),
            Err(FetchError::Sensitive)
        ));
        assert!(matches!(
            parse_guest_tweet_result(envelope(json!({
                "__typename": "TweetTombstone",
                "tombstone": { "text": { "text": "Age-restricted adult content" } }
            }))),
            Err(FetchError::Sensitive)
        ));
    }

    #[test]
    fn deleted_tombstone_maps_to_not_found() {
        assert!(matches!(
            parse_guest_tweet_result(envelope(json!({
                "__typename": "TweetTombstone",
                "tombstone": { "text": { "text": "This Post was deleted by the Post author." } }
            }))),
            Err(FetchError::NotFound)
        ));
    }

    #[test]
    fn unavailable_distinguishes_nsfw_logged_out_from_deleted() {
        assert!(matches!(
            parse_guest_tweet_result(envelope(json!({
                "__typename": "TweetUnavailable",
                "reason": "NsfwLoggedOut"
            }))),
            Err(FetchError::Sensitive)
        ));
        assert!(matches!(
            parse_guest_tweet_result(envelope(json!({
                "__typename": "TweetUnavailable",
                "reason": "Suspended"
            }))),
            Err(FetchError::NotFound)
        ));
    }

    #[test]
    fn top_level_nsfw_logged_out_error_maps_to_sensitive_and_bad_guest_token_detected() {
        assert!(matches!(
            parse_guest_tweet_result(json!({ "errors": [{ "message": "NsfwLoggedOut" }] })),
            Err(FetchError::Sensitive)
        ));
        assert!(is_bad_guest_token_errors(&[json!({
            "code": 239,
            "message": "Bad guest token"
        })]));
        assert!(!is_bad_guest_token_errors(&[json!({
            "code": 144,
            "message": "No status found"
        })]));
    }

    #[test]
    fn partial_graphql_errors_do_not_abort_valid_guest_tweet() {
        let mut json = envelope(sample_tweet_result());
        json["errors"] = json!([{ "message": "User has been suspended." }]);
        let result = parse_guest_tweet_result(json).unwrap();
        let tweet = extract_tweet(result).unwrap();
        let fetched: crate::site::Fetched = tweet.into();
        assert_eq!(fetched.content, "nsfw content");
        assert_eq!(fetched.media.len(), 2);

        // Without a focal tweet in `data`, the same error still maps to Blocked.
        assert!(matches!(
            parse_guest_tweet_result(json!({
                "data": { "tweetResult": {} },
                "errors": [{ "message": "User has been suspended." }]
            })),
            Err(FetchError::Blocked)
        ));
    }
}
