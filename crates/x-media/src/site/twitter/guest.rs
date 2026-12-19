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
//! 3. Reuse [`super::auth::to_syndication_shape`] and
//!    [`super::interface::Tweet::from_syndication_value`] for text/media
//!    normalization. Deleted/missing tweets (`tweetResult: {}`) map to
//!    [`FetchError::NotFound`]; logged-out withholding (`TweetTombstone`
//!    without a deletion reason, or `TweetUnavailable` with `NsfwLoggedOut`)
//!    maps to [`FetchError::Sensitive`] so the caller can fall back to the
//!    authenticated `TweetDetail` endpoint when `TWITTER_AUTH_TOKEN` is set.
//!
//! # Caveats
//! - X occasionally rotates GraphQL query IDs; if requests start returning 404,
//!   update [`TWEET_RESULT_BY_REST_ID_QUERY_ID`] (see FxEmbed/FxEmbed).

use std::sync::LazyLock;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::site::FetchError;

use super::auth::{PUBLIC_BEARER, classify_graphql_errors, to_syndication_shape};
use super::interface::Tweet;

const GUEST_ACTIVATE_URL: &str = "https://api.x.com/1.1/guest/activate.json";

/// `TweetResultByRestId` query id (from FxEmbed; verified 2026-12).
const TWEET_RESULT_BY_REST_ID_QUERY_ID: &str = "f2sagi1jweVHFkTUIHzmMQ";

/// Proactively refresh guest tokens before X's ~3h server-side expiry.
const GUEST_TOKEN_TTL: Duration = Duration::from_secs(2 * 3600);

struct CachedGuestToken {
    token: String,
    expires_at: Instant,
}

static GUEST_TOKEN: LazyLock<tokio::sync::Mutex<Option<CachedGuestToken>>> =
    LazyLock::new(Default::default);

fn variables(id: &str) -> Value {
    json!({
        "tweetId": id,
        "withCommunity": false,
        "includePromotedContent": false,
        "withVoice": false,
    })
}

/// Serialized GraphQL `features` parameter for `TweetResultByRestId` (static;
/// built once instead of allocating a 24-key JSON map on every request).
static FEATURES_JSON: LazyLock<String> = LazyLock::new(|| {
    json!({
        "creator_subscriptions_tweet_preview_api_enabled": true,
        "communities_web_enable_tweet_community_results_fetch": true,
        "c9s_tweet_anatomy_moderator_badge_enabled": true,
        "articles_preview_enabled": true,
        "responsive_web_edit_tweet_api_enabled": true,
        "graphql_is_translatable_rweb_tweet_is_translatable_enabled": true,
        "view_counts_everywhere_api_enabled": true,
        "longform_notetweets_consumption_enabled": true,
        "responsive_web_twitter_article_tweet_consumption_enabled": true,
        "tweet_awards_web_tipping_enabled": false,
        "creator_subscriptions_quote_tweet_preview_enabled": false,
        "freedom_of_speech_not_reach_fetch_enabled": true,
        "standardized_nudges_misinfo": true,
        "tweet_with_visibility_results_prefer_gql_limited_actions_policy_enabled": true,
        "rweb_video_timestamps_enabled": true,
        "longform_notetweets_rich_text_read_enabled": true,
        "longform_notetweets_inline_media_enabled": true,
        "rweb_tipjar_consumption_enabled": true,
        "responsive_web_graphql_exclude_directive_enabled": true,
        "verified_phone_label_enabled": false,
        "responsive_web_graphql_skip_user_profile_image_extensions_enabled": false,
        "responsive_web_graphql_timeline_navigation_enabled": true,
        "responsive_web_enhance_cards_enabled": false,
    })
    .to_string()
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
    let mut guard = GUEST_TOKEN.lock().await;
    let now = Instant::now();
    if let Some(cached) = guard.as_ref()
        && now < cached.expires_at
    {
        return Ok(cached.token.clone());
    }
    let token = activate_guest_token().await?;
    *guard = Some(CachedGuestToken {
        token: token.clone(),
        expires_at: Instant::now() + GUEST_TOKEN_TTL,
    });
    Ok(token)
}

async fn invalidate_guest_token(stale: &str) {
    let mut guard = GUEST_TOKEN.lock().await;
    if guard.as_ref().is_some_and(|cached| cached.token == stale) {
        *guard = None;
    }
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
    let response = match crate::site::CLIENT
        .get(format!(
            "https://api.x.com/graphql/{TWEET_RESULT_BY_REST_ID_QUERY_ID}/TweetResultByRestId"
        ))
        .query(&[
            ("variables", vars.as_str()),
            ("features", FEATURES_JSON.as_str()),
            ("fieldToggles", FIELD_TOGGLES_JSON.as_str()),
        ])
        .header("authorization", PUBLIC_BEARER)
        .header("x-guest-token", guest_token)
        .header("x-twitter-client-language", "en")
        .header("x-twitter-active-user", "yes")
        .header("referer", "https://x.com/")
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

    let tweet = parse_guest_tweet_result(json).and_then(|result| {
        let shape = to_syndication_shape(result).ok_or_else(|| {
            FetchError::Json(serde_json::Error::io(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "missing tweet fields in guest GraphQL response",
            )))
        })?;
        Tweet::from_syndication_value(shape).map_err(FetchError::Json)
    });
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
            invalidate_guest_token(&token).await;
            let fresh_token = get_guest_token().await?;
            match fetch_once_with_token(id, &fresh_token).await {
                GuestAttempt::Done(result) => result,
                GuestAttempt::RefreshToken(err) => Err(err),
            }
        }
    }
}

/// Parses and classifies a `TweetResultByRestId` response body:
/// - `errors` with `NsfwLoggedOut` → `Sensitive`; other GraphQL errors use
///   [`classify_graphql_errors`].
/// - `data.tweetResult` missing entirely → `Transient` (unexpected payload /
///   rotated query shape, not a deleted tweet).
/// - `data.tweetResult` empty (`{}`) → `NotFound` (deleted / non-existent ID).
/// - `TweetTombstone` without a deletion reason or with an age-restricted
///   reason, or `TweetUnavailable` with an NSFW/age reason → `Sensitive`.
/// - `TweetTombstone` with a deletion/suspension reason or other
///   `TweetUnavailable` → `NotFound`.
fn parse_guest_tweet_result(mut json: Value) -> Result<Value, FetchError> {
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

    let Some(tweet_result) = json.pointer_mut("/data/tweetResult") else {
        return Err(FetchError::Transient(
            "unexpected guest GraphQL body".to_string(),
        ));
    };
    let Some(result) = tweet_result.get_mut("result") else {
        return Err(FetchError::NotFound);
    };
    normalize_guest_tweet_result(result)
}

fn normalize_guest_tweet_result(result: &mut Value) -> Result<Value, FetchError> {
    let tweet = unwrap_guest_tweet_result(result)?;
    if let Some(original) = tweet.pointer_mut("/legacy/retweeted_status_result/result") {
        return Ok(unwrap_guest_tweet_result(original)?.take());
    }
    Ok(tweet.take())
}

fn unwrap_guest_tweet_result(mut result: &mut Value) -> Result<&mut Value, FetchError> {
    loop {
        match result.get("__typename").and_then(Value::as_str) {
            Some("TweetTombstone") => {
                let reason = result
                    .pointer("/tombstone/text/text")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if reason.is_empty() || reason.to_ascii_lowercase().contains("age-restricted") {
                    return Err(FetchError::Sensitive);
                }
                log::debug!("twitter guest fetch: tombstone: {reason}");
                return Err(FetchError::NotFound);
            }
            Some("TweetUnavailable") => {
                let reason = result
                    .get("reason")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown");
                let lower = reason.to_ascii_lowercase();
                if lower.contains("nsfw") || lower.contains("age") {
                    return Err(FetchError::Sensitive);
                }
                log::debug!("twitter guest fetch: tweet unavailable: {reason}");
                return Err(FetchError::NotFound);
            }
            _ => {}
        }

        if result.get("tweet").is_none() {
            return Ok(result);
        }
        result = result.get_mut("tweet").expect("checked present");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tweet_result() -> Value {
        json!({
            "__typename": "Tweet",
            "rest_id": "861627479294746624",
            "core": {
                "user_results": {
                    "result": {
                        "__typename": "User",
                        "core": { "name": "API demos", "screen_name": "FloodSocial" }
                    }
                }
            },
            "legacy": {
                "id_str": "861627479294746624",
                "full_text": "hello world https://t.co/abc123",
                "possibly_sensitive": false,
                "entities": { "urls": [] },
                "extended_entities": {
                    "media": [
                        {
                            "type": "photo",
                            "media_url_https": "https://pbs.twimg.com/media/sample.jpg"
                        }
                    ]
                }
            }
        })
    }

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
        let result = parse_guest_tweet_result(envelope(tweet_result())).unwrap();
        let shape = to_syndication_shape(result).unwrap();
        let tweet = Tweet::from_syndication_value(shape).unwrap();
        let fetched: crate::site::Fetched = tweet.into();
        assert_eq!(
            fetched.source_url,
            "https://x.com/FloodSocial/status/861627479294746624"
        );
        assert_eq!(fetched.content, "hello world");
        assert_eq!(fetched.media.len(), 1);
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
    fn unwraps_visibility_wrapper_and_retweet() {
        let wrapped = json!({
            "__typename": "TweetWithVisibilityResults",
            "tweet": tweet_result()
        });
        let result = parse_guest_tweet_result(envelope(wrapped)).unwrap();
        assert_eq!(result.get("__typename").unwrap(), "Tweet");

        let mut rt = tweet_result();
        rt["legacy"]["retweeted_status_result"] = json!({ "result": tweet_result() });
        let result = parse_guest_tweet_result(envelope(rt)).unwrap();
        assert!(result.pointer("/legacy/retweeted_status_result").is_none());
    }
}
