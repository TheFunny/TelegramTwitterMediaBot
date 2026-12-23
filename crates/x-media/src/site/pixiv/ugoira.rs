//! Pixiv ugoira frame-archive extraction and MP4 transcoding via `ffmpeg`.

use super::model::{UgoiraFrameModel, UgoiraMetadataModel};
use crate::site::FetchError;
use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

const MAX_UGOIRA_FRAMES: usize = 5_000;
const MAX_UGOIRA_UNPACKED_BYTES: u64 = 512 * 1024 * 1024;
const TARGET_UGOIRA_BYTES: u64 = 45 * 1024 * 1024;

fn check_ugoira_archive_size(entries: usize, unpacked: u64) -> Result<(), &'static str> {
    if entries > MAX_UGOIRA_FRAMES {
        return Err("ugoira has too many frames");
    }
    if unpacked > MAX_UGOIRA_UNPACKED_BYTES {
        return Err("ugoira exceeds total unpacked size cap");
    }
    Ok(())
}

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
    output: &Path,
    timeout: Duration,
) -> Result<u64, String> {
    let [bitrate_arg, maxrate_arg, bufsize_arg] = crate::site::bitrate_args(kbps);
    crate::site::encode_h264_mp4(
        &["-f", "concat", "-safe", "0", "-i", list_str],
        vf,
        &[
            "-b:v",
            &bitrate_arg,
            "-maxrate",
            &maxrate_arg,
            "-bufsize",
            &bufsize_arg,
        ],
        &[],
        output,
        timeout,
    )
    .await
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

fn unpack_ugoira_zip(
    zip_path: &Path,
    frames: &[UgoiraFrameModel],
) -> Result<(tempfile::TempDir, tempfile::TempDir, PathBuf), String> {
    let frames_dir = tempfile::Builder::new()
        .prefix(crate::TEMP_FILE_PREFIX)
        .tempdir()
        .map_err(|e| e.to_string())?;
    let out_dir = tempfile::Builder::new()
        .prefix(crate::TEMP_FILE_PREFIX)
        .tempdir()
        .map_err(|e| e.to_string())?;
    let mut archive =
        zip::ZipArchive::new(std::fs::File::open(zip_path).map_err(|e| e.to_string())?)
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
    let list = build_ugoira_concat_list(frames, &extracted, &fallback_order)?;
    let list_path = frames_dir.path().join("list.txt");
    std::fs::write(&list_path, list).map_err(|e| e.to_string())?;
    Ok((frames_dir, out_dir, list_path))
}

/// Downloads the ugoira frame zip described by `metadata` and encodes one MP4
/// within Telegram's 50 MiB upload limit. Returns the MP4 path plus the temp
/// directory that must stay alive until upload finishes.
pub(super) async fn encode_ugoira(
    illust_id: u64,
    metadata: UgoiraMetadataModel,
) -> Result<Option<(PathBuf, tempfile::TempDir)>, FetchError> {
    if metadata.frames.is_empty() {
        return Ok(None);
    }
    check_ugoira_archive_size(metadata.frames.len(), 0)
        .map_err(|e| FetchError::MediaPrep(e.to_string()))?;
    let zip_url = metadata
        .zip_url
        .clone()
        .or_else(|| metadata.zip_urls.as_ref().map(|z| z.medium.clone()));
    let Some(zip_url) = zip_url else {
        return Ok(None);
    };
    // Stream the frame zip to a temp file instead of buffering it in memory:
    // ugoira zips can be hundreds of MB.
    let zip_file = crate::site::download_to_temp_file(&zip_url, ".zip", 512 * 1024 * 1024)
        .await
        .map_err(|e| crate::site::map_media_download_error("frame zip download failed", e))?;
    let frames = metadata.frames;
    let duration_secs = ugoira_duration_secs(&frames);
    let unpacked = tokio::task::spawn_blocking(move || unpack_ugoira_zip(zip_file.path(), &frames))
        .await
        .map_err(|e| {
            log::error!("ugoira unzip worker panicked for [key=pixiv:{illust_id}]: {e}");
            FetchError::MediaPrep(format!("ugoira worker failed: {e}"))
        })?;
    let (frames_dir, out_dir, list_path) = match unpacked {
        Ok(tuple) => tuple,
        Err(message) => {
            return Err(FetchError::MediaPrep(format!(
                "ugoira encode failed: {message}"
            )));
        }
    };
    let encode_result: Result<PathBuf, String> = async {
        let output = out_dir.path().join("ugoira.mp4");
        let list_str = list_path.to_string_lossy().into_owned();
        let timeout = Duration::from_secs(300);
        // libx264 needs even dimensions; pixiv ugoira frames can be odd-sized
        // (e.g. 277x405).
        let encoded_size = crate::site::encode_h264_mp4(
            &["-f", "concat", "-safe", "0", "-i", &list_str],
            crate::site::EVEN_DIMENSIONS_VF,
            &[],
            &[],
            &output,
            timeout,
        )
        .await?;
        if encoded_size > crate::site::MAX_TELEGRAM_VIDEO_BYTES {
            let kbps = target_ugoira_bitrate_kbps(duration_secs, TARGET_UGOIRA_BYTES);
            let fit_output = out_dir.path().join("ugoira_fit.mp4");
            let fit_size = encode_ugoira_with_bitrate(
                &list_str,
                crate::site::EVEN_DIMENSIONS_VF,
                kbps,
                &fit_output,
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
                    &output,
                    timeout,
                )
                .await?;
                if half_size > crate::site::MAX_TELEGRAM_VIDEO_BYTES {
                    return Err("ugoira mp4 exceeds Telegram 50 MiB upload limit".to_string());
                }
            }
        }
        Ok(output)
    }
    .await;
    // `frames_dir` may hold hundreds of extracted frame files; clean it up off
    // the async executor thread.
    crate::site::cleanup_tempdir(frames_dir).await;
    match encode_result {
        Ok(output_path) => Ok(Some((output_path, out_dir))),
        Err(message) => Err(FetchError::MediaPrep(format!(
            "ugoira encode failed: {message}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ugoira_budget_enforces_frame_and_unpacked_byte_caps() {
        assert!(check_ugoira_archive_size(MAX_UGOIRA_FRAMES, MAX_UGOIRA_UNPACKED_BYTES).is_ok());

        let too_many_frames = check_ugoira_archive_size(MAX_UGOIRA_FRAMES + 1, 0).unwrap_err();
        assert!(
            too_many_frames.contains("too many frames"),
            "{too_many_frames}"
        );

        let too_many_bytes =
            check_ugoira_archive_size(1, MAX_UGOIRA_UNPACKED_BYTES + 1).unwrap_err();
        assert!(
            too_many_bytes.contains("unpacked size cap"),
            "{too_many_bytes}"
        );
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

    #[test]
    fn build_ugoira_concat_list_handles_empty_prefixes_fallback_and_zero_delay() {
        assert_eq!(
            build_ugoira_concat_list(&[], &HashMap::new(), &[]).unwrap_err(),
            "empty frame metadata"
        );

        let mut extracted = HashMap::new();
        extracted.insert("000000.jpg".into(), PathBuf::from("/tmp/img_00000.jpg"));
        let fallback = vec![
            PathBuf::from("/tmp/img_00000.jpg"),
            PathBuf::from("/tmp/img_00001.png"),
        ];
        let frames = vec![
            // Nested path matches basename in `extracted`; zero delay clamps to 1ms.
            UgoiraFrameModel {
                file: "nested/dir/000000.jpg".into(),
                delay: 0,
            },
            // Empty filename falls back to positional order.
            UgoiraFrameModel {
                file: String::new(),
                delay: 50,
            },
        ];
        let list = build_ugoira_concat_list(&frames, &extracted, &fallback).unwrap();
        assert_eq!(
            list,
            "file '/tmp/img_00000.jpg'\nduration 0.001000\n\
             file '/tmp/img_00001.png'\nduration 0.050000\n\
             file '/tmp/img_00001.png'\n"
        );

        // Missing both name and fallback errors cleanly.
        let err = build_ugoira_concat_list(
            &[UgoiraFrameModel {
                file: "missing.jpg".into(),
                delay: 100,
            }],
            &HashMap::new(),
            &[],
        )
        .unwrap_err();
        assert!(err.contains("missing ugoira frame 0"), "{err}");
    }

    #[test]
    fn unpack_ugoira_zip_sanitizes_traversal_detects_magic_ext_and_rejects_empty() {
        // 1. Empty zip fails cleanly.
        let empty_zip = tempfile::NamedTempFile::new().unwrap();
        zip::ZipWriter::new(std::fs::File::create(empty_zip.path()).unwrap())
            .finish()
            .unwrap();
        let err = unpack_ugoira_zip(empty_zip.path(), &[]).unwrap_err();
        assert_eq!(err, "empty frame zip");

        // 2. Directory entries are skipped, traversal paths are sanitized to
        //    basenames inside `frames_dir`, and PNG/GIF/JPG magic bytes drive
        //    the extracted file extensions.
        let zip_file = tempfile::NamedTempFile::new().unwrap();
        let mut writer = zip::ZipWriter::new(std::fs::File::create(zip_file.path()).unwrap());
        let opts = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        writer.add_directory("nested/", opts).unwrap();
        for (name, bytes) in [
            ("../../000000.png", &b"\x89PNG\r\n\x1a\npngdata"[..]),
            ("sub/000001.gif", &b"GIF89agifdata"[..]),
            ("000002.jpg", &b"\xFF\xD8\xFFjpgdata"[..]),
        ] {
            writer.start_file(name, opts).unwrap();
            std::io::Write::write_all(&mut writer, bytes).unwrap();
        }
        writer.finish().unwrap();

        let frames = vec![
            UgoiraFrameModel {
                file: "000001.gif".into(),
                delay: 100,
            },
            UgoiraFrameModel {
                file: "000000.png".into(),
                delay: 200,
            },
            UgoiraFrameModel {
                file: "000002.jpg".into(),
                delay: 300,
            },
        ];
        let (frames_dir, _out_dir, list_path) =
            unpack_ugoira_zip(zip_file.path(), &frames).unwrap();
        assert!(frames_dir.path().join("img_00000.png").exists());
        assert!(frames_dir.path().join("img_00001.gif").exists());
        assert!(frames_dir.path().join("img_00002.jpg").exists());
        let list = std::fs::read_to_string(list_path).unwrap();
        assert!(list.contains("img_00001.gif'\nduration 0.100000"), "{list}");
        assert!(list.contains("img_00000.png'\nduration 0.200000"), "{list}");
        assert!(list.contains("img_00002.jpg'\nduration 0.300000"), "{list}");
    }
}
