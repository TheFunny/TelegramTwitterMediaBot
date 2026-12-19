//! Bluesky HLS playlist parsing, variant selection, segment fetching, and
//! `ffmpeg` remuxing to a single MP4 within Telegram's 50 MiB upload limit.

use crate::media::Media;
use crate::site::FetchError;
use std::path::{Path, PathBuf};

/// Segments fetched (and written) at once while remuxing an HLS video. Small
/// on purpose: a segment can be up to 20 MiB and segments stop downloading as
/// soon as the variant crosses [`MAX_HLS_TS_BYTES`], bounding peak memory.
const SEGMENT_CONCURRENCY: usize = 4;

/// Raw MPEG-TS budget per HLS variant before remuxing to MP4 (headroom for TS
/// packetization overhead over Telegram's 50 MiB upload cap; the final MP4 is
/// checked strictly against [`crate::site::MAX_TELEGRAM_VIDEO_BYTES`]).
const MAX_HLS_TS_BYTES: u64 = 55 * 1024 * 1024;

/// Longest `Retry-After` we will wait in-place on a single HLS request while
/// holding a `FETCH_SLOTS` permit. Longer 429 windows propagate `RateLimited`
/// to the outer fetch loop so `FETCH_SLOTS` is released before sleeping.
const MAX_HLS_INPLACE_RETRY_SECS: u64 = 5;

pub(super) fn is_hls_media(item: &Media) -> bool {
    matches!(
        item,
        Media::Video { source, .. }
            if source
                .remote_url()
                .is_some_and(|url| url.contains("playlist") || url.ends_with(".m3u8"))
    )
}

/// Parses `#EXT-X-STREAM-INF` variants from a master playlist, returning
/// `(bandwidth_bps, resolved_url)` pairs sorted highest-bitrate first.
fn parse_master_variants(master: &str, base_url: &str) -> Result<Vec<(u64, String)>, String> {
    let base = url::Url::parse(base_url).map_err(|e| format!("bsky video variant URL: {e}"))?;
    let mut variants = Vec::new();
    let mut lines = master.lines();
    while let Some(line) = lines.next() {
        if !line.starts_with("#EXT-X-STREAM-INF") {
            continue;
        }
        let bandwidth = line
            .split_once("BANDWIDTH=")
            .and_then(|(_, rest)| rest.split(|c: char| !c.is_ascii_digit()).next())
            .and_then(|n| n.parse::<u64>().ok())
            .unwrap_or(0);
        if let Some(uri) = lines
            .next()
            .map(str::trim)
            .filter(|u| !u.is_empty() && !u.starts_with('#'))
        {
            let resolved = base
                .join(uri)
                .map_err(|e| format!("bsky video variant URL: {e}"))?
                .to_string();
            variants.push((bandwidth, resolved));
        }
    }
    if variants.is_empty() {
        return Err("bsky video master playlist has no variants".to_string());
    }
    variants.sort_by_key(|a| std::cmp::Reverse(a.0));
    Ok(variants)
}

/// Total duration (seconds) declared by `#EXTINF` lines in a media playlist.
fn parse_playlist_duration_secs(variant: &str) -> f64 {
    variant
        .lines()
        .filter_map(|line| line.trim().strip_prefix("#EXTINF:"))
        .filter_map(|rest| rest.split(',').next())
        .filter_map(|secs| secs.trim().parse::<f64>().ok())
        .filter(|secs| secs.is_finite() && *secs > 0.0)
        .sum()
}

fn estimated_variant_bytes(bandwidth_bps: u64, duration_secs: f64) -> Option<u64> {
    if bandwidth_bps == 0 || !duration_secs.is_finite() || duration_secs <= 0.0 {
        return None;
    }
    Some(((bandwidth_bps as f64 / 8.0) * duration_secs) as u64)
}

/// Index into `variants` (sorted descending by bandwidth) of the highest
/// bitrate likely to stay within `max_bytes`, falling back to the lowest
/// bitrate variant if all exceed the estimate.
fn select_starting_variant_index(
    variants: &[(u64, String)],
    duration_secs: f64,
    max_bytes: u64,
) -> usize {
    variants
        .iter()
        .position(
            |(bw, _)| match estimated_variant_bytes(*bw, duration_secs) {
                Some(est) => est <= max_bytes,
                None => true,
            },
        )
        .unwrap_or_else(|| variants.len().saturating_sub(1))
}

/// The ffmpeg concat list for the downloaded segments, **in segment order**.
/// The downloads complete in completion order (`JoinSet`), and ffmpeg would
/// happily concatenate them in whatever order the list holds: an out-of-order
/// list produces a silently scrambled video, not an error.
fn concat_list(files: &mut [(usize, PathBuf)]) -> String {
    files.sort_by_key(|(i, _)| *i);
    files
        .iter()
        .map(|(_, path)| format!("file '{}'\n", crate::site::escape_concat_path(path)))
        .collect()
}

fn remux_prep_error(msg: impl std::fmt::Display) -> FetchError {
    FetchError::MediaPrep(format!("bsky video remux failed: {msg}"))
}

/// One HLS fetch (a playlist or a segment) with an in-place retry for short
/// transient errors. Long 429 backoff windows propagate [`FetchError::RateLimited`]
/// so the outer fetch gate releases its concurrency slot before sleeping.
async fn fetch_hls(url: &str, cap: u64, context: &str) -> Result<bytes::Bytes, FetchError> {
    match crate::site::download_media_limited(url, cap, crate::site::DOWNLOAD_TOTAL_TIMEOUT).await {
        Err(FetchError::RateLimited {
            site,
            retry_after_secs,
        }) if retry_after_secs > MAX_HLS_INPLACE_RETRY_SECS => Err(FetchError::RateLimited {
            site,
            retry_after_secs,
        }),
        Err(FetchError::RateLimited {
            retry_after_secs, ..
        }) => {
            tokio::time::sleep(std::time::Duration::from_secs(retry_after_secs)).await;
            crate::site::download_media_limited(url, cap, crate::site::DOWNLOAD_TOTAL_TIMEOUT)
                .await
                .map_err(|e| match e {
                    FetchError::RateLimited {
                        site,
                        retry_after_secs,
                    } if retry_after_secs > MAX_HLS_INPLACE_RETRY_SECS => FetchError::RateLimited {
                        site,
                        retry_after_secs,
                    },
                    other => remux_prep_error(format!("{context}: {other}")),
                })
        }
        Err(FetchError::Http(_) | FetchError::Transient(_)) => {
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            crate::site::download_media_limited(url, cap, crate::site::DOWNLOAD_TOTAL_TIMEOUT)
                .await
                .map_err(|e| match e {
                    FetchError::RateLimited {
                        site,
                        retry_after_secs,
                    } if retry_after_secs > MAX_HLS_INPLACE_RETRY_SECS => FetchError::RateLimited {
                        site,
                        retry_after_secs,
                    },
                    other => remux_prep_error(format!("{context}: {other}")),
                })
        }
        Ok(bytes) => Ok(bytes),
        Err(other) => Err(remux_prep_error(format!("{context}: {other}"))),
    }
}

enum VariantRemuxOutcome {
    Done(PathBuf),
    TryLower,
}

async fn remux_hls_variant(
    bandwidth: u64,
    segments: &[String],
    out_dir: &Path,
    idx: usize,
) -> Result<VariantRemuxOutcome, FetchError> {
    let frames_dir = crate::site::create_tempdir("bsky video segments tempdir")?;
    let outcome: Result<VariantRemuxOutcome, FetchError> = async {
        // Segments are fetched concurrently under a small bound, and written
        // with `tokio::fs` so multi-megabyte writes never block the executor.
        let mut total: u64 = 0;
        let mut written: Vec<(usize, PathBuf)> = Vec::with_capacity(segments.len());
        let mut next = 0;
        let mut set = tokio::task::JoinSet::new();
        let mut exceeded_budget = false;
        loop {
            while set.len() < SEGMENT_CONCURRENCY && next < segments.len() {
                let i = next;
                next += 1;
                let seg = segments[i].clone();
                let path = frames_dir.path().join(format!("seg_{i:04}.ts"));
                set.spawn(async move {
                    let context = format!("bsky segment {i}");
                    let bytes = fetch_hls(&seg, 20 * 1024 * 1024, &context).await?;
                    tokio::fs::write(&path, &bytes)
                        .await
                        .map_err(|e| remux_prep_error(format!("bsky segment {i}: {e}")))?;
                    Ok::<_, FetchError>((i, bytes.len() as u64, path))
                });
            }
            let Some(joined) = set.join_next().await else {
                break;
            };
            let (i, len, path) = joined
                .map_err(|e| remux_prep_error(format!("bsky segment task panicked: {e}")))??;
            total += len;
            if total > MAX_HLS_TS_BYTES {
                exceeded_budget = true;
                break;
            }
            written.push((i, path));
        }
        drop(set);
        if exceeded_budget {
            log::debug!("bsky variant (bandwidth={bandwidth}) exceeded TS size cap; trying lower");
            return Ok(VariantRemuxOutcome::TryLower);
        }
        let list = concat_list(&mut written);
        let list_path = frames_dir.path().join("list.txt");
        tokio::fs::write(&list_path, &list)
            .await
            .map_err(remux_prep_error)?;

        let output = out_dir.join(format!("video_{idx}.mp4"));
        let list_str = list_path.to_string_lossy().into_owned();
        let output_str = output.to_string_lossy().into_owned();
        crate::site::run_ffmpeg(
            &[
                "-y",
                "-f",
                "concat",
                "-safe",
                "0",
                "-i",
                &list_str,
                "-c",
                "copy",
                "-movflags",
                "+faststart",
                &output_str,
            ],
            std::time::Duration::from_secs(300),
        )
        .await
        .map_err(remux_prep_error)?;
        let out_size = tokio::fs::metadata(&output)
            .await
            .map_err(|e| remux_prep_error(format!("bsky mp4 metadata: {e}")))?
            .len();
        if out_size <= crate::site::MAX_TELEGRAM_VIDEO_BYTES {
            return Ok(VariantRemuxOutcome::Done(output));
        }
        log::debug!(
            "bsky variant (bandwidth={bandwidth}) remuxed to {out_size} bytes (> 50 MiB); trying lower"
        );
        Ok(VariantRemuxOutcome::TryLower)
    }
    .await;
    // `frames_dir` may hold hundreds of segment files; clean it up off the
    // async executor thread regardless of outcome.
    crate::site::cleanup_tempdir(frames_dir).await;
    outcome
}

/// Downloads an HLS playlist (master or media) and remuxes its segments to a
/// single MP4 via ffmpeg within Telegram's 50 MiB limit. `Ok(None)` when
/// ffmpeg is missing.
///
/// Verified live (2026-08): bsky master playlists carry `#EXT-X-STREAM-INF`
/// variant lines (e.g. `720p/video.m3u8?session_id=…`), and the media
/// playlists are VOD MPEG-TS segments (`videoN.ts?…`) without EXT-X-MAP, so
/// a plain `-f concat -c copy` remux is valid.
pub(super) async fn resolve_bsky_video(
    playlist_url: &str,
    out_dir: &Path,
    idx: usize,
) -> Result<Option<PathBuf>, FetchError> {
    if crate::site::ffmpeg_missing() {
        return Ok(None);
    }
    let master = fetch_hls(playlist_url, 1_048_576, "bsky video master playlist").await?;
    let master = String::from_utf8_lossy(&master);

    let (candidates, mut cached_first) = if master.contains("#EXT-X-STREAM-INF") {
        let variants = parse_master_variants(&master, playlist_url).map_err(remux_prep_error)?;
        let first_url = variants[0].1.clone();
        let first_bytes = fetch_hls(&first_url, 1_048_576, "bsky video media playlist").await?;
        let first_text = String::from_utf8_lossy(&first_bytes).into_owned();
        let duration_secs = parse_playlist_duration_secs(&first_text);
        let start_idx = select_starting_variant_index(&variants, duration_secs, MAX_HLS_TS_BYTES);
        let cached = if start_idx == 0 {
            Some(first_text)
        } else {
            log::debug!(
                "bsky skipping {} higher-bitrate variant(s) (duration={duration_secs:.1}s)",
                start_idx
            );
            None
        };
        (variants[start_idx..].to_vec(), cached)
    } else {
        (
            vec![(0, playlist_url.to_string())],
            Some(master.into_owned()),
        )
    };

    for (bandwidth, variant_url) in candidates {
        let variant = match cached_first.take() {
            Some(text) => text,
            None => {
                let bytes = fetch_hls(&variant_url, 1_048_576, "bsky video media playlist").await?;
                String::from_utf8_lossy(&bytes).into_owned()
            }
        };
        // Segment URIs: non-#, non-empty lines, resolved relative to the playlist.
        let base = url::Url::parse(&variant_url)
            .map_err(|e| remux_prep_error(format!("bsky playlist URL: {e}")))?;
        let segments: Vec<String> = variant
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
            .map(|l| base.join(l).map(|u| u.to_string()))
            .collect::<Result<_, _>>()
            .map_err(|e| remux_prep_error(format!("bsky segment URL: {e}")))?;
        if segments.is_empty() {
            return Err(remux_prep_error("bsky video playlist has no segments"));
        }
        if segments.len() > 500 {
            return Err(remux_prep_error("bsky video has too many segments"));
        }

        if let VariantRemuxOutcome::Done(output) =
            remux_hls_variant(bandwidth, &segments, out_dir, idx).await?
        {
            return Ok(Some(output));
        }
    }
    Err(remux_prep_error(
        "bsky video exceeds Telegram 50 MiB upload limit",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The downloads finish in completion order; ffmpeg concatenates whatever
    /// order `list.txt` holds, so an unsorted list is a scrambled video rather
    /// than an error.
    #[test]
    fn concat_list_is_in_segment_order() {
        let mut files = vec![
            (2, PathBuf::from("/t/seg_0002.ts")),
            (0, PathBuf::from("/t/seg_0000.ts")),
            (1, PathBuf::from("/t/seg_0001.ts")),
        ];
        assert_eq!(
            concat_list(&mut files),
            "file '/t/seg_0000.ts'\nfile '/t/seg_0001.ts'\nfile '/t/seg_0002.ts'\n"
        );
    }

    #[test]
    fn selects_highest_hls_variant_estimated_under_budget() {
        let master = "\
#EXTM3U
#EXT-X-STREAM-INF:BANDWIDTH=1000000,RESOLUTION=640x360
360p/video.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=8000000,RESOLUTION=1920x1080
1080p/video.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=3500000,RESOLUTION=1280x720
720p/video.m3u8
";
        let variants =
            parse_master_variants(master, "https://video.bsky.app/master/playlist.m3u8").unwrap();
        assert_eq!(variants.len(), 3);
        assert_eq!(variants[0].0, 8_000_000);
        assert_eq!(
            variants[0].1,
            "https://video.bsky.app/master/1080p/video.m3u8"
        );
        assert_eq!(variants[1].0, 3_500_000);
        assert_eq!(variants[2].0, 1_000_000);

        let media = "\
#EXTM3U
#EXTINF:10.5,
seg0.ts
#EXTINF:59.5,
seg1.ts
#EXT-X-ENDLIST
";
        let duration = parse_playlist_duration_secs(media);
        assert!((duration - 70.0).abs() < 1e-6);

        // At 70s under 55 MiB:
        // - 8 Mbps ~= 70 MB (> 55 MiB) -> skip
        // - 3.5 Mbps ~= 30.6 MB (<= 55 MiB) -> pick index 1 (720p)
        assert_eq!(
            select_starting_variant_index(&variants, duration, MAX_HLS_TS_BYTES),
            1
        );

        // Short 10s clip: 8 Mbps ~= 10 MB -> pick index 0 (1080p)
        assert_eq!(
            select_starting_variant_index(&variants, 10.0, MAX_HLS_TS_BYTES),
            0
        );

        // Very long 600s clip: all exceed 55 MiB -> fall back to lowest variant (index 2)
        assert_eq!(
            select_starting_variant_index(&variants, 600.0, MAX_HLS_TS_BYTES),
            2
        );
    }
}
