//! Shared `ffmpeg` availability probe, bounded execution, concat path
//! escaping, duration probing, and 50 MiB bitrate fitting used by the pixiv
//! ugoira encoder, bsky HLS remuxer, and misskey WebM transcoder.

use std::path::Path;
use std::process::{Child, ExitStatus};
use std::sync::LazyLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// Whether a usable `ffmpeg` binary is on PATH (probed once). Shared by the
/// pixiv ugoira encoder, the bsky HLS remuxer, and the misskey WebM transcoder.
static FFMPEG_AVAILABLE: LazyLock<bool> = LazyLock::new(|| {
    std::process::Command::new("ffmpeg")
        .arg("-version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
});

static FFMPEG_MISSING_LOGGED: AtomicBool = AtomicBool::new(false);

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

fn wait_child_with_timeout(
    child: &mut Child,
    timeout: Duration,
    poll_interval: Duration,
) -> Result<ExitStatus, String> {
    let deadline = Instant::now() + timeout;
    loop {
        match child
            .try_wait()
            .map_err(|e| format!("ffmpeg wait failed: {e}"))?
        {
            Some(status) => return Ok(status),
            None if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("ffmpeg exceeded {}s", timeout.as_secs()));
            }
            None => std::thread::sleep(poll_interval),
        }
    }
}

/// Runs `ffmpeg` with stdout/stderr discarded and enforces a hard `timeout`.
pub(crate) fn run_ffmpeg(args: &[&str], timeout: Duration) -> Result<(), String> {
    let mut child = std::process::Command::new("ffmpeg")
        .args(args)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|e| format!("ffmpeg spawn failed: {e}"))?;
    let status = wait_child_with_timeout(&mut child, timeout, Duration::from_millis(50))?;
    if !status.success() {
        return Err(format!("ffmpeg exited with {status}"));
    }
    Ok(())
}

/// Probes the media duration (seconds) using `ffmpeg -nostdin -i <path>`.
/// `Dockerfile` ships only `ffmpeg` (not `ffprobe`), so we parse `Duration:`
/// from `ffmpeg`'s stderr directly.
pub(crate) fn probe_duration_secs_ffmpeg(path: &Path) -> Option<f64> {
    use std::io::Read;
    let mut child = std::process::Command::new("ffmpeg")
        .args(["-nostdin", "-i", &path.to_string_lossy()])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .ok()?;
    let stderr = child.stderr.take()?;
    wait_child_with_timeout(
        &mut child,
        Duration::from_secs(10),
        Duration::from_millis(20),
    )
    .ok()?;
    let mut buf = Vec::new();
    stderr.take(65_536).read_to_end(&mut buf).ok()?;
    parse_ffmpeg_duration_secs(&String::from_utf8_lossy(&buf))
}

fn parse_ffmpeg_duration_secs(stderr: &str) -> Option<f64> {
    let (_, after) = stderr.split_once("Duration:")?;
    let token = after
        .trim_start()
        .split(|c: char| c == ',' || c.is_whitespace())
        .next()?;
    let mut parts = token.split(':');
    let hours: f64 = parts.next()?.parse().ok()?;
    let mins: f64 = parts.next()?.parse().ok()?;
    let secs: f64 = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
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
        log::warn!("ffmpeg not found; ugoira, bsky video, and misskey webm posts stay unsupported");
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
}
