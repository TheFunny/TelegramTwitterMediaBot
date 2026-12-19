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

/// Public web client Bearer token shared by anonymous guest and logged-in
/// x.com GraphQL requests.
pub(super) const PUBLIC_BEARER: &str = "Bearer AAAAAAAAAAAAAAAAAAAAANRILgAAAAAAnNwIzUejRCOuH5E6I8xnZz4puTs%3D1Zv7ttfk8LF81IUq16cHjhLTvJu4FA33AGWWjCpTnA";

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
    json!({
        "rweb_video_screen_enabled": false,
        "profile_label_improvements_pcf_label_in_post_enabled": true,
        "rweb_tipjar_consumption_enabled": true,
        "verified_phone_label_enabled": false,
        "creator_subscriptions_tweet_preview_api_enabled": true,
        "responsive_web_graphql_timeline_navigation_enabled": true,
        "responsive_web_graphql_skip_user_profile_image_extensions_enabled": false,
        "premium_content_api_read_enabled": false,
        "communities_web_enable_tweet_community_results_fetch": true,
        "c9s_tweet_anatomy_moderator_badge_enabled": true,
        "responsive_web_grok_analyze_button_fetch_trends_enabled": false,
        "responsive_web_grok_analyze_post_followups_enabled": true,
        "responsive_web_jetfuel_frame": false,
        "responsive_web_grok_share_attachment_enabled": true,
        "articles_preview_enabled": true,
        "responsive_web_edit_tweet_api_enabled": true,
        "graphql_is_translatable_rweb_tweet_is_translatable_enabled": true,
        "view_counts_everywhere_api_enabled": true,
        "longform_notetweets_consumption_enabled": true,
        "responsive_web_twitter_article_tweet_consumption_enabled": true,
        "tweet_awards_web_tipping_enabled": false,
        "responsive_web_grok_show_grok_translated_post": false,
        "responsive_web_grok_analysis_button_from_backend": true,
        "creator_subscriptions_quote_tweet_preview_enabled": false,
        "freedom_of_speech_not_reach_fetch_enabled": true,
        "standardized_nudges_misinfo": true,
        "tweet_with_visibility_results_prefer_gql_limited_actions_policy_enabled": true,
        "longform_notetweets_rich_text_read_enabled": true,
        "longform_notetweets_inline_media_enabled": true,
        "responsive_web_grok_image_annotation_enabled": true,
        "responsive_web_enhance_cards_enabled": false,
    })
    .to_string()
});

/// Whether the authenticated fallback is available.
pub fn enabled() -> bool {
    AUTH_TOKEN.is_some()
}

/// Fetches a tweet as the logged-in user via the private GraphQL API.
/// Returns the syndication-shaped [`Tweet`] (media included for NSFW posts).
pub async fn fetch(id: &str) -> Result<Tweet, FetchError> {
    let token = AUTH_TOKEN.as_deref().ok_or(FetchError::Sensitive)?;
    // 16 random bytes as 32 hex chars: X rejects ct0 values of any other
    // length with 403 code 353 ("matching csrf cookie and header").
    let ct0: String = (0..16)
        .map(|_| format!("{:02x}", rand::random::<u8>()))
        .collect();

    let vars = variables(id).to_string();
    let response = crate::site::CLIENT
        .get(format!(
            "https://x.com/i/api/graphql/{TWEET_DETAIL_QUERY_ID}/TweetDetail"
        ))
        .query(&[
            ("variables", vars.as_str()),
            ("features", FEATURES_JSON.as_str()),
        ])
        .header("authorization", PUBLIC_BEARER)
        .header("x-csrf-token", &ct0)
        .header("x-twitter-auth-type", "OAuth2Session")
        .header("cookie", format!("auth_token={token}; ct0={ct0}"))
        .header("x-twitter-client-language", "en")
        .header("x-twitter-active-user", "yes")
        .header("referer", "https://x.com/")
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
    let syndication_shape = to_syndication_shape(result).ok_or_else(|| {
        FetchError::Json(serde_json::Error::io(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "missing tweet fields in GraphQL response",
        )))
    })?;
    Tweet::from_syndication_value(syndication_shape).map_err(FetchError::Json)
}

pub(super) fn classify_graphql_errors(errors: &[Value]) -> FetchError {
    let messages: Vec<&str> = errors
        .iter()
        .filter_map(|e| e.get("message").and_then(|m| m.as_str()))
        .filter(|m| !m.trim().is_empty())
        .collect();
    let joined = if messages.is_empty() {
        "unknown GraphQL error".to_string()
    } else {
        messages.join("; ")
    };
    let lower = joined.to_ascii_lowercase();
    let codes: Vec<i64> = errors
        .iter()
        .filter_map(|e| e.get("code").and_then(Value::as_i64))
        .collect();

    if codes.iter().any(|c| matches!(c, 88 | 130 | 131))
        || lower.contains("rate limit")
        || lower.contains("over capacity")
        || lower.contains("internal error")
    {
        FetchError::Transient(joined)
    } else if codes.iter().any(|c| matches!(c, 32 | 64 | 215 | 326 | 353))
        || lower.contains("authenticate")
        || lower.contains("authorization")
        || lower.contains("nsfwloggedout")
        || lower.contains("denied")
        || lower.contains("forbidden")
        || lower.contains("suspended")
    {
        FetchError::Blocked
    } else if codes.iter().any(|c| matches!(c, 34 | 144))
        || lower.contains("no status found")
        || lower.contains("not found")
        || lower.contains("does not exist")
    {
        FetchError::NotFound
    } else {
        FetchError::Site {
            site: "twitter",
            error: joined.into(),
        }
    }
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
                return normalize_tweet_result(result);
            }
        }
    }
    Err(FetchError::NotFound)
}

/// Unwraps TweetTombstone/TweetUnavailable errors, the
/// TweetWithVisibilityResults wrapper and retweets, returning the
/// `{core, legacy, ...}` tweet object without cloning the JSON subtree.
fn normalize_tweet_result(result: &mut Value) -> Result<Value, FetchError> {
    let tweet = unwrap_tweet_result(result)?;
    // A retweet's media lives on the original tweet, which may itself be
    // wrapped (e.g. TweetWithVisibilityResults) or tombstoned.
    if let Some(original) = tweet.pointer_mut("/legacy/retweeted_status_result/result") {
        return Ok(unwrap_tweet_result(original)?.take());
    }
    Ok(tweet.take())
}

fn unwrap_tweet_result(mut result: &mut Value) -> Result<&mut Value, FetchError> {
    loop {
        match result.get("__typename").and_then(|t| t.as_str()) {
            Some("TweetTombstone") => {
                let text = result
                    .pointer("/tombstone/text/text")
                    .and_then(|t| t.as_str())
                    .unwrap_or("tweet is unavailable");
                log::debug!("twitter auth fetch: tombstone: {text}");
                return Err(FetchError::NotFound);
            }
            Some("TweetUnavailable") => {
                let reason = result
                    .get("reason")
                    .and_then(|r| r.as_str())
                    .unwrap_or("unknown");
                log::debug!("twitter auth fetch: tweet unavailable: {reason}");
                return Err(FetchError::NotFound);
            }
            _ => {}
        }

        // TweetWithVisibilityResults (e.g. limited replies) nests the real tweet.
        if result.get("tweet").is_none() {
            return Ok(result);
        }
        result = result.get_mut("tweet").expect("checked present");
    }
}

fn take_user_field(user: &mut Value, field: &str) -> Option<Value> {
    if let Some(v) = user
        .get_mut("core")
        .and_then(|c| c.get_mut(field))
        .filter(|v| !v.is_null())
    {
        return Some(v.take());
    }
    if let Some(v) = user
        .get_mut("legacy")
        .and_then(|l| l.get_mut(field))
        .filter(|v| !v.is_null())
    {
        return Some(v.take());
    }
    user.get_mut(field)
        .filter(|v| !v.is_null())
        .map(Value::take)
}

/// Maps a GraphQL `{core, legacy, ...}` tweet onto the syndication JSON
/// shape [`Tweet::from_syndication_value`] parses, moving subtrees out with
/// `Value::take` instead of cloning them.
pub(super) fn to_syndication_shape(mut tweet: Value) -> Option<Value> {
    if !tweet.get("legacy").is_some_and(Value::is_object) {
        return None;
    }
    // Newer TweetDetail responses moved `name` and `screen_name` from
    // `user_results.result.legacy` into `user_results.result.core`; check
    // `core` first and fall back to `legacy` (matching nazurin's
    // `normalize_user`) so both API shapes parse cleanly.
    let (name, screen_name) = {
        let user = tweet.pointer_mut("/core/user_results/result")?;
        let name = take_user_field(user, "name")?;
        let screen_name = take_user_field(user, "screen_name")?;
        (name, screen_name)
    };
    let (note_text, note_entities) =
        match tweet.pointer_mut("/note_tweet/note_tweet_results/result") {
            Some(note) => {
                let text = note
                    .get_mut("text")
                    .filter(|v| v.as_str().is_some_and(|s| !s.is_empty()))
                    .map(Value::take);
                let entities = if text.is_some() {
                    note.get_mut("entity_set")
                        .filter(|v| v.is_object())
                        .map(Value::take)
                } else {
                    None
                };
                (text, entities)
            }
            None => (None, None),
        };
    let mut legacy = tweet.get_mut("legacy")?.take();
    let id_str = legacy
        .get_mut("id_str")
        .filter(|v| !v.is_null())
        .map(Value::take)
        .or_else(|| tweet.get_mut("rest_id").map(Value::take))
        .unwrap_or(Value::Null);
    let text = note_text
        .or_else(|| legacy.get_mut("full_text").map(Value::take))
        .unwrap_or(Value::Null);
    let possibly_sensitive = legacy
        .get_mut("possibly_sensitive")
        .map(Value::take)
        .unwrap_or(Value::Null);
    let entities = note_entities
        .or_else(|| {
            legacy
                .get_mut("entities")
                .filter(|v| v.is_object())
                .map(Value::take)
        })
        .unwrap_or_else(|| json!({}));
    let media_details = legacy
        .pointer_mut("/extended_entities/media")
        .filter(|v| v.is_array())
        .map(Value::take)
        .unwrap_or_else(|| json!([]));
    Some(json!({
        "id_str": id_str,
        "text": text,
        "user": {
            "name": name,
            "screen_name": screen_name,
        },
        "possibly_sensitive": possibly_sensitive,
        "entities": entities,
        "mediaDetails": media_details,
    }))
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
        let shape = to_syndication_shape(result).unwrap();
        let tweet = Tweet::from_syndication_value(shape).unwrap();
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
            let shape = to_syndication_shape(raw).unwrap();
            let tweet = Tweet::from_syndication_value(shape).unwrap();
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
        assert!(to_syndication_shape(result).is_some());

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
        let shape = to_syndication_shape(tweet).unwrap();
        let parsed = Tweet::from_syndication_value(shape).unwrap();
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
        let shape = to_syndication_shape(tweet).unwrap();
        let parsed = Tweet::from_syndication_value(shape).unwrap();
        let fetched: crate::site::Fetched = parsed.into();
        assert_eq!(fetched.content, "plain text tweet");
        assert!(fetched.media.is_empty());
    }
}
