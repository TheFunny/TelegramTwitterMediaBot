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
    use super::*;

    fn tweet_result() -> Value {
        json!({
            "__typename": "Tweet",
            "core": {
                "user_results": {
                    "result": {
                        "legacy": { "name": "Display Name", "screen_name": "nsfw_author" }
                    }
                }
            },
            "legacy": {
                "id_str": "2083868672721039569",
                "full_text": "nsfw content https://t.co/abc123",
                "possibly_sensitive": true,
                "entities": {
                    // The appended media link lives in extended_entities.media,
                    // not entities.urls, so it has no expansion mapping and the
                    // content-based strip removes it.
                    "urls": []
                },
                "extended_entities": {
                    "media": [
                        {
                            "type": "photo",
                            "media_url_https": "https://pbs.twimg.com/media/nsfw.jpg",
                            "original_info": { "width": 1200, "height": 800 }
                        },
                        {
                            "type": "video",
                            "media_url_https": "https://pbs.twimg.com/thumb.jpg",
                            "video_info": {
                                "variants": [
                                    { "content_type": "application/x-mpegURL", "url": "https://x.com/pl.m3u8" },
                                    { "content_type": "video/mp4", "url": "https://video.twimg.com/nsfw.mp4" }
                                ]
                            }
                        }
                    ]
                }
            }
        })
    }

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
        let json = conversation(tweet_result());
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
    fn unwraps_retweet_to_original() {
        let original = tweet_result();
        let mut rt = tweet_result();
        rt["legacy"]["retweeted_status_result"] = json!({ "result": original });
        let json = conversation(rt);
        let result = parse_tweet_result(json, "2083868672721039569").unwrap();
        assert!(result.pointer("/legacy/retweeted_status_result").is_none());
        assert_eq!(
            result.pointer("/legacy/id_str").unwrap(),
            "2083868672721039569"
        );
    }

    #[test]
    fn missing_entry_maps_to_not_found() {
        let json = conversation(json!({ "__typename": "Tweet" }));
        assert!(matches!(
            parse_tweet_result(json, "999"),
            Err(FetchError::NotFound)
        ));
    }

    #[test]
    fn tombstone_maps_to_not_found() {
        let tombstone = json!({
            "__typename": "TweetTombstone",
            "tombstone": { "text": { "text": "Age-restricted adult content" } }
        });
        let json = conversation(tombstone);
        assert!(matches!(
            parse_tweet_result(json, "2083868672721039569"),
            Err(FetchError::NotFound)
        ));
    }

    #[test]
    fn visibility_wrapper_unwraps() {
        let inner = tweet_result();
        let wrapped = json!({ "__typename": "TweetWithVisibilityResults", "tweet": inner });
        let json = conversation(wrapped);
        let result = parse_tweet_result(json, "2083868672721039569").unwrap();
        assert_eq!(result.get("__typename").unwrap(), "Tweet");
    }

    #[test]
    fn parses_graphql_tweet_with_user_core_fields() {
        // Newer TweetDetail responses place `name` and `screen_name` in
        // `core.user_results.result.core` rather than `legacy`.
        for user_result in [
            json!({
                "__typename": "User",
                "core": { "name": "Core Name", "screen_name": "core_author" },
                "legacy": { "description": "no name/screen_name here" }
            }),
            json!({
                "__typename": "User",
                "core": { "name": "Core Name", "screen_name": "core_author" }
            }),
        ] {
            let mut raw = tweet_result();
            raw["core"]["user_results"]["result"] = user_result;
            let tweet = extract_tweet(raw).unwrap();
            let fetched: crate::site::Fetched = tweet.into();
            assert_eq!(
                fetched.source_url,
                "https://x.com/core_author/status/2083868672721039569"
            );
            assert!(fetched.caption.contains("Core Name"), "{}", fetched.caption);
        }
    }

    #[test]
    fn unwraps_retweet_with_visibility_wrapper_and_tombstone() {
        let wrapped_original = json!({
            "__typename": "TweetWithVisibilityResults",
            "tweet": tweet_result()
        });
        let mut rt = tweet_result();
        rt["legacy"]["retweeted_status_result"] = json!({ "result": wrapped_original });
        let result = parse_tweet_result(conversation(rt), "2083868672721039569").unwrap();
        assert_eq!(result.get("__typename").unwrap(), "Tweet");
        assert!(extract_tweet(result).is_ok());

        let mut rt_tombstone = tweet_result();
        rt_tombstone["legacy"]["retweeted_status_result"] = json!({
            "result": { "__typename": "TweetTombstone", "tombstone": {} }
        });
        assert!(matches!(
            parse_tweet_result(conversation(rt_tombstone), "2083868672721039569"),
            Err(FetchError::NotFound)
        ));
    }

    #[test]
    fn graphql_errors_are_classified_by_meaning() {
        assert!(matches!(
            parse_tweet_result(json!({ "errors": [{ "message": "NsfwLoggedOut" }] }), "1"),
            Err(FetchError::Blocked)
        ));
        assert!(matches!(
            parse_tweet_result(
                json!({ "errors": [{ "code": 88, "message": "Rate limit exceeded" }] }),
                "1"
            ),
            Err(FetchError::Transient(_))
        ));
        assert!(matches!(
            parse_tweet_result(
                json!({ "errors": [{ "code": 32, "message": "Could not authenticate you" }] }),
                "1"
            ),
            Err(FetchError::Blocked)
        ));
        assert!(matches!(
            parse_tweet_result(
                json!({ "errors": [{ "code": 144, "message": "No status found with that ID." }] }),
                "1"
            ),
            Err(FetchError::NotFound)
        ));
        assert!(matches!(
            parse_tweet_result(
                json!({ "errors": [{ "code": 999, "message": "Query: Unspecified" }] }),
                "1"
            ),
            Err(FetchError::Site {
                site: "twitter",
                ..
            })
        ));

        let mut ok_with_empty_errors = conversation(tweet_result());
        ok_with_empty_errors["errors"] = json!([]);
        assert!(parse_tweet_result(ok_with_empty_errors, "2083868672721039569").is_ok());
    }

    #[test]
    fn uses_note_tweet_full_text_and_entities() {
        let mut tweet = tweet_result();
        tweet["legacy"]["full_text"] = json!("truncated preview…");
        tweet["note_tweet"] = json!({
            "note_tweet_results": {
                "result": {
                    "text": "full longform post with link https://t.co/long123",
                    "entity_set": {
                        "urls": [{
                            "url": "https://t.co/long123",
                            "expanded_url": "https://example.com/full"
                        }]
                    }
                }
            }
        });
        let parsed = extract_tweet(tweet).unwrap();
        let fetched: crate::site::Fetched = parsed.into();
        assert_eq!(
            fetched.content,
            "full longform post with link https://example.com/full"
        );
    }

    #[test]
    fn parses_graphql_text_only_tweet_without_extended_entities() {
        let mut tweet = tweet_result();
        tweet["legacy"]
            .as_object_mut()
            .unwrap()
            .remove("extended_entities");
        tweet["legacy"].as_object_mut().unwrap().remove("entities");
        tweet["legacy"]["full_text"] = json!("plain text tweet");
        let parsed = extract_tweet(tweet).unwrap();
        let fetched: crate::site::Fetched = parsed.into();
        assert_eq!(fetched.content, "plain text tweet");
        assert!(fetched.media.is_empty());
    }
}
