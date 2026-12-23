//! Shared X/Twitter GraphQL helpers used by both the anonymous guest client
//! ([`super::guest`]) and the authenticated `TweetDetail` fallback
//! ([`super::auth`]).
//!
//! Centralizes the shared web client headers, common feature flags, GraphQL
//! error classification, visibility-wrapper / retweet / tombstone unwrapping,
//! and direct GraphQL → [`Tweet`] extraction without any synthetic JSON
//! round-trip.

use serde_json::{Map, Value, json};

use crate::site::FetchError;

use super::interface::Tweet;
use super::model::{Entities, MediaEntity, TweetPayload};

/// Public web client Bearer token shared by anonymous guest and logged-in
/// x.com GraphQL requests.
pub(super) const PUBLIC_BEARER: &str = "Bearer AAAAAAAAAAAAAAAAAAAAANRILgAAAAAAnNwIzUejRCOuH5E6I8xnZz4puTs%3D1Zv7ttfk8LF81IUq16cHjhLTvJu4FA33AGWWjCpTnA";

/// Common GraphQL feature flags shared between `TweetResultByRestId` and
/// `TweetDetail`. Endpoint-specific flags are merged on top via
/// [`features_json_with`].
fn base_features() -> Map<String, Value> {
    let Value::Object(map) = json!({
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
        "longform_notetweets_rich_text_read_enabled": true,
        "longform_notetweets_inline_media_enabled": true,
        "rweb_tipjar_consumption_enabled": true,
        "verified_phone_label_enabled": false,
        "responsive_web_graphql_skip_user_profile_image_extensions_enabled": false,
        "responsive_web_graphql_timeline_navigation_enabled": true,
        "responsive_web_enhance_cards_enabled": false,
    }) else {
        unreachable!("base_features literal is always a JSON object");
    };
    map
}

/// Builds a serialized GraphQL `features` JSON string from the shared base
/// flags plus endpoint-specific overrides.
pub(super) fn features_json_with(extra: &[(&str, bool)]) -> String {
    let mut map = base_features();
    for &(k, v) in extra {
        map.insert(k.to_string(), Value::Bool(v));
    }
    Value::Object(map).to_string()
}

/// Builds a GET request to an x.com GraphQL endpoint with the shared web
/// client headers.
pub(super) fn graphql_request(url: String) -> reqwest::RequestBuilder {
    crate::site::CLIENT
        .get(url)
        .header("authorization", PUBLIC_BEARER)
        .header("x-twitter-client-language", "en")
        .header("x-twitter-active-user", "yes")
        .header("referer", "https://x.com/")
}

/// Controls how `TweetTombstone` and `TweetUnavailable` nodes are classified.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum TombstonePolicy {
    /// Anonymous guest fetches treat bare/age-restricted tombstones and
    /// `NsfwLoggedOut`/age-gated unavailables as [`FetchError::Sensitive`] so
    /// the caller can fall back to the logged-in endpoint.
    Guest,
    /// Authenticated fetches have already logged in, so any tombstone or
    /// unavailable node is final [`FetchError::NotFound`].
    Auth,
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

/// Unwraps `TweetTombstone`/`TweetUnavailable` errors, the
/// `TweetWithVisibilityResults` wrapper, and retweets, returning the
/// `{core, legacy, ...}` tweet object without cloning the JSON subtree.
pub(super) fn normalize_tweet_result(
    result: &mut Value,
    policy: TombstonePolicy,
) -> Result<Value, FetchError> {
    let tweet = unwrap_tweet_result(result, policy)?;
    // A retweet's media lives on the original tweet, which may itself be
    // wrapped (e.g. TweetWithVisibilityResults) or tombstoned.
    if let Some(original) = tweet.pointer_mut("/legacy/retweeted_status_result/result") {
        return Ok(unwrap_tweet_result(original, policy)?.take());
    }
    Ok(tweet.take())
}

fn unwrap_tweet_result(
    mut result: &mut Value,
    policy: TombstonePolicy,
) -> Result<&mut Value, FetchError> {
    let label = match policy {
        TombstonePolicy::Guest => "twitter guest",
        TombstonePolicy::Auth => "twitter auth",
    };
    loop {
        match result.get("__typename").and_then(Value::as_str) {
            Some("TweetTombstone") => {
                let reason = result
                    .pointer("/tombstone/text/text")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if policy == TombstonePolicy::Guest
                    && (reason.is_empty() || reason.to_ascii_lowercase().contains("age-restricted"))
                {
                    return Err(FetchError::Sensitive);
                }
                let display = if reason.is_empty() {
                    "tweet is unavailable"
                } else {
                    reason
                };
                log::debug!("{label} fetch: tombstone: {display}");
                return Err(FetchError::NotFound);
            }
            Some("TweetUnavailable") => {
                let reason = result
                    .get("reason")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown");
                if policy == TombstonePolicy::Guest {
                    let lower = reason.to_ascii_lowercase();
                    if lower.contains("nsfw") || lower.contains("age") {
                        return Err(FetchError::Sensitive);
                    }
                }
                log::debug!("{label} fetch: tweet unavailable: {reason}");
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

fn take_string(value: Option<&mut Value>) -> Option<String> {
    match value?.take() {
        Value::String(s) => Some(s),
        _ => None,
    }
}

fn take_user_string(user: &mut Value, field: &str) -> Option<String> {
    if let Some(s) = take_string(user.get_mut("core").and_then(|c| c.get_mut(field))) {
        return Some(s);
    }
    if let Some(s) = take_string(user.get_mut("legacy").and_then(|l| l.get_mut(field))) {
        return Some(s);
    }
    take_string(user.get_mut(field))
}

fn missing_tweet_fields() -> FetchError {
    FetchError::Json(serde_json::Error::io(std::io::Error::new(
        std::io::ErrorKind::InvalidData,
        "missing tweet fields in GraphQL response",
    )))
}

/// Extracts a normalized [`Tweet`] directly from a GraphQL `{core, legacy, ...}`
/// tweet object, moving strings and entity arrays out with `Value::take`.
pub(super) fn extract_tweet(mut tweet: Value) -> Result<Tweet, FetchError> {
    if !tweet.get("legacy").is_some_and(Value::is_object) {
        return Err(missing_tweet_fields());
    }
    // Newer GraphQL responses moved `name` and `screen_name` from
    // `user_results.result.legacy` into `user_results.result.core`; check
    // `core` first and fall back to `legacy` so both API shapes parse cleanly.
    let (author_name, author_screen_name) = {
        let user = tweet
            .pointer_mut("/core/user_results/result")
            .ok_or_else(missing_tweet_fields)?;
        let name = take_user_string(user, "name").ok_or_else(missing_tweet_fields)?;
        let screen_name = take_user_string(user, "screen_name").ok_or_else(missing_tweet_fields)?;
        (name, screen_name)
    };

    let (note_text, note_entities) =
        match tweet.pointer_mut("/note_tweet/note_tweet_results/result") {
            Some(note) => {
                let text = note
                    .get_mut("text")
                    .filter(|v| v.as_str().is_some_and(|s| !s.is_empty()))
                    .and_then(|v| take_string(Some(v)));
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

    let mut legacy = tweet
        .get_mut("legacy")
        .map(Value::take)
        .ok_or_else(missing_tweet_fields)?;
    let id_str = take_string(legacy.get_mut("id_str"))
        .or_else(|| take_string(tweet.get_mut("rest_id")))
        .ok_or_else(missing_tweet_fields)?;
    let text = note_text
        .or_else(|| take_string(legacy.get_mut("full_text")))
        .ok_or_else(missing_tweet_fields)?;
    let possibly_sensitive = legacy
        .get("possibly_sensitive")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let entities_val = note_entities.or_else(|| {
        legacy
            .get_mut("entities")
            .filter(|v| v.is_object())
            .map(Value::take)
    });
    let urls = match entities_val {
        Some(v) => serde_json::from_value::<Entities>(v)?.urls,
        None => Vec::new(),
    };
    let media = match legacy
        .pointer_mut("/extended_entities/media")
        .filter(|v| v.is_array())
        .map(Value::take)
    {
        Some(v) => serde_json::from_value::<Vec<MediaEntity>>(v)?,
        None => Vec::new(),
    };

    Ok(Tweet::from_payload(TweetPayload {
        id_str,
        text,
        author_name,
        author_screen_name,
        possibly_sensitive,
        urls,
        media,
    }))
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use serde_json::json;

    pub(in super::super) fn sample_tweet_result() -> Value {
        json!({
            "__typename": "Tweet",
            "rest_id": "2083868672721039569",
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
                "entities": { "urls": [] },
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

    #[test]
    fn normalize_unwraps_visibility_wrapper_and_retweet() {
        let mut wrapped = json!({
            "__typename": "TweetWithVisibilityResults",
            "tweet": sample_tweet_result()
        });
        let unwrapped = normalize_tweet_result(&mut wrapped, TombstonePolicy::Auth).unwrap();
        assert_eq!(unwrapped.get("__typename").unwrap(), "Tweet");

        let mut rt = sample_tweet_result();
        rt["legacy"]["retweeted_status_result"] = json!({
            "result": {
                "__typename": "TweetWithVisibilityResults",
                "tweet": sample_tweet_result()
            }
        });
        let unwrapped_rt = normalize_tweet_result(&mut rt, TombstonePolicy::Auth).unwrap();
        assert!(
            unwrapped_rt
                .pointer("/legacy/retweeted_status_result")
                .is_none()
        );
        assert_eq!(unwrapped_rt.get("__typename").unwrap(), "Tweet");
        assert!(extract_tweet(unwrapped_rt).is_ok());

        let mut rt_tombstone = sample_tweet_result();
        rt_tombstone["legacy"]["retweeted_status_result"] = json!({
            "result": { "__typename": "TweetTombstone", "tombstone": {} }
        });
        assert!(matches!(
            normalize_tweet_result(&mut rt_tombstone, TombstonePolicy::Auth),
            Err(FetchError::NotFound)
        ));

        // Auth policy maps TweetUnavailable (even NsfwLoggedOut) to final NotFound,
        // while Guest policy treats it as Sensitive to trigger auth fallback.
        for (policy, expect_sensitive) in [
            (TombstonePolicy::Guest, true),
            (TombstonePolicy::Auth, false),
        ] {
            let mut unavailable = json!({
                "__typename": "TweetUnavailable",
                "reason": "NsfwLoggedOut"
            });
            let err = normalize_tweet_result(&mut unavailable, policy).unwrap_err();
            if expect_sensitive {
                assert!(matches!(err, FetchError::Sensitive), "got {err:?}");
            } else {
                assert!(matches!(err, FetchError::NotFound), "got {err:?}");
            }
        }
    }

    #[test]
    fn extract_tweet_fallbacks_and_missing_fields() {
        // 1. Missing `legacy.id_str` falls back to `rest_id`.
        let mut no_id_str = sample_tweet_result();
        no_id_str["legacy"]
            .as_object_mut()
            .unwrap()
            .remove("id_str");
        let fetched: crate::site::Fetched = extract_tweet(no_id_str).unwrap().into();
        assert_eq!(
            fetched.source_url,
            "https://x.com/nsfw_author/status/2083868672721039569"
        );

        // 2. Empty `note_tweet.text` falls back to `legacy.full_text` and legacy entities.
        let mut empty_note = sample_tweet_result();
        empty_note["legacy"]["full_text"] = json!("legacy https://t.co/leg");
        empty_note["legacy"]["entities"] = json!({
            "urls": [{ "url": "https://t.co/leg", "expanded_url": "https://example.com/leg" }]
        });
        empty_note["note_tweet"] = json!({
            "note_tweet_results": {
                "result": {
                    "text": "",
                    "entity_set": { "urls": [] }
                }
            }
        });
        let fetched: crate::site::Fetched = extract_tweet(empty_note).unwrap().into();
        assert_eq!(fetched.content, "legacy https://example.com/leg");

        // 3. `note_tweet` without `entity_set` falls back to `legacy.entities`.
        let mut note_no_entities = sample_tweet_result();
        note_no_entities["legacy"]["entities"] = json!({
            "urls": [{ "url": "https://t.co/n1", "expanded_url": "https://example.com/n1" }]
        });
        note_no_entities["note_tweet"] = json!({
            "note_tweet_results": {
                "result": { "text": "note https://t.co/n1" }
            }
        });
        let fetched: crate::site::Fetched = extract_tweet(note_no_entities).unwrap().into();
        assert_eq!(fetched.content, "note https://example.com/n1");

        // 4. Missing required fields return FetchError::Json.
        for bad in [
            json!({}),
            json!({ "legacy": { "id_str": "1", "full_text": "hi" } }),
            json!({
                "core": { "user_results": { "result": { "legacy": { "name": "A", "screen_name": "a" } } } },
                "legacy": { "id_str": "1" }
            }),
        ] {
            assert!(
                matches!(extract_tweet(bad), Err(FetchError::Json(_))),
                "expected Json error for malformed tweet"
            );
        }
    }

    #[test]
    fn extract_tweet_supports_user_core_note_tweet_and_text_only() {
        // 1. User `name` and `screen_name` in `core` instead of `legacy`.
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
            let mut raw = sample_tweet_result();
            raw["core"]["user_results"]["result"] = user_result;
            let fetched: crate::site::Fetched = extract_tweet(raw).unwrap().into();
            assert_eq!(
                fetched.source_url,
                "https://x.com/core_author/status/2083868672721039569"
            );
            assert!(fetched.caption.contains("Core Name"), "{}", fetched.caption);
        }

        // 2. Longform `note_tweet` replaces truncated `legacy.full_text` and entities.
        let mut note = sample_tweet_result();
        note["legacy"]["full_text"] = json!("truncated preview…");
        note["note_tweet"] = json!({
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
        let fetched: crate::site::Fetched = extract_tweet(note).unwrap().into();
        assert_eq!(
            fetched.content,
            "full longform post with link https://example.com/full"
        );

        // 3. Text-only tweet without `entities` / `extended_entities`.
        let mut text_only = sample_tweet_result();
        text_only["legacy"]
            .as_object_mut()
            .unwrap()
            .remove("extended_entities");
        text_only["legacy"]
            .as_object_mut()
            .unwrap()
            .remove("entities");
        text_only["legacy"]["full_text"] = json!("plain text tweet");
        let fetched: crate::site::Fetched = extract_tweet(text_only).unwrap().into();
        assert_eq!(fetched.content, "plain text tweet");
        assert!(fetched.media.is_empty());
    }

    #[test]
    fn classify_graphql_errors_maps_by_meaning() {
        for err_obj in [
            json!({ "code": 88, "message": "Rate limit exceeded" }),
            json!({ "code": 130, "message": "Over capacity" }),
            json!({ "code": 131, "message": "Internal error" }),
            json!({ "message": "Service over capacity" }),
        ] {
            assert!(
                matches!(
                    classify_graphql_errors(&[err_obj]),
                    FetchError::Transient(_)
                ),
                "expected Transient"
            );
        }
        for err_obj in [
            json!({ "message": "NsfwLoggedOut" }),
            json!({ "code": 32, "message": "Could not authenticate you" }),
            json!({ "code": 64, "message": "Account suspended" }),
            json!({ "code": 326, "message": "Locked" }),
            json!({ "code": 353, "message": "CSRF" }),
            json!({ "message": "User has been suspended" }),
        ] {
            assert!(
                matches!(classify_graphql_errors(&[err_obj]), FetchError::Blocked),
                "expected Blocked"
            );
        }
        for err_obj in [
            json!({ "code": 34, "message": "Sorry, that page does not exist" }),
            json!({ "code": 144, "message": "No status found with that ID." }),
            json!({ "message": "Tweet does not exist" }),
        ] {
            assert!(
                matches!(classify_graphql_errors(&[err_obj]), FetchError::NotFound),
                "expected NotFound"
            );
        }
        assert!(matches!(
            classify_graphql_errors(&[json!({ "code": 999, "message": "Query: Unspecified" })]),
            FetchError::Site {
                site: "twitter",
                ..
            }
        ));
        assert!(matches!(
            classify_graphql_errors(&[]),
            FetchError::Site {
                site: "twitter",
                error
            } if error.to_string() == "unknown GraphQL error"
        ));
    }
}
