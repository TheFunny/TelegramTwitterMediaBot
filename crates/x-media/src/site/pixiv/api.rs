//! Native pixiv app-API client (replaces pixiv3-rs).
//!
//! Token exchange against `oauth.secure.pixiv.net` and illust detail against
//! `app-api.pixiv.net`, deserialized with the kept `model.rs` types.

use super::interface::Illustration;
use super::model::{IllustrationModel, UgoiraFrameModel, UgoiraMetadataModel};
use crate::media::Media;
use crate::site::FetchError;
use std::collections::HashMap;
use std::env;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime};
use thiserror::Error;

const AUTH_TOKEN_URL: &str = "https://oauth.secure.pixiv.net/auth/token";
const APP_API_URL: &str = "https://app-api.pixiv.net";
const CLIENT_ID: &str = "MOBrBDS8blbauoSck0ZfDbtuzpyT";
const CLIENT_SECRET: &str = "lsACyCD94FhDUtGTXi3QzcFE2uU1hqtDaKeqrdwj";
const AUTH_USER_AGENT: &str = "PixivAndroidApp/5.0.234 (Android 11; Pixel 5)";
const APP_USER_AGENT: &str = "PixivIOSApp/7.13.3 (iOS 14.6; iPhone13,2)";
/// Token refresh safe margin (seconds).
const TOKEN_REFRESH_SAFE_MARGIN: u64 = 300;

const MAX_UGOIRA_FRAMES: usize = 5_000;
const MAX_UGOIRA_UNPACKED_BYTES: u64 = 512 * 1024 * 1024;

fn check_ugoira_archive_size(entries: usize, unpacked: u64) -> Result<(), &'static str> {
    if entries > MAX_UGOIRA_FRAMES {
        return Err("ugoira has too many frames");
    }
    if unpacked > MAX_UGOIRA_UNPACKED_BYTES {
        return Err("ugoira exceeds total unpacked size cap");
    }
    Ok(())
}

#[derive(Debug, Error)]
pub enum PixivError {
    /// No refresh token available (PIXIV_REFRESH_TOKEN unset).
    #[error("pixiv: no authentication")]
    NoAuth,
    #[error("pixiv http error: {0}")]
    Http(#[from] reqwest::Error),
    #[error("pixiv json error: {0}")]
    Json(#[from] serde_json::Error),
    /// Non-2xx HTTP status from the app API. The code lets [`crate::site::fetch`]
    /// retry only transient classes (429 / 5xx) instead of burning attempts on
    /// permanent 4xx (bad token, forbidden, not found).
    #[error("pixiv status {0}")]
    Status(u16),
    #[error("pixiv api error: {0}")]
    Api(String),
    /// A bad moment while preparing media: a transient download status
    /// (429 / 5xx), a stalled transfer or a temp-file write failure. A retry
    /// can change the answer, so the pixiv retry policy re-fetches these.
    #[error("transient pixiv error: {0}")]
    Transient(String),
}

fn map_response_error(error: FetchError) -> PixivError {
    match error {
        FetchError::Http(e) => PixivError::Http(e),
        FetchError::Transient(message) => PixivError::Transient(message),
        FetchError::RateLimited { .. } => PixivError::Transient("rate limited".into()),
        other => PixivError::Api(other.to_string()),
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

fn map_detail_error(err: PixivError) -> FetchError {
    match err {
        PixivError::Status(404 | 410) => FetchError::NotFound,
        other => FetchError::Pixiv(other),
    }
}

const TARGET_UGOIRA_BYTES: u64 = 45 * 1024 * 1024;

fn ugoira_duration_secs(frames: &[UgoiraFrameModel]) -> f64 {
    frames
        .iter()
        .map(|f| f.delay.max(1) as f64 / 1000.0)
        .sum::<f64>()
        .max(0.1)
}

fn target_ugoira_bitrate_kbps(duration_secs: f64, target_bytes: u64) -> u64 {
    crate::site::target_video_bitrate_kbps(duration_secs, target_bytes, 0.0, 200, 20_000)
}

async fn encode_ugoira_with_bitrate(
    list_str: &str,
    vf: &str,
    kbps: u64,
    output_str: &str,
    timeout: Duration,
) -> Result<u64, String> {
    let [bitrate_arg, maxrate_arg, bufsize_arg] = crate::site::bitrate_args(kbps);
    crate::site::run_ffmpeg(
        &[
            "-y",
            "-f",
            "concat",
            "-safe",
            "0",
            "-i",
            list_str,
            "-vf",
            vf,
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            "-preset",
            "veryfast",
            "-threads",
            crate::site::ffmpeg_threads_arg(),
            "-b:v",
            &bitrate_arg,
            "-maxrate",
            &maxrate_arg,
            "-bufsize",
            &bufsize_arg,
            "-movflags",
            "+faststart",
            output_str,
        ],
        timeout,
    )
    .await?;
    tokio::fs::metadata(output_str)
        .await
        .map(|m| m.len())
        .map_err(|e| format!("ugoira mp4 metadata: {e}"))
}

/// Builds an ffmpeg concat demuxer playlist honoring each ugoira frame's
/// filename (when present) and individual millisecond delay.
fn build_ugoira_concat_list(
    frames: &[UgoiraFrameModel],
    extracted: &HashMap<String, PathBuf>,
    fallback_order: &[PathBuf],
) -> Result<String, String> {
    if frames.is_empty() {
        return Err("empty frame metadata".to_string());
    }
    let mut out = String::new();
    let mut last_escaped = None;
    for (idx, frame) in frames.iter().enumerate() {
        let path = if !frame.file.is_empty() {
            extracted
                .get(&frame.file)
                .or_else(|| {
                    Path::new(&frame.file)
                        .file_name()
                        .and_then(|n| n.to_str())
                        .and_then(|n| extracted.get(n))
                })
                .or_else(|| fallback_order.get(idx))
        } else {
            fallback_order.get(idx)
        }
        .ok_or_else(|| format!("missing ugoira frame {idx} ({})", frame.file))?;
        let escaped = crate::site::escape_concat_path(path);
        let duration_secs = frame.delay.max(1) as f64 / 1000.0;
        out.push_str(&format!("file '{escaped}'\nduration {duration_secs:.6}\n"));
        last_escaped = Some(escaped);
    }
    if let Some(last) = last_escaped {
        // ffmpeg's concat demuxer uses the trailing line without a duration so
        // the preceding frame keeps its full duration.
        out.push_str(&format!("file '{last}'\n"));
    }
    Ok(out)
}

/// Native pixiv app-API client.
pub struct PixivAPI {
    refresh_token: String,
    access_token: tokio::sync::Mutex<Option<(String, SystemTime)>>,
}

impl PixivAPI {
    pub fn new(refresh_token: String) -> Self {
        Self {
            refresh_token,
            access_token: tokio::sync::Mutex::new(None),
        }
    }

    async fn invalidate_access_token(&self, failed_token: &str) {
        let mut guard = self.access_token.lock().await;
        if guard
            .as_ref()
            .is_some_and(|(cached, _)| cached == failed_token)
        {
            *guard = None;
        }
    }

    /// Returns a valid access token, exchanging the refresh token when none
    /// is cached or it has expired.
    pub async fn get_access_token(&self) -> Result<String, PixivError> {
        let mut guard = self.access_token.lock().await;
        if let Some((token, expires_at)) = guard.as_ref()
            && *expires_at > SystemTime::now()
        {
            return Ok(token.clone());
        }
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
            return Err(PixivError::Status(response.status().as_u16()));
        }
        let json: serde_json::Value = crate::site::response_json(response, "pixiv")
            .await
            .map_err(map_response_error)?;
        let access_token = json
            .get("access_token")
            .and_then(|v| v.as_str())
            .ok_or_else(|| PixivError::Api(extract_api_error(&json, "invalid token response")))?
            .to_string();
        let expires_in = json
            .get("expires_in")
            .and_then(|v| v.as_u64())
            .filter(|&sec| sec > 0)
            .unwrap_or(3600);
        let expires_at = SystemTime::now()
            + Duration::from_secs(expires_in.saturating_sub(TOKEN_REFRESH_SAFE_MARGIN));
        *guard = Some((access_token.clone(), expires_at));
        Ok(access_token)
    }

    async fn authed_get(&self, url: &str) -> Result<reqwest::Response, PixivError> {
        let send_once = |token: &str| {
            crate::site::CLIENT
                .get(url)
                .header("app-os", "ios")
                .header("app-os-version", "14.6")
                .header("User-Agent", APP_USER_AGENT)
                .bearer_auth(token)
                .send()
        };
        let token = self.get_access_token().await?;
        let response = send_once(&token).await?;
        if response.status() == reqwest::StatusCode::UNAUTHORIZED {
            self.invalidate_access_token(&token).await;
            let refreshed = self.get_access_token().await?;
            return Ok(send_once(&refreshed).await?);
        }
        Ok(response)
    }

    /// Fetches illust detail from the app API.
    pub async fn illust_detail(&self, illust_id: u64) -> Result<IllustrationModel, PixivError> {
        let response = self
            .authed_get(&format!(
                "{APP_API_URL}/v1/illust/detail?illust_id={illust_id}"
            ))
            .await?;
        if !response.status().is_success() {
            return Err(PixivError::Status(response.status().as_u16()));
        }
        let mut json: serde_json::Value = crate::site::response_json(response, "pixiv")
            .await
            .map_err(map_response_error)?;
        if json.get("error").is_some() {
            return Err(PixivError::Api(extract_api_error(
                &json,
                "illust detail failed",
            )));
        }
        let illust = json
            .get_mut("illust")
            .map(serde_json::Value::take)
            .ok_or_else(|| PixivError::Api("missing illust in response".to_string()))?;
        Ok(serde_json::from_value(illust)?)
    }

    pub async fn fetch(&self, illust_id: u64) -> Result<Illustration, FetchError> {
        let model = self
            .illust_detail(illust_id)
            .await
            .map_err(map_detail_error)?;
        let mut illustration = Illustration::from_model(&model);
        if model.r#type == "ugoira" {
            // Real ugoira support: download the frame zip and encode an MP4.
            // Without ffmpeg the post stays unsupported (empty media, like
            // Python) — but a *failed* download/encode is reported instead:
            // a ugoira post has no static image to fall back to, so
            // swallowing it would present a transient zip-download error as
            // "this post has no media", with the retries skipped.
            match self.ugoira_video(illust_id).await {
                Ok(Some((mp4_path, _keep_alive))) => {
                    illustration.media.push(Media::Video {
                        url: mp4_path,
                        thumbnail_url: model.image_urls.medium.clone(),
                        fallback_url: None,
                    });
                    illustration._keep_alive = Some(std::sync::Arc::new(_keep_alive));
                }
                Ok(None) => {}
                Err(e) => {
                    log::error!("ugoira encode failed for [key=pixiv:{illust_id}]: {e}");
                    return Err(FetchError::Pixiv(e));
                }
            }
        }
        Ok(illustration)
    }

    /// Fetches ugoira metadata (frame zip + frame delays) from the app API.
    pub async fn ugoira_metadata(&self, illust_id: u64) -> Result<UgoiraMetadataModel, PixivError> {
        let response = self
            .authed_get(&format!(
                "{APP_API_URL}/v1/ugoira/metadata?illust_id={illust_id}"
            ))
            .await?;
        if !response.status().is_success() {
            return Err(PixivError::Status(response.status().as_u16()));
        }
        let mut json: serde_json::Value = crate::site::response_json(response, "pixiv")
            .await
            .map_err(map_response_error)?;
        if json.get("error").is_some() {
            return Err(PixivError::Api(extract_api_error(
                &json,
                "ugoira metadata failed",
            )));
        }
        let metadata = json
            .get_mut("ugoira_metadata")
            .map(serde_json::Value::take)
            .ok_or_else(|| PixivError::Api("missing ugoira_metadata".to_string()))?;
        Ok(serde_json::from_value(metadata)?)
    }

    /// Downloads the frame zip and encodes one MP4 via ffmpeg. Returns the
    /// MP4 path plus the temp directory that must stay alive until the file
    /// is uploaded.
    async fn ugoira_video(
        &self,
        illust_id: u64,
    ) -> Result<Option<(String, tempfile::TempDir)>, PixivError> {
        if crate::site::ffmpeg_missing() {
            return Ok(None);
        }
        let metadata = self.ugoira_metadata(illust_id).await?;
        if metadata.frames.is_empty() {
            return Ok(None);
        }
        check_ugoira_archive_size(metadata.frames.len(), 0)
            .map_err(|e| PixivError::Api(e.to_string()))?;
        let zip_url = metadata
            .zip_url
            .clone()
            .or_else(|| metadata.zip_urls.as_ref().map(|z| z.medium.clone()));
        let Some(zip_url) = zip_url else {
            return Ok(None);
        };
        // Stream the frame zip to a temp file instead of buffering it in
        // memory: ugoira zips can be hundreds of MB, and the old
        // download_media_limited path spiked RAM up to the size cap.
        let zip_file = crate::site::download_to_temp_file(&zip_url, ".zip", 512 * 1024 * 1024)
            .await
            .map_err(|e| match e {
                FetchError::Http(e) => PixivError::Http(e),
                // A bad moment (429/5xx, a stalled transfer, a temp-file
                // write failure) must stay retryable: folding it into Api
                // made one hiccup permanently fail the whole ugoira post,
                // while the bot's own upload downloads retry the same
                // classes.
                transient @ (FetchError::Transient(_)
                | FetchError::RateLimited { .. }
                | FetchError::Io(_)) => {
                    PixivError::Transient(format!("frame zip download failed: {transient}"))
                }
                other => PixivError::Api(format!("frame zip download failed: {other}")),
            })?;
        let frames = metadata.frames;
        let duration_secs = ugoira_duration_secs(&frames);
        let unpacked = tokio::task::spawn_blocking(
            move || -> Result<(tempfile::TempDir, tempfile::TempDir, PathBuf), String> {
                let frames_dir = tempfile::Builder::new()
                    .prefix(crate::TEMP_FILE_PREFIX)
                    .tempdir()
                    .map_err(|e| e.to_string())?;
                let out_dir = tempfile::Builder::new()
                    .prefix(crate::TEMP_FILE_PREFIX)
                    .tempdir()
                    .map_err(|e| e.to_string())?;
                let mut archive = zip::ZipArchive::new(
                    std::fs::File::open(zip_file.path()).map_err(|e| e.to_string())?,
                )
                .map_err(|e| format!("unzip: {e}"))?;
                if archive.is_empty() {
                    return Err("empty frame zip".to_string());
                }
                check_ugoira_archive_size(archive.len(), 0)?;

                let mut unpacked = 0u64;
                let mut extracted: HashMap<String, PathBuf> = HashMap::new();
                let mut fallback_order: Vec<PathBuf> = Vec::with_capacity(archive.len());
                // Reuse one frame buffer across the whole archive so a
                // multi-hundred-frame ugoira does not allocate/free per frame.
                let mut frame_buf = Vec::new();
                for i in 0..archive.len() {
                    let entry = archive.by_index(i).map_err(|e| e.to_string())?;
                    if entry.is_dir() {
                        continue;
                    }
                    if entry.size() > 64 * 1024 * 1024 {
                        return Err(format!("frame {i} exceeds size cap"));
                    }
                    let sanitized_name = entry.name().ok().and_then(|name| {
                        Path::new(name.as_ref())
                            .file_name()
                            .and_then(|n| n.to_str())
                            .filter(|n| !n.is_empty())
                            .map(str::to_string)
                    });
                    frame_buf.clear();
                    entry
                        .take(64 * 1024 * 1024 + 1)
                        .read_to_end(&mut frame_buf)
                        .map_err(|e| e.to_string())?;
                    if frame_buf.len() > 64 * 1024 * 1024 {
                        return Err(format!("frame {i} exceeds size cap"));
                    }
                    unpacked = unpacked
                        .checked_add(frame_buf.len() as u64)
                        .ok_or_else(|| "ugoira unpacked size overflow".to_string())?;
                    check_ugoira_archive_size(archive.len(), unpacked)?;
                    let extension = if frame_buf.starts_with(b"\x89PNG") {
                        "png"
                    } else if frame_buf.starts_with(b"GIF8") {
                        "gif"
                    } else {
                        "jpg"
                    };
                    let path = frames_dir
                        .path()
                        .join(format!("img_{:05}.{extension}", fallback_order.len()));
                    std::fs::write(&path, &frame_buf).map_err(|e| e.to_string())?;
                    if let Some(file_name) = sanitized_name {
                        extracted.insert(file_name, path.clone());
                    }
                    fallback_order.push(path);
                }
                if fallback_order.is_empty() {
                    return Err("empty frame zip".to_string());
                }
                let list = build_ugoira_concat_list(&frames, &extracted, &fallback_order)?;
                let list_path = frames_dir.path().join("list.txt");
                std::fs::write(&list_path, list).map_err(|e| e.to_string())?;
                Ok((frames_dir, out_dir, list_path))
            },
        )
        .await
        .map_err(|e| {
            log::error!("ugoira unzip worker panicked for [key=pixiv:{illust_id}]: {e}");
            PixivError::Api(format!("ugoira worker failed: {e}"))
        })?;
        let (frames_dir, out_dir, list_path) = match unpacked {
            Ok(tuple) => tuple,
            Err(message) => {
                return Err(PixivError::Api(format!("ugoira encode failed: {message}")));
            }
        };
        let encode_result: Result<String, String> = async {
            let output = out_dir.path().join("ugoira.mp4");
            let list_str = list_path.to_string_lossy().into_owned();
            let output_str = output.to_string_lossy().into_owned();
            let timeout = std::time::Duration::from_secs(300);
            // libx264 needs even dimensions; pixiv ugoira frames can be
            // odd-sized (e.g. 277x405).
            crate::site::run_ffmpeg(
                &[
                    "-y",
                    "-f",
                    "concat",
                    "-safe",
                    "0",
                    "-i",
                    &list_str,
                    "-vf",
                    crate::site::EVEN_DIMENSIONS_VF,
                    "-c:v",
                    "libx264",
                    "-pix_fmt",
                    "yuv420p",
                    "-preset",
                    "veryfast",
                    "-threads",
                    crate::site::ffmpeg_threads_arg(),
                    "-movflags",
                    "+faststart",
                    &output_str,
                ],
                timeout,
            )
            .await?;
            let encoded_size = tokio::fs::metadata(&output)
                .await
                .map_err(|e| format!("ugoira mp4 metadata: {e}"))?
                .len();
            if encoded_size > crate::site::MAX_TELEGRAM_VIDEO_BYTES {
                let kbps = target_ugoira_bitrate_kbps(duration_secs, TARGET_UGOIRA_BYTES);
                let fit_output = out_dir.path().join("ugoira_fit.mp4");
                let fit_str = fit_output.to_string_lossy().into_owned();
                let fit_size = encode_ugoira_with_bitrate(
                    &list_str,
                    crate::site::EVEN_DIMENSIONS_VF,
                    kbps,
                    &fit_str,
                    timeout,
                )
                .await?;
                if fit_size <= crate::site::MAX_TELEGRAM_VIDEO_BYTES {
                    tokio::fs::rename(&fit_output, &output)
                        .await
                        .map_err(|e| format!("ugoira mp4 rename: {e}"))?;
                } else {
                    let _ = tokio::fs::remove_file(&fit_output).await;
                    let half_size = encode_ugoira_with_bitrate(
                        &list_str,
                        "scale=trunc(iw/4)*2:trunc(ih/4)*2",
                        (kbps * 7 / 10).max(200),
                        &output_str,
                        timeout,
                    )
                    .await?;
                    if half_size > crate::site::MAX_TELEGRAM_VIDEO_BYTES {
                        return Err("ugoira mp4 exceeds Telegram 50 MiB upload limit".to_string());
                    }
                }
            }
            Ok(output_str)
        }
        .await;
        // `frames_dir` may hold hundreds of extracted frame files; clean it up
        // off the async executor thread.
        let _ = tokio::task::spawn_blocking(move || drop(frames_dir)).await;
        match encode_result {
            Ok(output_str) => Ok(Some((output_str, out_dir))),
            Err(message) => Err(PixivError::Api(format!("ugoira encode failed: {message}"))),
        }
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
    !DISABLED.load(Ordering::Relaxed) && refresh_token_from_env().is_some()
}

pub fn is_configured() -> bool {
    refresh_token_from_env().is_some()
}

/// Permanently disables pixiv until the next process start (or `/recheck_pixiv`).
pub fn disable() {
    DISABLED.store(true, Ordering::Relaxed);
}

/// Clears any cached token, re-exchanges `PIXIV_REFRESH_TOKEN`, and re-enables
/// Pixiv on success.
pub async fn recheck() -> Result<(), PixivError> {
    let Some(client) = PIXIV_CLIENT.as_ref() else {
        return Err(PixivError::NoAuth);
    };
    *client.access_token.lock().await = None;
    client.get_access_token().await?;
    DISABLED.store(false, Ordering::Relaxed);
    Ok(())
}

/// Forces the refresh-token → access-token exchange now, surfacing invalid
/// tokens and network errors. Called once at bot startup; on failure the bot
/// calls [`disable`].
pub async fn validate() -> Result<(), PixivError> {
    match PIXIV_CLIENT.as_ref() {
        None => Err(PixivError::NoAuth),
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
        .ok_or(FetchError::Pixiv(PixivError::NoAuth))?;
    client.fetch(illust_id).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use dotenvy::dotenv;

    /// An empty `PIXIV_REFRESH_TOKEN` (what compose injects for a blank
    /// `.env` value, and what an unset GitHub secret looks like) must read as
    /// "not configured", exactly like unset — otherwise a default deployment
    /// sends an empty refresh token to OAuth and fails login validation on
    /// every boot.
    #[test]
    fn empty_refresh_token_reads_as_unset() {
        // SAFETY: the value is restored before returning; `enabled()` keys on
        // this variable alone and no other test mutates it. Concurrent readers
        // see unset or empty, which this very fix makes the same answer.
        let previous = env::var("PIXIV_REFRESH_TOKEN").ok();
        unsafe { env::set_var("PIXIV_REFRESH_TOKEN", "") };
        let empty = enabled();
        unsafe { env::remove_var("PIXIV_REFRESH_TOKEN") };
        let unset = enabled();
        match previous {
            Some(value) => unsafe { env::set_var("PIXIV_REFRESH_TOKEN", value) },
            None => unsafe { env::remove_var("PIXIV_REFRESH_TOKEN") },
        }
        assert!(!empty, "an empty token must not enable pixiv");
        assert_eq!(empty, unset, "empty must read exactly like unset");
    }

    #[tokio::test]
    #[ignore = "live network: requires outbound HTTPS to oauth.secure.pixiv.net"]
    async fn live_validate_with_bogus_token_fails() {
        dotenv().ok();
        let client = PixivAPI::new("bogus_token_for_testing".to_string());
        let result = client.get_access_token().await;
        assert!(
            matches!(result, Err(PixivError::Status(code)) if (400..500).contains(&code)),
            "got {result:?}"
        );
    }

    #[test]
    fn response_read_transport_errors_stay_retryable() {
        let mapped = map_response_error(FetchError::Transient("reset".into()));
        assert!(matches!(mapped, PixivError::Transient(_)));
    }

    #[test]
    fn ugoira_budget_rejects_too_many_frames() {
        assert!(check_ugoira_archive_size(MAX_UGOIRA_FRAMES, 0).is_ok());
        assert!(check_ugoira_archive_size(MAX_UGOIRA_FRAMES + 1, 0).is_err());
    }

    #[test]
    fn ugoira_budget_rejects_too_many_unpacked_bytes() {
        assert!(check_ugoira_archive_size(1, MAX_UGOIRA_UNPACKED_BYTES).is_ok());
        assert!(check_ugoira_archive_size(1, MAX_UGOIRA_UNPACKED_BYTES + 1).is_err());
    }

    /// The ugoira path reads frame zips with `zip`'s `deflate` feature only
    /// (see the manifest comment); ugoira archives are stored/deflate, so both
    /// must decode with the codecs the manifest leaves off.
    #[test]
    fn ugoira_frame_zip_decodes_with_the_selected_zip_features() {
        let path = tempfile::Builder::new()
            .prefix(crate::TEMP_FILE_PREFIX)
            .tempfile()
            .expect("temp zip");
        let mut writer = zip::ZipWriter::new(std::fs::File::create(path.path()).expect("zip file"));
        for (name, method, body) in [
            (
                "000001.jpg",
                zip::CompressionMethod::Deflated,
                &b"\xFF\xD8deflated frame"[..],
            ),
            (
                "000002.jpg",
                zip::CompressionMethod::Stored,
                &b"\xFF\xD8stored frame"[..],
            ),
        ] {
            writer
                .start_file(
                    name,
                    zip::write::SimpleFileOptions::default().compression_method(method),
                )
                .expect("start entry");
            std::io::Write::write_all(&mut writer, body).expect("write frame");
        }
        writer.finish().expect("finish zip");

        let mut archive = zip::ZipArchive::new(std::fs::File::open(path.path()).expect("open zip"))
            .expect("read zip");
        assert_eq!(archive.len(), 2);
        for (index, expected) in [
            (0, &b"\xFF\xD8deflated frame"[..]),
            (1, &b"\xFF\xD8stored frame"[..]),
        ] {
            let mut frame = Vec::new();
            archive
                .by_index(index)
                .expect("frame entry")
                .read_to_end(&mut frame)
                .expect("decode frame");
            assert_eq!(frame, expected, "frame {index}");
        }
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

    #[test]
    fn build_ugoira_concat_list_respects_frame_order_and_variable_delays() {
        let frames = vec![
            UgoiraFrameModel {
                file: "000001.png".into(),
                delay: 40,
            },
            UgoiraFrameModel {
                file: "000000.jpg".into(),
                delay: 250,
            },
        ];
        let mut extracted = HashMap::new();
        extracted.insert(
            "000000.jpg".into(),
            PathBuf::from("/tmp/dir'1/img_00000.jpg"),
        );
        extracted.insert(
            "000001.png".into(),
            PathBuf::from("/tmp/dir'1/img_00001.png"),
        );
        let fallback = vec![
            PathBuf::from("/tmp/dir'1/img_00000.jpg"),
            PathBuf::from("/tmp/dir'1/img_00001.png"),
        ];

        let list = build_ugoira_concat_list(&frames, &extracted, &fallback).unwrap();
        assert_eq!(
            list,
            "file '/tmp/dir'\\''1/img_00001.png'\nduration 0.040000\n\
             file '/tmp/dir'\\''1/img_00000.jpg'\nduration 0.250000\n\
             file '/tmp/dir'\\''1/img_00000.jpg'\n"
        );
    }

    #[test]
    fn whitespace_only_or_crlf_refresh_token_is_trimmed() {
        assert_eq!(trim_token(Some("abc\r\n".into())).as_deref(), Some("abc"));
        assert_eq!(trim_token(Some("  \r\n ".into())), None);
        assert_eq!(trim_token(None), None);
    }

    #[test]
    fn status_404_maps_to_not_found() {
        assert!(matches!(
            map_detail_error(PixivError::Status(404)),
            FetchError::NotFound
        ));
        assert!(matches!(
            map_detail_error(PixivError::Status(410)),
            FetchError::NotFound
        ));
        assert!(matches!(
            map_detail_error(PixivError::Status(403)),
            FetchError::Pixiv(PixivError::Status(403))
        ));
    }

    #[test]
    fn ugoira_duration_and_target_bitrate_stay_within_bounds() {
        let frames = vec![
            UgoiraFrameModel {
                file: "000000.jpg".into(),
                delay: 0,
            },
            UgoiraFrameModel {
                file: "000001.jpg".into(),
                delay: 500,
            },
            UgoiraFrameModel {
                file: "000002.jpg".into(),
                delay: 1500,
            },
        ];
        // Zero-delay frame is clamped to >=1ms so total is 2.001s.
        let duration = ugoira_duration_secs(&frames);
        assert!((duration - 2.001).abs() < 1e-6);

        // Very short clip clamps upward to the 20_000 kbps cap.
        assert_eq!(target_ugoira_bitrate_kbps(1.0, TARGET_UGOIRA_BYTES), 20_000);
        // 100s clip for 45 MiB => 45 * 1024 * 1024 * 8 / 100 / 1000 = 3774 kbps.
        assert_eq!(target_ugoira_bitrate_kbps(100.0, TARGET_UGOIRA_BYTES), 3774);
        // Very long clip floors at 200 kbps.
        assert_eq!(
            target_ugoira_bitrate_kbps(10_000.0, TARGET_UGOIRA_BYTES),
            200
        );
    }
}
