//! Shared `ffmpeg` availability probe, bounded async execution, concat path
//! escaping, duration probing, and 50 MiB bitrate fitting used by the pixiv
//! ugoira encoder, bsky HLS remuxer, and misskey WebM transcoder.

use crate::media::{Media, MediaSource};
use crate::site::{FetchError, Fetched};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

/// Whether a usable `ffmpeg` binary is on PATH (probed once). Shared by the
/// pixiv ugoira encoder, the bsky HLS remuxer, and the misskey WebM transcoder.
static FFMPEG_AVAILABLE: LazyLock<bool> = LazyLock::new(|| {
    std::process::Command::new("ffmpeg")
        .arg("-version")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
});

static FFMPEG_MISSING_LOGGED: AtomicBool = AtomicBool::new(false);

/// Concurrent `ffmpeg` transcode/remux limit, separate from `FETCH_SLOTS`
/// (which allows 8 concurrent network fetches). Running 8 `libx264` encodes at
/// once thrashes CPU and spikes RAM; capping ffmpeg to 2–3 concurrent jobs
/// keeps the bot responsive.
fn ffmpeg_concurrency(parallelism: usize) -> usize {
    (parallelism / 2).clamp(2, 3)
}

fn detected_parallelism() -> usize {
    std::thread::available_parallelism()
        .map(std::num::NonZeroUsize::get)
        .unwrap_or(2)
}

static FFMPEG_SLOTS: LazyLock<tokio::sync::Semaphore> =
    LazyLock::new(|| tokio::sync::Semaphore::new(ffmpeg_concurrency(detected_parallelism())));

/// Per-process `ffmpeg -threads` argument so each `libx264` encode uses a
/// bounded share of CPU cores instead of spawning threads for every core on the
/// host.
pub(crate) fn ffmpeg_threads_arg() -> &'static str {
    static THREADS: LazyLock<String> = LazyLock::new(|| {
        let cpus = detected_parallelism();
        let slots = ffmpeg_concurrency(cpus);
        (cpus / slots).clamp(1, 4).to_string()
    });
    THREADS.as_str()
}

/// Telegram's 50 MiB multipart upload limit for videos (`RequestEntityTooLarge`
/// above 50 MB). Local encodes/remuxes target staying within this cap.
pub(crate) const MAX_TELEGRAM_VIDEO_BYTES: u64 = 50 * 1024 * 1024;

/// Video filter ensuring even pixel dimensions required by `libx264`/`yuv420p`.
pub(crate) const EVEN_DIMENSIONS_VF: &str = "scale=trunc(iw/2)*2:trunc(ih/2)*2";

/// Escapes a filesystem path for single-quoted entries in an `ffmpeg` concat
/// demuxer list (`file '...'`).
pub(crate) fn escape_concat_path(path: &Path) -> String {
    path.to_string_lossy().replace('\'', "'\\''")
}

/// Computes a target video bitrate (kbps) to fit `duration_secs` within
/// `target_bytes` after reserving `audio_kbps`, clamped to `[min_kbps, max_kbps]`.
pub(crate) fn target_video_bitrate_kbps(
    duration_secs: f64,
    target_bytes: u64,
    audio_kbps: f64,
    min_kbps: u64,
    max_kbps: u64,
) -> u64 {
    let duration = duration_secs.max(0.1);
    let total_kbps = (target_bytes as f64 * 8.0) / duration / 1000.0;
    ((total_kbps - audio_kbps).floor().max(0.0) as u64).clamp(min_kbps, max_kbps)
}

/// Returns `(-b:v, -maxrate, -bufsize)` values for a target bitrate in kbps.
pub(crate) fn bitrate_args(kbps: u64) -> [String; 3] {
    [
        format!("{kbps}k"),
        format!("{}k", kbps * 5 / 4),
        format!("{}k", kbps * 2),
    ]
}

async fn run_command_with_timeout(
    gate: &tokio::sync::Semaphore,
    program: &str,
    args: &[&str],
    timeout: Duration,
) -> Result<(), String> {
    let _permit = gate.acquire().await.expect("ffmpeg gate closed");
    let mut child = tokio::process::Command::new(program)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| format!("ffmpeg spawn failed: {e}"))?;
    match tokio::time::timeout(timeout, child.wait()).await {
        Ok(Ok(status)) => {
            if !status.success() {
                return Err(format!("ffmpeg exited with {status}"));
            }
            Ok(())
        }
        Ok(Err(e)) => Err(format!("ffmpeg wait failed: {e}")),
        Err(_) => {
            let _ = child.kill().await;
            Err(format!("ffmpeg exceeded {}s", timeout.as_secs()))
        }
    }
}

/// Runs `ffmpeg` asynchronously with stdout/stderr discarded under
/// [`FFMPEG_SLOTS`] and enforces a hard `timeout`. `kill_on_drop(true)` ensures
/// cancelling the outer future (overall fetch timeout, shutdown) terminates the
/// child instead of leaving an orphan encoder running.
pub(crate) async fn run_ffmpeg(args: &[&str], timeout: Duration) -> Result<(), String> {
    run_command_with_timeout(&FFMPEG_SLOTS, "ffmpeg", args, timeout).await
}

/// Creates a temp directory tagged with [`crate::TEMP_FILE_PREFIX`] so startup
/// sweeps recognize leftovers after a hard crash.
pub(crate) fn create_tempdir(context: &str) -> Result<tempfile::TempDir, FetchError> {
    tempfile::Builder::new()
        .prefix(crate::TEMP_FILE_PREFIX)
        .tempdir()
        .map_err(|e| FetchError::MediaPrep(format!("{context}: {e}")))
}

/// Drops a potentially large temp directory (hundreds of ugoira frames or HLS
/// segments) on the blocking thread pool instead of stalling a tokio worker.
pub(crate) async fn cleanup_tempdir(dir: tempfile::TempDir) {
    let _ = tokio::task::spawn_blocking(move || drop(dir)).await;
}

/// Encodes an H.264/yuv420p MP4 with `+faststart` and returns the resulting
/// output file size in bytes. Shared by the pixiv ugoira encoder and misskey
/// WebM transcoder so codec flags, thread capping, and metadata checks stay in
/// one place.
pub(crate) async fn encode_h264_mp4(
    input_args: &[&str],
    vf: &str,
    extra_video_args: &[&str],
    audio_args: &[&str],
    output: &Path,
    timeout: Duration,
) -> Result<u64, String> {
    let out_str = output.to_string_lossy().into_owned();
    let mut args =
        Vec::with_capacity(input_args.len() + extra_video_args.len() + audio_args.len() + 14);
    args.push("-y");
    args.extend_from_slice(input_args);
    args.extend_from_slice(&[
        "-vf",
        vf,
        "-c:v",
        "libx264",
        "-pix_fmt",
        "yuv420p",
        "-preset",
        "veryfast",
        "-threads",
        ffmpeg_threads_arg(),
    ]);
    args.extend_from_slice(extra_video_args);
    args.extend_from_slice(audio_args);
    args.extend_from_slice(&["-movflags", "+faststart", &out_str]);
    run_ffmpeg(&args, timeout).await?;
    tokio::fs::metadata(output)
        .await
        .map(|m| m.len())
        .map_err(|e| format!("mp4 metadata: {e}"))
}

/// Runs `ffmpeg` to encode a downloaded WebM video into a Telegram-compatible
/// H.264/AAC MP4 within [`MAX_TELEGRAM_VIDEO_BYTES`].
async fn transcode_webm_ffmpeg(
    in_path: &Path,
    out_path: &Path,
    extra_video_args: &[&str],
    audio_bitrate: &str,
) -> Result<u64, String> {
    let in_str = in_path.to_string_lossy().into_owned();
    encode_h264_mp4(
        &["-i", &in_str],
        EVEN_DIMENSIONS_VF,
        extra_video_args,
        &["-c:a", "aac", "-b:a", audio_bitrate],
        out_path,
        Duration::from_secs(300),
    )
    .await
}

/// Downloads a remote WebM file and transcodes it to an H.264/AAC MP4 inside
/// `out_dir`, fitting within Telegram's 50 MiB upload limit. Shared by
/// Misskey and the Booru adapters.
pub(crate) async fn transcode_webm_to_mp4(
    url: &str,
    out_dir: &Path,
    idx: usize,
    label: &str,
) -> Result<PathBuf, FetchError> {
    let in_file = crate::site::download_to_temp_file(url, ".webm", 100 * 1024 * 1024)
        .await
        .map_err(|e| crate::site::map_media_download_error(&format!("{label} download"), e))?;

    let output = out_dir.join(format!("webm_{idx}.mp4"));
    let prep_err = |e: String| FetchError::MediaPrep(format!("{label} transcode failed: {e}"));
    let size = transcode_webm_ffmpeg(in_file.path(), &output, &["-crf", "23"], "128k")
        .await
        .map_err(prep_err)?;
    if size <= MAX_TELEGRAM_VIDEO_BYTES {
        return Ok(output);
    }
    let fit_size = match probe_duration_secs_ffmpeg(in_file.path()).await {
        Some(duration) if duration > 0.0 => {
            let video_kbps =
                target_video_bitrate_kbps(duration, 44 * 1024 * 1024, 96.0, 150, 15_000);
            let [bv, maxrate, bufsize] = bitrate_args(video_kbps);
            transcode_webm_ffmpeg(
                in_file.path(),
                &output,
                &["-b:v", &bv, "-maxrate", &maxrate, "-bufsize", &bufsize],
                "96k",
            )
            .await
            .map_err(prep_err)?
        }
        _ => transcode_webm_ffmpeg(in_file.path(), &output, &["-crf", "30"], "96k")
            .await
            .map_err(prep_err)?,
    };
    if fit_size > MAX_TELEGRAM_VIDEO_BYTES {
        return Err(prep_err(
            "webm mp4 exceeds Telegram 50 MiB upload limit".to_string(),
        ));
    }
    Ok(output)
}

/// Replaces each media item marked `true` in `targets` with a locally produced
/// MP4 returned by `convert`. Items marked `false` pass through unchanged;
/// `Ok(None)` drops the item (e.g. missing ffmpeg); `Err(e)` drops the item so
/// mixed-media posts still deliver remaining items, and surfaces `Err(e)` when
/// no media survives.
pub(crate) async fn transcode_videos_in_place<F, Fut>(
    fetched: &mut Fetched,
    targets: &[bool],
    label: &str,
    key: &str,
    mut convert: F,
) -> Result<(), FetchError>
where
    F: FnMut(usize, String, Arc<tempfile::TempDir>) -> Fut,
    Fut: Future<Output = Result<Option<PathBuf>, FetchError>> + Send,
{
    let out_dir = Arc::new(create_tempdir(&format!("{label} tempdir"))?);
    let mut media = Vec::with_capacity(fetched.media.len());
    let mut failure: Option<FetchError> = None;

    for (idx, (item, &should_transcode)) in std::mem::take(&mut fetched.media)
        .into_iter()
        .zip(targets.iter())
        .enumerate()
    {
        if !should_transcode {
            media.push(item);
            continue;
        }
        let thumbnail_url = match &item {
            Media::Video { thumbnail_url, .. } => thumbnail_url.clone(),
            _ => None,
        };
        let url = item.url().to_string();
        match convert(idx, url, Arc::clone(&out_dir)).await {
            Ok(Some(mp4_path)) => {
                media.push(Media::Video {
                    source: MediaSource::local(mp4_path, Arc::clone(&out_dir)),
                    thumbnail_url,
                    fallback_url: None,
                });
            }
            Ok(None) => log::warn!("{label} unavailable for [key={key}]"),
            Err(e) => {
                log::warn!("{label} failed for [key={key}]: {e}");
                failure = Some(e);
            }
        }
    }
    if media.is_empty()
        && let Some(err) = failure
    {
        return Err(err);
    }
    fetched.media = media;
    Ok(())
}

/// Probes the media duration (seconds) using `ffmpeg -nostdin -i <path>`.
/// `Dockerfile` ships only `ffmpeg` (not `ffprobe`), so we parse `Duration:`
/// from `ffmpeg`'s stderr directly. Drains stderr concurrently with waiting for
/// exit so verbose metadata cannot deadlock on a full OS pipe buffer.
pub(crate) async fn probe_duration_secs_ffmpeg(path: &Path) -> Option<f64> {
    use tokio::io::AsyncReadExt;
    let mut child = tokio::process::Command::new("ffmpeg")
        .args(["-nostdin", "-i", &path.to_string_lossy()])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .ok()?;
    let stderr = child.stderr.take()?;
    let probe = async {
        let mut limited = stderr.take(65_536);
        let mut buf = Vec::new();
        let read_fut = async {
            let _ = limited.read_to_end(&mut buf).await;
            let mut rest = limited.into_inner();
            let _ = tokio::io::copy(&mut rest, &mut tokio::io::sink()).await;
            buf
        };
        let (buf, _) = tokio::join!(read_fut, child.wait());
        buf
    };
    let buf = match tokio::time::timeout(Duration::from_secs(10), probe).await {
        Ok(buf) => buf,
        Err(_) => {
            let _ = child.kill().await;
            return None;
        }
    };
    parse_ffmpeg_duration_secs(&String::from_utf8_lossy(&buf))
}

fn parse_ffmpeg_duration_secs(stderr: &str) -> Option<f64> {
    let (_, after) = stderr.split_once("Duration:")?;
    let token = after
        .trim_start()
        .split(|c: char| c == ',' || c.is_whitespace())
        .next()?;
    if token.starts_with('-') {
        return None;
    }
    let mut parts = token.split(':');
    let hours: f64 = parts.next()?.parse().ok()?;
    let mins: f64 = parts.next()?.parse().ok()?;
    let secs: f64 = parts.next()?.parse().ok()?;
    if parts.next().is_some() || hours < 0.0 || mins < 0.0 || secs < 0.0 {
        return None;
    }
    let total = hours * 3600.0 + mins * 60.0 + secs;
    (total.is_finite() && total > 0.0).then_some(total)
}

/// Whether a usable `ffmpeg` binary is on PATH (probed once).
pub fn ffmpeg_available() -> bool {
    *FFMPEG_AVAILABLE
}

/// Whether the encode step must be skipped: no ffmpeg on PATH, logged once
/// per process. The one gate the encoders check — the probe and the
/// log-once used to be two functions that only ever appeared together.
pub(crate) fn ffmpeg_missing() -> bool {
    if *FFMPEG_AVAILABLE {
        return false;
    }
    if !FFMPEG_MISSING_LOGGED.swap(true, Ordering::Relaxed) {
        log::warn!("ffmpeg not found; ugoira, bsky video, and webm posts stay unsupported");
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ffmpeg_duration_from_stderr() {
        let stderr = "  Duration: 00:01:23.45, start: 0.000000, bitrate: 1500 kb/s";
        let d = parse_ffmpeg_duration_secs(stderr).unwrap();
        assert!((d - 83.45).abs() < 1e-6);

        let long = "  Duration: 01:02:03.50, bitrate: N/A";
        let d_long = parse_ffmpeg_duration_secs(long).unwrap();
        assert!((d_long - 3723.5).abs() < 1e-6);

        assert_eq!(parse_ffmpeg_duration_secs("  Duration: N/A"), None);
        assert_eq!(parse_ffmpeg_duration_secs("  Duration: 00:00:00.00"), None);
        assert_eq!(parse_ffmpeg_duration_secs("no duration field"), None);
        assert_eq!(parse_ffmpeg_duration_secs("Duration: 00:01:02:03"), None);
        assert_eq!(parse_ffmpeg_duration_secs("Duration: xx:01:02"), None);
        assert_eq!(parse_ffmpeg_duration_secs("Duration: -00:00:05.00"), None);
    }

    #[tokio::test]
    async fn create_and_cleanup_tempdir_uses_prefix_and_removes_dir() {
        let dir = create_tempdir("unit test").unwrap();
        let path = dir.path().to_path_buf();
        let name = path.file_name().unwrap().to_str().unwrap();
        assert!(name.starts_with(crate::TEMP_FILE_PREFIX), "{name}");
        assert!(path.exists());
        cleanup_tempdir(dir).await;
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn transcode_videos_in_place_handles_passthrough_partial_and_total_failure() {
        use crate::site::PostMeta;

        let make_fetched = || {
            Fetched::from_meta(
                "misskey",
                "https://misskey.io/notes/1".into(),
                String::new(),
                PostMeta::default(),
                vec![
                    Media::Illustration {
                        source: MediaSource::remote("https://m/img.jpg"),
                        thumbnail_url: None,
                        fallback_url: None,
                    },
                    Media::Video {
                        source: MediaSource::remote("https://m/v1.webm"),
                        thumbnail_url: Some("https://m/t1.jpg".into()),
                        fallback_url: None,
                    },
                    Media::Video {
                        source: MediaSource::remote("https://m/v2.webm"),
                        thumbnail_url: Some("https://m/t2.jpg".into()),
                        fallback_url: None,
                    },
                ],
                false,
            )
        };

        // 1. Passthrough + two transcoded items share one Arc<TempDir> and preserve thumbnails.
        let mut fetched = make_fetched();
        transcode_videos_in_place(
            &mut fetched,
            &[false, true, true],
            "test",
            "k1",
            |idx, _url, dir| async move { Ok(Some(dir.path().join(format!("out_{idx}.mp4")))) },
        )
        .await
        .unwrap();
        assert_eq!(fetched.media.len(), 3);
        assert_eq!(fetched.media[0].url(), "https://m/img.jpg");
        assert_eq!(fetched.media[1].thumbnail_url(), Some("https://m/t1.jpg"));
        assert_eq!(fetched.media[2].thumbnail_url(), Some("https://m/t2.jpg"));
        assert!(fetched.media[1].source().local_path().is_some());
        assert_eq!(fetched.keep_alive_dirs().len(), 1);

        // 2. Partial failure (Err + Ok(None)) keeps surviving items and returns Ok.
        let mut partial = make_fetched();
        transcode_videos_in_place(
            &mut partial,
            &[false, true, true],
            "test",
            "k2",
            |idx, _url, _dir| async move {
                if idx == 1 {
                    Err(FetchError::MediaPrep("boom".into()))
                } else {
                    Ok(None)
                }
            },
        )
        .await
        .unwrap();
        assert_eq!(partial.media.len(), 1);
        assert_eq!(partial.media[0].url(), "https://m/img.jpg");

        // 3. Total failure surfaces the error when no media survives.
        let mut total_fail = Fetched::from_meta(
            "misskey",
            "https://misskey.io/notes/2".into(),
            String::new(),
            PostMeta::default(),
            vec![Media::Video {
                source: MediaSource::remote("https://m/only.webm"),
                thumbnail_url: None,
                fallback_url: None,
            }],
            false,
        );
        let err = transcode_videos_in_place(
            &mut total_fail,
            &[true],
            "test",
            "k3",
            |_idx, _url, _dir| async move { Err(FetchError::MediaPrep("all failed".into())) },
        )
        .await
        .unwrap_err();
        assert!(matches!(err, FetchError::MediaPrep(msg) if msg == "all failed"));

        // 4. All Ok(None) (e.g. missing ffmpeg) returns Ok with empty media.
        let mut unavailable = Fetched::from_meta(
            "misskey",
            "https://misskey.io/notes/3".into(),
            String::new(),
            PostMeta::default(),
            vec![Media::Video {
                source: MediaSource::remote("https://m/only.webm"),
                thumbnail_url: None,
                fallback_url: None,
            }],
            false,
        );
        transcode_videos_in_place(
            &mut unavailable,
            &[true],
            "test",
            "k4",
            |_idx, _url, _dir| async move { Ok(None) },
        )
        .await
        .unwrap();
        assert!(unavailable.media.is_empty());
    }

    #[test]
    fn escapes_single_quotes_in_concat_paths() {
        assert_eq!(
            escape_concat_path(Path::new("/tmp/a'b/seg.ts")),
            "/tmp/a'\\''b/seg.ts"
        );
    }

    #[test]
    fn bitrate_calculation_respects_bounds_and_audio_reserve() {
        assert_eq!(
            target_video_bitrate_kbps(100.0, 44 * 1024 * 1024, 96.0, 150, 15_000),
            3594
        );
        assert_eq!(
            target_video_bitrate_kbps(0.01, 45 * 1024 * 1024, 0.0, 200, 20_000),
            20_000
        );
        assert_eq!(
            target_video_bitrate_kbps(100_000.0, 44 * 1024 * 1024, 96.0, 150, 15_000),
            150
        );
        assert_eq!(bitrate_args(1000), ["1000k", "1250k", "2000k"]);
    }

    #[test]
    fn ffmpeg_concurrency_and_threads_stay_bounded() {
        assert_eq!(ffmpeg_concurrency(1), 2);
        assert_eq!(ffmpeg_concurrency(2), 2);
        assert_eq!(ffmpeg_concurrency(4), 2);
        assert_eq!(ffmpeg_concurrency(6), 3);
        assert_eq!(ffmpeg_concurrency(16), 3);
        let threads: usize = ffmpeg_threads_arg().parse().expect("numeric -threads");
        assert!((1..=4).contains(&threads), "threads={threads}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn run_command_with_timeout_kills_slow_process_and_enforces_gate() {
        let gate = tokio::sync::Semaphore::new(1);
        let err = run_command_with_timeout(
            &gate,
            "/bin/sh",
            &["-c", "sleep 10"],
            Duration::from_millis(50),
        )
        .await
        .unwrap_err();
        assert!(err.contains("exceeded"), "{err}");
        // Permit is released after timeout kill so subsequent commands succeed.
        run_command_with_timeout(&gate, "/bin/sh", &["-c", "exit 0"], Duration::from_secs(2))
            .await
            .unwrap();
    }
}
