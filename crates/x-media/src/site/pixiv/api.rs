//! Native pixiv app-API client (replaces pixiv3-rs).
//!
//! Token exchange against `oauth.secure.pixiv.net` and illust detail against
//! `app-api.pixiv.net`, deserialized with the kept `model.rs` types. Ugoira
//! frame extraction and MP4 encoding live in [`super::ugoira`].

use super::interface::Illustration;
use super::model::{IllustrationModel, UgoiraMetadataModel};
use super::ugoira;
use crate::media::{Media, MediaSource};
use crate::site::{ExpiringToken, FetchError};
use std::env;
use std::path::PathBuf;
use std::sync::LazyLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

const AUTH_TOKEN_URL: &str = "https://oauth.secure.pixiv.net/auth/token";
const APP_API_URL: &str = "https://app-api.pixiv.net";
const CLIENT_ID: &str = "MOBrBDS8blbauoSck0ZfDbtuzpyT";
const CLIENT_SECRET: &str = "lsACyCD94FhDUtGTXi3QzcFE2uU1hqtDaKeqrdwj";
const AUTH_USER_AGENT: &str = "PixivAndroidApp/5.0.234 (Android 11; Pixel 5)";
const APP_USER_AGENT: &str = "PixivIOSApp/7.13.3 (iOS 14.6; iPhone13,2)";
/// Token refresh safe margin (seconds).
const TOKEN_REFRESH_SAFE_MARGIN: u64 = 300;

fn pixiv_api_error(message: impl Into<String>) -> FetchError {
    FetchError::Site {
        site: "pixiv",
        error: message.into().into(),
    }
}

fn extract_api_error(json: &serde_json::Value, fallback: &str) -> String {
    [
        json.pointer("/error/user_message"),
        json.pointer("/error/message"),
        json.get("error"),
        json.get("message"),
    ]
    .into_iter()
    .flatten()
    .filter_map(|v| v.as_str())
    .map(str::trim)
    .find(|s| !s.is_empty())
    .unwrap_or(fallback)
    .to_string()
}

/// Native pixiv app-API client.
pub struct PixivAPI {
    refresh_token: String,
    access_token: ExpiringToken<String>,
}

impl PixivAPI {
    pub fn new(refresh_token: String) -> Self {
        Self {
            refresh_token,
            access_token: ExpiringToken::new(),
        }
    }

    fn invalidate_access_token(&self, failed_token: &str) {
        self.access_token.invalidate_if_eq(failed_token);
    }

    /// Returns a valid access token, exchanging the refresh token when none
    /// is cached or it has expired.
    pub async fn get_access_token(&self) -> Result<String, FetchError> {
        self.access_token
            .get_or_refresh(|| async {
                let response = crate::site::CLIENT
                    .post(AUTH_TOKEN_URL)
                    .form(&[
                        ("client_id", CLIENT_ID),
                        ("client_secret", CLIENT_SECRET),
                        ("grant_type", "refresh_token"),
                        ("include_policy", "true"),
                        ("refresh_token", &self.refresh_token),
                    ])
                    .header("User-Agent", AUTH_USER_AGENT)
                    .send()
                    .await?;
                if !response.status().is_success() {
                    return Err(crate::site::status_error("pixiv", &response));
                }
                let json: serde_json::Value = crate::site::response_json(response, "pixiv").await?;
                let access_token = json
                    .get("access_token")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| {
                        pixiv_api_error(extract_api_error(&json, "invalid token response"))
                    })?
                    .to_string();
                let expires_in = json
                    .get("expires_in")
                    .and_then(|v| v.as_u64())
                    .filter(|&sec| sec > 0)
                    .unwrap_or(3600);
                let ttl = Duration::from_secs(expires_in.saturating_sub(TOKEN_REFRESH_SAFE_MARGIN));
                Ok((access_token, ttl))
            })
            .await
    }

    async fn authed_request_with<GetToken, GetTokenFut, SendReq, SendReqFut, R>(
        &self,
        mut get_token: GetToken,
        mut send_once: SendReq,
        is_unauthorized: impl Fn(&R) -> bool,
    ) -> Result<R, FetchError>
    where
        GetToken: FnMut() -> GetTokenFut,
        GetTokenFut: std::future::Future<Output = Result<String, FetchError>>,
        SendReq: FnMut(String) -> SendReqFut,
        SendReqFut: std::future::Future<Output = Result<R, FetchError>>,
    {
        let token = get_token().await?;
        let response = send_once(token.clone()).await?;
        if is_unauthorized(&response) {
            self.invalidate_access_token(&token);
            let refreshed = get_token().await?;
            return send_once(refreshed).await;
        }
        Ok(response)
    }

    async fn authed_get(&self, url: &str) -> Result<reqwest::Response, FetchError> {
        self.authed_request_with(
            || self.get_access_token(),
            |token| async move {
                Ok(crate::site::CLIENT
                    .get(url)
                    .header("app-os", "ios")
                    .header("app-os-version", "14.6")
                    .header("User-Agent", APP_USER_AGENT)
                    .bearer_auth(&token)
                    .send()
                    .await?)
            },
            |response| response.status() == reqwest::StatusCode::UNAUTHORIZED,
        )
        .await
    }

    /// Fetches illust detail from the app API.
    pub async fn illust_detail(&self, illust_id: u64) -> Result<IllustrationModel, FetchError> {
        let response = self
            .authed_get(&format!(
                "{APP_API_URL}/v1/illust/detail?illust_id={illust_id}"
            ))
            .await?;
        if !response.status().is_success() {
            return Err(crate::site::status_error("pixiv", &response));
        }
        let mut json: serde_json::Value = crate::site::response_json(response, "pixiv").await?;
        if json.get("error").is_some() {
            return Err(pixiv_api_error(extract_api_error(
                &json,
                "illust detail failed",
            )));
        }
        let illust = json
            .get_mut("illust")
            .map(serde_json::Value::take)
            .ok_or_else(|| pixiv_api_error("missing illust in response"))?;
        Ok(serde_json::from_value(illust)?)
    }

    pub async fn fetch(&self, illust_id: u64) -> Result<Illustration, FetchError> {
        let model = self.illust_detail(illust_id).await?;
        let mut illustration = Illustration::from_model(&model);
        if model.r#type == "ugoira" {
            // Real ugoira support: download the frame zip and encode an MP4.
            // Without ffmpeg the post stays unsupported (empty media, like
            // Python) — but a *failed* download/encode is reported instead:
            // a ugoira post has no static image to fall back to, so
            // swallowing it would present a transient zip-download error as
            // "this post has no media", with the retries skipped.
            match self.ugoira_video(illust_id).await {
                Ok(Some((mp4_path, keep_alive))) => {
                    let thumbnail_url = (!model.image_urls.medium.is_empty())
                        .then(|| model.image_urls.medium.clone());
                    illustration.media.push(Media::Video {
                        source: MediaSource::local(mp4_path, std::sync::Arc::new(keep_alive)),
                        thumbnail_url,
                        fallback_url: None,
                    });
                }
                Ok(None) => {}
                Err(e) => {
                    log::error!("ugoira encode failed for [key=pixiv:{illust_id}]: {e}");
                    return Err(e);
                }
            }
        }
        Ok(illustration)
    }

    async fn ugoira_metadata(&self, illust_id: u64) -> Result<UgoiraMetadataModel, FetchError> {
        let response = self
            .authed_get(&format!(
                "{APP_API_URL}/v1/ugoira/metadata?illust_id={illust_id}"
            ))
            .await?;
        if !response.status().is_success() {
            return Err(crate::site::status_error("pixiv", &response));
        }
        let mut json: serde_json::Value = crate::site::response_json(response, "pixiv").await?;
        if json.get("error").is_some() {
            return Err(pixiv_api_error(extract_api_error(
                &json,
                "ugoira metadata failed",
            )));
        }
        let metadata = json
            .get_mut("ugoira_metadata")
            .map(serde_json::Value::take)
            .ok_or_else(|| pixiv_api_error("missing ugoira_metadata"))?;
        Ok(serde_json::from_value(metadata)?)
    }

    async fn ugoira_video(
        &self,
        illust_id: u64,
    ) -> Result<Option<(PathBuf, tempfile::TempDir)>, FetchError> {
        if crate::site::ffmpeg_missing() {
            return Ok(None);
        }
        let metadata = self.ugoira_metadata(illust_id).await?;
        ugoira::encode_ugoira(illust_id, metadata).await
    }
}

fn trim_token(raw: Option<String>) -> Option<String> {
    raw.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

fn refresh_token_from_env() -> Option<String> {
    trim_token(env::var("PIXIV_REFRESH_TOKEN").ok())
}

/// pixiv3-rs replacement: `None` when `PIXIV_REFRESH_TOKEN` is unset or empty
/// (compose injects an empty string for a blank `.env` value; an empty token
/// must mean "not configured" instead of being sent to OAuth).
static PIXIV_CLIENT: LazyLock<Option<PixivAPI>> =
    LazyLock::new(|| refresh_token_from_env().map(PixivAPI::new));

/// Set at startup when the login validation fails; pixiv stays disabled until
/// the next process start.
static DISABLED: AtomicBool = AtomicBool::new(false);

pub fn enabled() -> bool {
    !DISABLED.load(Ordering::Relaxed) && is_configured()
}

pub fn is_configured() -> bool {
    PIXIV_CLIENT.is_some()
}

/// Permanently disables pixiv until the next process start (or `/recheck_pixiv`).
pub fn disable() {
    DISABLED.store(true, Ordering::Relaxed);
}

/// Clears any cached token, re-exchanges `PIXIV_REFRESH_TOKEN`, and re-enables
/// Pixiv on success.
pub async fn recheck() -> Result<(), FetchError> {
    let Some(client) = PIXIV_CLIENT.as_ref() else {
        return Err(FetchError::Disabled { site: "pixiv" });
    };
    client.access_token.clear();
    client.get_access_token().await?;
    DISABLED.store(false, Ordering::Relaxed);
    Ok(())
}

/// Forces the refresh-token → access-token exchange now, surfacing invalid
/// tokens and network errors. Called once at bot startup; on failure the bot
/// calls [`disable`].
pub async fn validate() -> Result<(), FetchError> {
    match PIXIV_CLIENT.as_ref() {
        None => Err(FetchError::Disabled { site: "pixiv" }),
        Some(client) => {
            client.get_access_token().await?;
            Ok(())
        }
    }
}

pub async fn fetch(illust_id: u64) -> Result<Illustration, FetchError> {
    let client = PIXIV_CLIENT
        .as_ref()
        .filter(|_| enabled())
        .ok_or(FetchError::Disabled { site: "pixiv" })?;
    client.fetch(illust_id).await
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An empty or whitespace-only `PIXIV_REFRESH_TOKEN` (what compose injects
    /// for a blank `.env` value, and what an unset GitHub secret looks like)
    /// must read as "not configured", exactly like unset — otherwise a default
    /// deployment sends an empty refresh token to OAuth and fails login
    /// validation on every boot.
    #[test]
    fn refresh_token_trimming_treats_blank_or_whitespace_as_unset() {
        for (input, expected) in [
            (None, None),
            (Some(""), None),
            (Some("   \t\n"), None),
            (Some("  \r\n "), None),
            (Some("  token-123  "), Some("token-123")),
            (Some("abc\r\n"), Some("abc")),
        ] {
            assert_eq!(
                trim_token(input.map(str::to_string)).as_deref(),
                expected,
                "input={input:?}"
            );
        }
    }

    #[tokio::test]
    #[ignore = "live network: requires outbound HTTPS to oauth.secure.pixiv.net"]
    async fn live_validate_with_bogus_token_fails() {
        let client = PixivAPI::new("bogus_token_for_testing".to_string());
        let result = client.get_access_token().await;
        assert!(matches!(result, Err(FetchError::Blocked)), "got {result:?}");
    }

    #[test]
    fn extract_api_error_reads_nested_user_message_and_message() {
        let nested_user = serde_json::json!({
            "error": { "user_message": "作品を閲覧できません", "message": "Rate limit" }
        });
        assert_eq!(
            extract_api_error(&nested_user, "fallback"),
            "作品を閲覧できません"
        );

        let nested_msg = serde_json::json!({
            "error": { "user_message": "", "message": "Invalid Request" }
        });
        assert_eq!(
            extract_api_error(&nested_msg, "fallback"),
            "Invalid Request"
        );

        let flat_oauth = serde_json::json!({ "error": "invalid_grant" });
        assert_eq!(extract_api_error(&flat_oauth, "fallback"), "invalid_grant");

        let empty = serde_json::json!({});
        assert_eq!(extract_api_error(&empty, "fallback"), "fallback");
    }

    #[tokio::test]
    async fn authed_request_invalidates_and_retries_once_on_401() {
        use std::sync::atomic::AtomicUsize;

        let api = PixivAPI::new("refresh".into());
        api.access_token.store_at(
            "stale-token".into(),
            std::time::Instant::now() + Duration::from_secs(600),
        );
        let refresh_calls = AtomicUsize::new(0);
        let seen_tokens = std::sync::Mutex::new(Vec::new());

        let status = api
            .authed_request_with(
                || {
                    let api = &api;
                    let refresh_calls = &refresh_calls;
                    async move {
                        api.access_token
                            .get_or_refresh(|| async {
                                refresh_calls.fetch_add(1, Ordering::SeqCst);
                                Ok::<_, FetchError>((
                                    "fresh-token".into(),
                                    Duration::from_secs(600),
                                ))
                            })
                            .await
                    }
                },
                |token| {
                    let seen_tokens = &seen_tokens;
                    async move {
                        seen_tokens.lock().unwrap().push(token.clone());
                        Ok(if token == "stale-token" {
                            401u16
                        } else {
                            200u16
                        })
                    }
                },
                |&status| status == 401,
            )
            .await
            .unwrap();

        assert_eq!(status, 200);
        assert_eq!(refresh_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            *seen_tokens.lock().unwrap(),
            vec!["stale-token".to_string(), "fresh-token".to_string()]
        );

        // Subsequent non-401 call reuses the refreshed cached token without refreshing.
        let status = api
            .authed_request_with(
                || {
                    let api = &api;
                    let refresh_calls = &refresh_calls;
                    async move {
                        api.access_token
                            .get_or_refresh(|| async {
                                refresh_calls.fetch_add(1, Ordering::SeqCst);
                                Ok::<_, FetchError>(("unused".into(), Duration::from_secs(600)))
                            })
                            .await
                    }
                },
                |token| async move {
                    assert_eq!(token, "fresh-token");
                    Ok(200u16)
                },
                |&status| status == 401,
            )
            .await
            .unwrap();
        assert_eq!(status, 200);
        assert_eq!(refresh_calls.load(Ordering::SeqCst), 1);
    }
}
