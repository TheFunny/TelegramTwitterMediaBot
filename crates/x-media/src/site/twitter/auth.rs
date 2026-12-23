//! Authenticated fallback for tweets the anonymous guest GraphQL endpoint
//! (`TweetResultByRestId`) cannot serve (NSFW / age-restricted withholding,
//! blocks, rate limits, or guest-endpoint outages).
//!
//! Mirrors nazurin's web API client ([`web.py`]) and is used whenever the
//! anonymous guest fetch fails with a fallback-eligible error (anything other
//! than [`FetchError::NotFound`]): the private GraphQL `TweetDetail` endpoint,
//! authenticated with a browser session cookie from `TWITTER_AUTH_TOKEN` (the
//! `auth_token` cookie value of a logged-in x.com session). A fresh random
//! `ct0` is generated per call; X checks that the `x-csrf-token` header matches
//! the cookie, not that it issued the value.
//!
//! [`web.py`]: https://github.com/y-young/nazurin/blob/master/nazurin/sites/twitter/api/web.py
//!
//! # Caveats
//! - X rotates the GraphQL query id when it rolls the web app; if requests
//!   start failing, update [`TWEET_DETAIL_QUERY_ID`]. Fresh references from
//!   the actively maintained FxEmbed/FxEmbed: TweetDetail
//!   `R9IzzyzQBV87-DOWpcvDmw`, TweetResultByRestId `f2sagi1jweVHFkTUIHzmMQ`
//!   (the latter is anonymous and surfaces NSFW tweets as
//!   `reason: NsfwLoggedOut`).
//! - `x-client-transaction-id` is only required for `SearchTimeline`
//!   (verified against FxEmbed's `proxy/allowlist.ts`) — TweetDetail works
//!   without it; no need for the nazurin home-page/JS-bundle derivation.

use std::sync::LazyLock;

use serde_json::{Value, json};

use crate::site::FetchError;

use super::graphql::{
    TombstonePolicy, classify_graphql_errors, extract_tweet, features_json_with, graphql_request,
    normalize_tweet_result,
};
use super::interface::Tweet;

/// `auth_token` cookie of a logged-in x.com session; enables the fallback.
/// Trimmed: a CRLF `.env` (Windows) leaves a trailing `\r` on the value,
/// which would make the Cookie header invalid.
static AUTH_TOKEN: LazyLock<Option<String>> = LazyLock::new(|| {
    std::env::var("TWITTER_AUTH_TOKEN")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
});

/// `TweetDetail` query id (from nazurin; updated 2026-11).
const TWEET_DETAIL_QUERY_ID: &str = "dQDdKtt882nl-Km98FJGSQ";

fn variables(id: &str) -> Value {
    json!({
        "focalTweetId": id,
        "with_rux_injections": false,
        "includePromotedContent": false,
        "withCommunity": true,
        "withQuickPromoteEligibilityTweetFields": false,
        "withBirdwatchNotes": false,
        "withVoice": true,
    })
}

/// Serialized GraphQL `features` parameter for `TweetDetail` (static; built
/// once instead of allocating a 31-key JSON map on every request).
static FEATURES_JSON: LazyLock<String> = LazyLock::new(|| {
    features_json_with(&[
        ("rweb_video_screen_enabled", false),
        ("profile_label_improvements_pcf_label_in_post_enabled", true),
        ("premium_content_api_read_enabled", false),
        (
            "responsive_web_grok_analyze_button_fetch_trends_enabled",
            false,
        ),
        ("responsive_web_grok_analyze_post_followups_enabled", true),
        ("responsive_web_jetfuel_frame", false),
        ("responsive_web_grok_share_attachment_enabled", true),
        ("responsive_web_grok_show_grok_translated_post", false),
        ("responsive_web_grok_analysis_button_from_backend", true),
        ("responsive_web_grok_image_annotation_enabled", true),
    ])
});

/// Whether the authenticated fallback is available.
pub fn enabled() -> bool {
    AUTH_TOKEN.is_some()
}

/// Fetches a tweet as the logged-in user via the private GraphQL API.
/// Returns the normalized [`Tweet`] (media included for NSFW posts).
pub async fn fetch(id: &str) -> Result<Tweet, FetchError> {
    let token = AUTH_TOKEN.as_deref().ok_or(FetchError::Sensitive)?;
    // 16 random bytes as 32 hex chars: X rejects ct0 values of any other
    // length with 403 code 353 ("matching csrf cookie and header").
    let ct0: String = (0..16)
        .map(|_| format!("{:02x}", rand::random::<u8>()))
        .collect();

    let vars = variables(id).to_string();
    let response = graphql_request(format!(
        "https://x.com/i/api/graphql/{TWEET_DETAIL_QUERY_ID}/TweetDetail"
    ))
    .query(&[
        ("variables", vars.as_str()),
        ("features", FEATURES_JSON.as_str()),
    ])
    .header("x-csrf-token", &ct0)
    .header("x-twitter-auth-type", "OAuth2Session")
    .header("cookie", format!("auth_token={token}; ct0={ct0}"))
    .send()
    .await?;
    // 404/410 = gone (permanent); 429/5xx = transient and retried by fetch.
    let status = response.status();
    if !status.is_success() {
        log::warn!("twitter auth fetch [key=twitter:{id}]: HTTP {status}");
        return Err(crate::site::status_error("twitter auth", &response));
    }
    let text = crate::site::response_text(response, "twitter auth").await?;
    let json: Value = serde_json::from_str(&text)?;
    let result = parse_tweet_result(json, id)?;
    extract_tweet(result)
}

/// Locates the tweet for `id` in a `TweetDetail` response and unwraps
/// visibility wrappers / retweets, mirroring nazurin's `_process_response`.
fn parse_tweet_result(mut json: Value, id: &str) -> Result<Value, FetchError> {
    if let Some(errors) = json.get("errors").and_then(|e| e.as_array())
        && !errors.is_empty()
    {
        let err = classify_graphql_errors(errors);
        log::warn!("twitter auth fetch [key=twitter:{id}] failed: {err}");
        return Err(err);
    }

    let instructions = json
        .pointer_mut("/data/threaded_conversation_with_injections_v2/instructions")
        .and_then(Value::as_array_mut)
        .ok_or(FetchError::NotFound)?;
    for instruction in instructions {
        if instruction.get("type").and_then(|t| t.as_str()) != Some("TimelineAddEntries") {
            continue;
        }
        let entries = instruction
            .get_mut("entries")
            .and_then(Value::as_array_mut)
            .ok_or(FetchError::NotFound)?;
        let wanted = format!("tweet-{id}");
        for entry in entries {
            if entry.get("entryId").and_then(|i| i.as_str()) == Some(wanted.as_str()) {
                let result = entry
                    .pointer_mut("/content/itemContent/tweet_results/result")
                    .ok_or(FetchError::NotFound)?;
                return normalize_tweet_result(result, TombstonePolicy::Auth);
            }
        }
    }
    Err(FetchError::NotFound)
}

#[cfg(test)]
mod tests {
    use super::super::graphql::tests::sample_tweet_result;
    use super::*;

    fn conversation(tweet: Value) -> Value {
        json!({
            "data": {
                "threaded_conversation_with_injections_v2": {
                    "instructions": [
                        { "type": "TimelineAddEntries", "entries": [
                            { "entryId": "tweet-2083868672721039569",
                              "content": { "itemContent": { "tweet_results": { "result": tweet } } } }
                        ]}
                    ]
                }
            }
        })
    }

    #[test]
    fn parses_graphql_tweet_into_fetched() {
        let mut json = conversation(sample_tweet_result());
        json["errors"] = json!([]);
        let result = parse_tweet_result(json, "2083868672721039569").unwrap();
        let tweet = extract_tweet(result).unwrap();
        let fetched: crate::site::Fetched = tweet.into();

        assert!(fetched.sensitive);
        assert_eq!(fetched.media.len(), 2);
        match &fetched.media[0] {
            media @ crate::media::Media::Illustration { .. } => {
                assert_eq!(
                    media.url(),
                    "https://pbs.twimg.com/media/nsfw.jpg?name=orig"
                );
            }
            other => panic!("expected illustration, got {other:?}"),
        }
        match &fetched.media[1] {
            media @ crate::media::Media::Video { .. } => {
                assert_eq!(media.url(), "https://video.twimg.com/nsfw.mp4");
            }
            other => panic!("expected video, got {other:?}"),
        }
        assert_eq!(
            fetched.source_url,
            "https://x.com/nsfw_author/status/2083868672721039569"
        );
        // The appended media short link (no URL-entity mapping) is stripped.
        assert_eq!(fetched.title, "");
        assert_eq!(fetched.content, "nsfw content");
    }

    #[test]
    fn missing_entry_and_tombstone_map_to_not_found() {
        let missing = conversation(json!({ "__typename": "Tweet" }));
        assert!(matches!(
            parse_tweet_result(missing, "999"),
            Err(FetchError::NotFound)
        ));

        let tombstone = json!({
            "__typename": "TweetTombstone",
            "tombstone": { "text": { "text": "Age-restricted adult content" } }
        });
        assert!(matches!(
            parse_tweet_result(conversation(tombstone), "2083868672721039569"),
            Err(FetchError::NotFound)
        ));
    }

    #[test]
    fn top_level_graphql_errors_propagate_from_tweet_detail() {
        assert!(matches!(
            parse_tweet_result(json!({ "errors": [{ "message": "NsfwLoggedOut" }] }), "1"),
            Err(FetchError::Blocked)
        ));
    }
}
