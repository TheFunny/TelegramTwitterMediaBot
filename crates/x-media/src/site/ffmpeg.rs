//! Shared `ffmpeg` availability probe, bounded execution, and duration probing
//! used by the pixiv ugoira encoder, bsky HLS remuxer, and misskey WebM
//! transcoder.

use std::sync::LazyLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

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

/// Runs `ffmpeg` with stdout/stderr discarded and enforces a hard `timeout`.
pub(crate) fn run_ffmpeg(args: &[&str], timeout: Duration) -> Result<(), String> {
    let mut child = std::process::Command::new("ffmpeg")
        .args(args)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|e| format!("ffmpeg spawn failed: {e}"))?;
    let deadline = std::time::Instant::now() + timeout;
    loop {
        match child
            .try_wait()
            .map_err(|e| format!("ffmpeg wait failed: {e}"))?
        {
            Some(status) => {
                if !status.success() {
                    return Err(format!("ffmpeg exited with {status}"));
                }
                return Ok(());
            }
            None if std::time::Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("ffmpeg exceeded {}s", timeout.as_secs()));
            }
            None => std::thread::sleep(Duration::from_millis(50)),
        }
    }
}

/// Probes the media duration (seconds) using `ffmpeg -nostdin -i <path>`.
/// `Dockerfile` ships only `ffmpeg` (not `ffprobe`), so we parse `Duration:`
/// from `ffmpeg`'s stderr directly.
pub(crate) fn probe_duration_secs_ffmpeg(path: &std::path::Path) -> Option<f64> {
    use std::io::Read;
    let mut child = std::process::Command::new("ffmpeg")
        .args(["-nostdin", "-i", &path.to_string_lossy()])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .ok()?;
    let stderr = child.stderr.take()?;
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        match child.try_wait().ok()? {
            Some(_) => break,
            None if std::time::Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
            None => std::thread::sleep(Duration::from_millis(20)),
        }
    }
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
}
