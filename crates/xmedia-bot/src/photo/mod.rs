//! Pure-Rust photo processing: brings a downloaded photo within Telegram's
//! limits (width + height ≤ 10000 px, aspect ratio ≤ 20:1, bytes ≤ 10 MiB)
//! without ffmpeg.
//!
//! Stack: `png` (image-png) for PNG decode/encode, `zune-jpeg` for JPEG
//! decode, `image-webp` for static WebP decode, `fast_image_resize` (Lanczos3)
//! for downsampling, `jpeg-encoder` for JPEG output, plus a pure-Rust TIFF IFD0
//! EXIF orientation reader/rotator for JPEG inputs.
//!
//! Bit-depth rule: a PNG above 24 bits (32-bit RGBA or 16-bit per channel)
//! is reduced to 24-bit RGB; 24-bit and lower depths are left untouched —
//! gray stays gray, never upconverted. The only upconversion is palette
//! expansion, which resampling requires. Alpha is flattened onto white (JPEG
//! and 24-bit RGB have no alpha channel).

mod exif;

use exif::{apply_exif_orientation_rgb, parse_jpeg_exif_orientation};
use std::io::Write;
use std::sync::LazyLock;

use fast_image_resize as fir;
use tempfile::NamedTempFile;

/// Telegram rejects photos whose width + height exceed this limit
/// (PHOTO_INVALID_DIMENSIONS). Verified empirically: 6300x3730 (sum 10030)
/// fails, 6100x3900 (sum 10000) passes.
pub const PHOTO_MAX_DIMENSION_SUM: u32 = 10000;
/// Resize target with a safety margin so rounding cannot cross the cap.
pub const PHOTO_TARGET_DIMENSION_SUM: u32 = 9900;
/// Telegram also rejects `sendPhoto` when `max(w, h) / min(w, h) > 20`
/// (PHOTO_INVALID_DIMENSIONS) even when the dimension sum is under 10000.
/// Those ultra-long images are sent as original documents instead.
pub const PHOTO_MAX_ASPECT_RATIO: u32 = 20;
/// Photo upload cap (bytes): Telegram rejects a larger `sendPhoto`, so the bot
/// falls back to a smaller media URL instead. Videos and animations have their
/// own, larger cap — `send::upload::MAX_MEDIA_UPLOAD_BYTES` — and never become
/// photos.
pub const MAX_UPLOAD_BYTES: u64 = 10 * 1024 * 1024;
/// Decode budget (bytes), derived from the memory budget below. A photo's peak
/// is `download + 2.5 × decode + upload cap` (see `processing_peak_bytes`), so
/// the decode buffer is what remains after the download and the upload
/// allowance, divided by 2.5: (512 − 32 − 10) MiB × 2/5 = 188 MiB. A larger
/// photo degrades to the smaller URL instead.
pub(crate) const MAX_DECODE_BYTES: u64 =
    (MEMORY_UNITS as u64 * MEMORY_UNIT_BYTES - MAX_PHOTO_DOWNLOAD_BYTES - MAX_UPLOAD_BYTES) * 2 / 5;
/// Cap for *downloading* a photo in the send fallback, kept separate from the
/// decode budget above: the whole body is buffered before it is processed, once
/// per download slot in flight, while the decode budget is about a single
/// buffer. Telegram's *photo* upload cap is 10 MiB, so a photo this large can
/// only be sent after a downscale that its reduced variant serves just as
/// well — over the cap the item degrades to the smaller URL
/// (`FallbackError::MediaTooLarge`), it is never an error.
pub(crate) const MAX_PHOTO_DOWNLOAD_BYTES: u64 = 32 * 1024 * 1024;

/// Size of one memory-budget unit. Small enough that ordinary photos do not
/// queue behind each other, coarse enough that the semaphore is not a counter
/// per megabyte.
const MEMORY_UNIT_BYTES: u64 = 64 * 1024 * 1024;

/// Process-wide memory budget for photo preparation, in [`MEMORY_UNIT_BYTES`]
/// units: 512 MiB. `PREP_SLOTS` bounds how many items are prepared at once but
/// not how much memory they hold, so [`MAX_DECODE_BYTES`] is derived to keep one
/// photo's worst-case peak inside this budget, not just its decode buffer.
/// Each item charges what it actually holds (its
/// downloaded bytes plus the decode buffer its header predicts), so a 10-image
/// album of ordinary photos still runs several at a time while huge ones
/// serialize.
const MEMORY_UNITS: u32 = 8;

static MEMORY_BUDGET: LazyLock<std::sync::Arc<tokio::sync::Semaphore>> =
    LazyLock::new(|| std::sync::Arc::new(tokio::sync::Semaphore::new(MEMORY_UNITS as usize)));

/// The buffer `w`×`h` needs in `channels` output channels — the one number the
/// per-photo guards and the reservation below both use, so they cannot drift.
fn decode_bytes(w: u32, h: u32, channels: usize) -> u64 {
    (w as u64) * (h as u64) * channels as u64
}

fn memory_units(bytes: u64) -> u32 {
    bytes
        .div_ceil(MEMORY_UNIT_BYTES)
        .clamp(1, MEMORY_UNITS as u64) as u32
}

/// Conservative peak estimate for one photo preparation. The source bytes,
/// decoded pixels, any RGBA-to-RGB copy, resize output, and encoded output
/// can coexist briefly; charging only `w*h*channels` under-counts the real
/// process peak.
fn processing_peak_bytes(downloaded: u64, decode: u64) -> u64 {
    downloaded
        .saturating_add(decode)
        .saturating_add(decode / 2)
        .saturating_add(decode)
        .saturating_add(MAX_UPLOAD_BYTES)
}

/// Reserves `bytes` of the preparation budget until the returned permit drops.
pub(crate) async fn reserve_memory(bytes: u64) -> tokio::sync::OwnedSemaphorePermit {
    reserve(std::sync::Arc::clone(&MEMORY_BUDGET), bytes).await
}

/// Upgrades an existing memory reservation to cover `target_bytes`.
///
/// When the extra permits are immediately available (or `held` already covers
/// `target_bytes`), merges them in place so there is no uncounted memory window
/// between download and decode. Under contention, releases `held` before
/// awaiting the full `target_units` so concurrent upgraders can never deadlock
/// in hold-and-wait.
pub(crate) async fn upgrade_memory_reservation(
    held: tokio::sync::OwnedSemaphorePermit,
    target_bytes: u64,
) -> tokio::sync::OwnedSemaphorePermit {
    upgrade_reservation(std::sync::Arc::clone(&MEMORY_BUDGET), held, target_bytes).await
}

async fn upgrade_reservation(
    budget: std::sync::Arc<tokio::sync::Semaphore>,
    mut held: tokio::sync::OwnedSemaphorePermit,
    target_bytes: u64,
) -> tokio::sync::OwnedSemaphorePermit {
    let target_units = memory_units(target_bytes);
    let held_units = held.num_permits() as u32;
    let Some(extra) = target_units.checked_sub(held_units).filter(|&n| n > 0) else {
        return held;
    };
    if let Ok(more) = std::sync::Arc::clone(&budget).try_acquire_many_owned(extra) {
        held.merge(more);
        return held;
    }
    drop(held);
    reserve(budget, target_bytes).await
}

/// [`reserve_memory`] against a caller-chosen budget; the tests pass their own
/// so they do not fight over the process-wide one.
async fn reserve(
    budget: std::sync::Arc<tokio::sync::Semaphore>,
    bytes: u64,
) -> tokio::sync::OwnedSemaphorePermit {
    budget
        .acquire_many_owned(memory_units(bytes))
        .await
        .expect("memory budget semaphore closed")
}

/// The processing decision for one downloaded photo, taken from its header
/// alone — the one place the within-limits test and the decode-size guard
/// live, so the memory reservation and the branch that acts on it cannot
/// drift.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PhotoPlan {
    /// Already within Telegram's limits (dimension sum, aspect ratio, and
    /// upload cap): the downloaded file is uploaded untouched, no decode buffer.
    AsIs,
    /// Aspect ratio exceeds [`PHOTO_MAX_ASPECT_RATIO`] (20:1): Telegram
    /// refuses `sendPhoto` regardless of scaling, so upload as a document.
    SendAsDocument,
    /// Needs processing: the decode buffer it will allocate, in bytes.
    Decode(u64),
    /// Processing would need a decode buffer over [`MAX_DECODE_BYTES`]: the
    /// caller falls back to the item's smaller URL.
    TooLarge,
    /// Unsupported format or animated WebP: fall back to the item's smaller
    /// URL without decoding or writing a temp file.
    Unsupported,
}

fn is_extreme_aspect_ratio(w: u32, h: u32) -> bool {
    w == 0 || h == 0 || (w.max(h) as u64) > (w.min(h) as u64) * (PHOTO_MAX_ASPECT_RATIO as u64)
}

/// [`PhotoPlan`] for a photo whose header said `w`×`h` in `channels` output
/// channels, `len` bytes long.
fn plan_photo(w: u32, h: u32, len: usize, channels: usize) -> PhotoPlan {
    if is_extreme_aspect_ratio(w, h) {
        return PhotoPlan::SendAsDocument;
    }
    if (w as u64) + (h as u64) <= PHOTO_MAX_DIMENSION_SUM as u64 && len as u64 <= MAX_UPLOAD_BYTES {
        return PhotoPlan::AsIs;
    }
    let bytes = decode_bytes(w, h, channels);
    if bytes > MAX_DECODE_BYTES {
        PhotoPlan::TooLarge
    } else {
        PhotoPlan::Decode(bytes)
    }
}

/// Static WebP images can never be sent as-is via `sendPhoto` (Telegram rejects
/// `.webp`), so normal dimensions still need a decode + JPEG transcode unless
/// their aspect ratio triggers document fallback.
fn plan_webp(w: u32, h: u32, channels: usize) -> PhotoPlan {
    if is_extreme_aspect_ratio(w, h) {
        return PhotoPlan::SendAsDocument;
    }
    let bytes = decode_bytes(w, h, channels);
    if bytes > MAX_DECODE_BYTES {
        PhotoPlan::TooLarge
    } else {
        PhotoPlan::Decode(bytes)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PhotoFormat {
    Png,
    Jpeg,
    WebP,
}

impl PhotoFormat {
    fn ext(self) -> &'static str {
        match self {
            PhotoFormat::Png => "png",
            PhotoFormat::Jpeg => "jpg",
            PhotoFormat::WebP => "webp",
        }
    }

    fn label(self) -> &'static str {
        match self {
            PhotoFormat::Png => "png",
            PhotoFormat::Jpeg => "jpeg",
            PhotoFormat::WebP => "webp",
        }
    }
}

fn detect_photo_format(bytes: &[u8]) -> Option<PhotoFormat> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some(PhotoFormat::Png)
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some(PhotoFormat::Jpeg)
    } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some(PhotoFormat::WebP)
    } else {
        None
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum InspectedKind {
    Supported { format: PhotoFormat, w: u32, h: u32 },
    AnimatedWebP,
    UnsupportedFormat,
}

/// Result of a single header-only inspection of downloaded photo bytes.
/// Carries both the memory reservation budget and the resolved [`PhotoPlan`]
/// so callers compute the budget once and pass the plan straight into
/// [`prepare_inspected_photo`] without parsing headers twice.
#[derive(Clone, Copy, Debug)]
pub(crate) struct InspectedPhoto {
    kind: InspectedKind,
    plan: PhotoPlan,
    budget_bytes: u64,
}

impl InspectedPhoto {
    pub(crate) fn budget_bytes(&self) -> u64 {
        self.budget_bytes
    }
}

/// Inspects a downloaded photo's header once to determine its format,
/// dimensions, processing plan, and peak memory budget.
pub(crate) fn inspect_photo(bytes: &[u8]) -> Result<InspectedPhoto, String> {
    let (kind, plan) = match detect_photo_format(bytes) {
        Some(PhotoFormat::Png) => {
            let (w, h, color) = parse_png_output_info(bytes)?;
            (
                InspectedKind::Supported {
                    format: PhotoFormat::Png,
                    w,
                    h,
                },
                plan_photo(w, h, bytes.len(), output_channels(color)),
            )
        }
        Some(PhotoFormat::Jpeg) => {
            let (w, h) = jpeg_dims(bytes)?;
            (
                InspectedKind::Supported {
                    format: PhotoFormat::Jpeg,
                    w,
                    h,
                },
                plan_photo(w, h, bytes.len(), 3),
            )
        }
        Some(PhotoFormat::WebP) => {
            let (w, h, channels, animated) = parse_webp_info(bytes)?;
            if animated {
                (InspectedKind::AnimatedWebP, PhotoPlan::Unsupported)
            } else {
                (
                    InspectedKind::Supported {
                        format: PhotoFormat::WebP,
                        w,
                        h,
                    },
                    plan_webp(w, h, channels),
                )
            }
        }
        None => (InspectedKind::UnsupportedFormat, PhotoPlan::Unsupported),
    };
    let budget_bytes = match plan {
        PhotoPlan::Decode(decode) => processing_peak_bytes(bytes.len() as u64, decode),
        PhotoPlan::AsIs
        | PhotoPlan::SendAsDocument
        | PhotoPlan::TooLarge
        | PhotoPlan::Unsupported => bytes.len() as u64,
    };
    Ok(InspectedPhoto {
        kind,
        plan,
        budget_bytes,
    })
}

/// The memory budget for one photo preparation, from its header alone.
#[cfg(test)]
pub(crate) fn prepare_budget_bytes(bytes: &[u8]) -> u64 {
    inspect_photo(bytes)
        .map(|inspected| inspected.budget_bytes())
        .unwrap_or(bytes.len() as u64)
}

/// WebP header info without decoding pixels: `(width, height, channels, is_animated)`.
fn parse_webp_info(bytes: &[u8]) -> Result<(u32, u32, usize, bool), String> {
    let decoder = image_webp::WebPDecoder::new(std::io::Cursor::new(bytes))
        .map_err(|e| format!("webp headers: {e}"))?;
    let (w, h) = decoder.dimensions();
    let channels = if decoder.has_alpha() { 4 } else { 3 };
    Ok((w, h, channels, decoder.is_animated()))
}

/// JPEG dimensions from the headers, without decoding any pixels.
fn jpeg_dims(bytes: &[u8]) -> Result<(u32, u32), String> {
    let mut decoder = zune_jpeg::JpegDecoder::new(std::io::Cursor::new(bytes));
    decoder
        .decode_headers()
        .map_err(|e| format!("jpeg headers: {e}"))?;
    let info = decoder.info().ok_or("jpeg info unavailable")?;
    Ok((info.width as u32, info.height as u32))
}

/// JPEG initial output quality (1-100) and fallback quality ladder.
const JPEG_QUALITY: u8 = 90;
const JPEG_QUALITY_STEPS: [u8; 3] = [JPEG_QUALITY, 80, 70];
const MAX_DOWNSCALE_ROUNDS: usize = 4;

/// What to upload for a downloaded photo.
#[derive(Debug)]
pub enum PhotoPrep {
    /// Upload this file as a photo (the original when within limits, else the
    /// processed copy).
    Upload(NamedTempFile),
    /// Aspect ratio exceeds Telegram's 20:1 photo cap: send as a document
    /// instead of a photo.
    SendAsDocument(NamedTempFile),
    /// The photo cannot be brought within Telegram's limits — the caller
    /// falls back to the item's smaller URL.
    UseFallback,
}

/// A decoded image buffer tagged with its channel layout.
#[derive(Debug)]
enum PixBuf {
    Gray(Vec<u8>),
    GrayAlpha(Vec<u8>),
    Rgb(Vec<u8>),
}

impl PixBuf {
    fn pixel_type(&self) -> fir::PixelType {
        match self {
            PixBuf::Gray(_) => fir::PixelType::U8,
            PixBuf::GrayAlpha(_) => fir::PixelType::U8x2,
            PixBuf::Rgb(_) => fir::PixelType::U8x3,
        }
    }

    fn into_vec(self) -> Vec<u8> {
        match self {
            PixBuf::Gray(v) | PixBuf::GrayAlpha(v) | PixBuf::Rgb(v) => v,
        }
    }
}

/// Executes the preparation plan produced by [`inspect_photo`], writing a temp
/// file at most once — original bytes for `AsIs`/`SendAsDocument`, processed
/// bytes for `Decode`, and zero disk writes for `TooLarge`/unsupported inputs.
pub(crate) fn prepare_inspected_photo(
    bytes: &[u8],
    inspected: InspectedPhoto,
) -> Result<PhotoPrep, String> {
    match inspected.kind {
        InspectedKind::AnimatedWebP => {
            log::warn!(
                "animated WebP photo ({} bytes) unsupported; falling back to smaller media",
                bytes.len()
            );
            Ok(PhotoPrep::UseFallback)
        }
        InspectedKind::UnsupportedFormat => {
            log::warn!(
                "photo ({} bytes) in unsupported format; falling back to smaller media",
                bytes.len()
            );
            Ok(PhotoPrep::UseFallback)
        }
        InspectedKind::Supported { format, w, h } => {
            if let Some(early) =
                finish_early_plan(inspected.plan, bytes, format.ext(), format.label(), w, h)?
            {
                return Ok(early);
            }
            match format {
                PhotoFormat::Png => decode_and_process_png(bytes),
                PhotoFormat::Jpeg => decode_and_process_jpeg(bytes),
                PhotoFormat::WebP => decode_and_process_webp(bytes),
            }
        }
    }
}

/// Entry point: detects the format, inspects headers once, and writes a temp
/// file at most once.
#[cfg(test)]
pub fn prepare_photo(bytes: &[u8]) -> Result<PhotoPrep, String> {
    let inspected = inspect_photo(bytes)?;
    prepare_inspected_photo(bytes, inspected)
}

fn png_transforms() -> png::Transformations {
    png::Transformations::EXPAND | png::Transformations::STRIP_16
}

/// The PNG's IHDR as the crate reads it (signature through the first IDAT):
/// width/height/depth/color without decoding any pixels.
#[cfg(test)]
fn parse_png_header(bytes: &[u8]) -> Option<(u32, u32, png::BitDepth, png::ColorType)> {
    let reader = png::Decoder::new(std::io::Cursor::new(bytes))
        .read_info()
        .ok()?;
    let info = reader.info();
    Some((info.width, info.height, info.bit_depth, info.color_type))
}

/// Post-transform dimensions and color type (`EXPAND | STRIP_16`) so the
/// budget matches what decoding actually allocates (e.g. `Indexed + tRNS` →
/// 4-channel RGBA).
fn parse_png_output_info(bytes: &[u8]) -> Result<(u32, u32, png::ColorType), String> {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(bytes));
    decoder.set_transformations(png_transforms());
    let reader = decoder
        .read_info()
        .map_err(|e| format!("png decode: {e}"))?;
    let (out_color, _) = reader.output_color_type();
    let info = reader.info();
    Ok((info.width, info.height, out_color))
}

/// Output channels of a decoded frame for the given color type (post
/// STRIP_16; palette expands to RGB).
fn output_channels(color: png::ColorType) -> usize {
    match color {
        png::ColorType::Grayscale => 1,
        png::ColorType::GrayscaleAlpha => 2,
        png::ColorType::Rgb | png::ColorType::Indexed => 3,
        png::ColorType::Rgba => 4,
    }
}

/// The 32→24 rule: RGBA (32-bit) becomes RGB with alpha composited onto
/// white; 16-bit per channel was already stripped to 8-bit at decode.
fn flatten_rgba_to_rgb(rgba: &[u8]) -> Vec<u8> {
    let mut rgb = Vec::with_capacity(rgba.len() / 4 * 3);
    for px in rgba.as_chunks::<4>().0 {
        let a = px[3] as u32;
        for v in &px[..3] {
            // Over white: C = C*a/255 + 255*(1 - a/255).
            let v = (*v as u32 * a + 255 * (255 - a)) / 255;
            rgb.push(v.min(255) as u8);
        }
    }
    rgb
}

/// Lanczos3 downsampling via fast_image_resize.
fn resize_pix(pix: PixBuf, w: u32, h: u32, nw: u32, nh: u32) -> Result<PixBuf, String> {
    let pixel_type = pix.pixel_type();
    let src = fir::images::Image::from_vec_u8(w, h, pix.into_vec(), pixel_type)
        .map_err(|e| format!("resize input: {e}"))?;
    let mut dst = fir::images::Image::new(nw, nh, pixel_type);
    let mut resizer = fir::Resizer::new();
    let options = fir::ResizeOptions::default()
        .resize_alg(fir::ResizeAlg::Convolution(fir::FilterType::Lanczos3));
    resizer
        .resize(&src, &mut dst, &options)
        .map_err(|e| format!("resize: {e}"))?;
    let buf = dst.into_vec();
    Ok(match pixel_type {
        fir::PixelType::U8 => PixBuf::Gray(buf),
        fir::PixelType::U8x2 => PixBuf::GrayAlpha(buf),
        _ => PixBuf::Rgb(buf),
    })
}

fn encode_png(out: &mut Vec<u8>, pix: &PixBuf, w: u32, h: u32) -> Result<(), png::EncodingError> {
    let (color, buf) = match pix {
        PixBuf::Gray(v) => (png::ColorType::Grayscale, v.as_slice()),
        PixBuf::GrayAlpha(v) => (png::ColorType::GrayscaleAlpha, v.as_slice()),
        PixBuf::Rgb(v) => (png::ColorType::Rgb, v.as_slice()),
    };
    let mut encoder = png::Encoder::new(out, w, h);
    encoder.set_color(color);
    encoder.set_depth(png::BitDepth::Eight);
    // Fast zlib compression is 3–5x faster on multi-megapixel PNGs with only a
    // small size increase (and anything over Telegram's 10 MiB cap falls over
    // to JPEG anyway).
    encoder.set_compression(png::Compression::Fast);
    let mut writer = encoder.write_header()?;
    writer.write_image_data(buf)?;
    Ok(())
}

fn flatten_gray_alpha_to_gray(ga: &[u8]) -> Vec<u8> {
    ga.as_chunks::<2>()
        .0
        .iter()
        .map(|px| {
            let (g, a) = (px[0] as u32, px[1] as u32);
            ((g * a + 255 * (255 - a)) / 255).min(255) as u8
        })
        .collect()
}

#[cfg(test)]
fn encode_jpeg(pix: &PixBuf, w: u32, h: u32) -> Result<Vec<u8>, String> {
    encode_jpeg_with_quality(pix, w, h, JPEG_QUALITY)
}

fn encode_jpeg_with_quality(pix: &PixBuf, w: u32, h: u32, quality: u8) -> Result<Vec<u8>, String> {
    use jpeg_encoder::{ColorType, Encoder};
    let mut out = Vec::new();
    let encoder = Encoder::new(&mut out, quality);
    match pix {
        PixBuf::Gray(v) => encoder
            .encode(v, w as u16, h as u16, ColorType::Luma)
            .map_err(|e| format!("jpeg encode: {e}"))?,
        PixBuf::GrayAlpha(v) => {
            // JPEG has no alpha: composite onto white, output as gray.
            let gray = flatten_gray_alpha_to_gray(v);
            encoder
                .encode(&gray, w as u16, h as u16, ColorType::Luma)
                .map_err(|e| format!("jpeg encode: {e}"))?;
        }
        PixBuf::Rgb(v) => encoder
            .encode(v, w as u16, h as u16, ColorType::Rgb)
            .map_err(|e| format!("jpeg encode: {e}"))?,
    }
    Ok(out)
}

/// Encodes `pix` as JPEG under `max_bytes`, stepping quality down (`90 -> 80
/// -> 70`) and then downscaling iteratively if the byte cap is still exceeded.
fn encode_jpeg_under_cap(
    pix: PixBuf,
    mut w: u32,
    mut h: u32,
    max_bytes: u64,
) -> Result<Option<Vec<u8>>, String> {
    // Flatten GrayAlpha once up front instead of re-flattening on every
    // quality step and downscaling a 2-channel buffer unnecessarily.
    let mut pix = match pix {
        PixBuf::GrayAlpha(v) => PixBuf::Gray(flatten_gray_alpha_to_gray(&v)),
        other => other,
    };
    let mut last_len = 0u64;
    for quality in JPEG_QUALITY_STEPS {
        let out = encode_jpeg_with_quality(&pix, w, h, quality)?;
        last_len = out.len() as u64;
        if last_len <= max_bytes {
            return Ok(Some(out));
        }
    }
    for _ in 0..MAX_DOWNSCALE_ROUNDS {
        let scale = ((max_bytes as f64 / last_len.max(1) as f64).sqrt() * 0.92).clamp(0.5, 0.85);
        let nw = ((w as f64 * scale).round() as u32).max(1);
        let nh = ((h as f64 * scale).round() as u32).max(1);
        if (nw, nh) == (w, h) || nw < 64 || nh < 64 {
            break;
        }
        pix = resize_pix(pix, w, h, nw, nh)?;
        (w, h) = (nw, nh);
        log::debug!("secondary downscale to {w}x{h} to fit byte cap");
        for quality in [75u8, 70] {
            let out = encode_jpeg_with_quality(&pix, w, h, quality)?;
            last_len = out.len() as u64;
            if last_len <= max_bytes {
                return Ok(Some(out));
            }
        }
    }
    Ok(None)
}

fn write_temp(bytes: &[u8], ext: &str) -> Result<NamedTempFile, String> {
    let mut file = tempfile::Builder::new()
        .prefix(x_media::TEMP_FILE_PREFIX)
        .suffix(&format!(".{ext}"))
        .tempfile()
        .map_err(|e| format!("temp file failed: {e}"))?;
    file.as_file_mut()
        .write_all(bytes)
        .map_err(|e| format!("temp file write failed: {e}"))?;
    Ok(file)
}

fn target_dims(w: u32, h: u32) -> (u32, u32) {
    let scale = PHOTO_TARGET_DIMENSION_SUM as f64 / ((w as u64) + (h as u64)) as f64;
    let nw = ((w as f64 * scale).round() as u32).max(1);
    let nh = ((h as f64 * scale).round() as u32).max(1);
    if nw >= nh {
        (nw.min(nh.saturating_mul(PHOTO_MAX_ASPECT_RATIO)), nh)
    } else {
        (nw, nh.min(nw.saturating_mul(PHOTO_MAX_ASPECT_RATIO)))
    }
}

/// Resolves header-only [`PhotoPlan`] outcomes (`AsIs`, `SendAsDocument`,
/// `TooLarge`), writing `bytes` to a temp file only when the original file will
/// actually be uploaded. Returns `Ok(None)` when the caller should proceed with
/// pixel decoding.
fn finish_early_plan(
    plan: PhotoPlan,
    bytes: &[u8],
    ext: &str,
    format: &str,
    w: u32,
    h: u32,
) -> Result<Option<PhotoPrep>, String> {
    match plan {
        PhotoPlan::AsIs => Ok(Some(PhotoPrep::Upload(write_temp(bytes, ext)?))),
        PhotoPlan::SendAsDocument => {
            log::debug!("{format} {w}x{h} exceeds 20:1 aspect ratio; sending as document");
            Ok(Some(PhotoPrep::SendAsDocument(write_temp(bytes, ext)?)))
        }
        PhotoPlan::TooLarge => {
            log::warn!(
                "{format} {w}x{h} decode buffer exceeds memory budget ({MAX_DECODE_BYTES} bytes); falling back to smaller media"
            );
            Ok(Some(PhotoPrep::UseFallback))
        }
        PhotoPlan::Unsupported => Ok(Some(PhotoPrep::UseFallback)),
        PhotoPlan::Decode(_) => Ok(None),
    }
}

/// Downscales `pix` with Lanczos3 when `w + h` exceeds Telegram's dimension cap.
fn downscale_if_needed(
    pix: PixBuf,
    w: u32,
    h: u32,
    format: &str,
) -> Result<(PixBuf, u32, u32), String> {
    if (w as u64) + (h as u64) <= PHOTO_MAX_DIMENSION_SUM as u64 {
        return Ok((pix, w, h));
    }
    let (nw, nh) = target_dims(w, h);
    let resized = resize_pix(pix, w, h, nw, nh)?;
    log::debug!("downscaled {format} to {nw}x{nh} (Lanczos3)");
    Ok((resized, nw, nh))
}

/// Encodes `pix` as JPEG under [`MAX_UPLOAD_BYTES`] into a temp file, or
/// degrades to [`PhotoPrep::UseFallback`] if still over the cap.
fn finish_as_jpeg(pix: PixBuf, w: u32, h: u32) -> Result<PhotoPrep, String> {
    if let Some(jpeg_bytes) = encode_jpeg_under_cap(pix, w, h, MAX_UPLOAD_BYTES)? {
        return Ok(PhotoPrep::Upload(write_temp(&jpeg_bytes, "jpg")?));
    }
    log::warn!(
        "processed photo {w}x{h} still exceeds {MAX_UPLOAD_BYTES}B upload cap; falling back to smaller media"
    );
    Ok(PhotoPrep::UseFallback)
}

/// PNG decode branch (called only when [`inspect_photo`] planned `Decode`):
/// decode (16→8, palette/sub-8-bit expanded; gray/GA stay), flatten RGBA to
/// RGB, Lanczos-downscale beyond the dimension cap, encode PNG — a PNG still
/// over the upload cap afterwards becomes JPEG (quality/size ladder).
fn decode_and_process_png(bytes: &[u8]) -> Result<PhotoPrep, String> {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(bytes));
    decoder.set_transformations(png_transforms());
    let mut reader = decoder
        .read_info()
        .map_err(|e| format!("png decode: {e}"))?;
    let (out_color, out_depth) = reader.output_color_type();
    let (out_w, out_h) = (reader.info().width, reader.info().height);
    log::debug!(
        "photo {out_w}x{out_h} ({out_depth:?} {out_color:?}, {} bytes) needs processing",
        bytes.len()
    );

    let mut buf = vec![
        0u8;
        reader
            .output_buffer_size()
            .ok_or("png output buffer size")?
    ];
    let frame = reader
        .next_frame(&mut buf)
        .map_err(|e| format!("png frame: {e}"))?;
    buf.truncate(frame.buffer_size());

    let pix = match out_color {
        png::ColorType::Rgba => PixBuf::Rgb(flatten_rgba_to_rgb(&buf)),
        png::ColorType::Grayscale => PixBuf::Gray(buf),
        png::ColorType::GrayscaleAlpha => PixBuf::GrayAlpha(buf),
        png::ColorType::Rgb => PixBuf::Rgb(buf),
        png::ColorType::Indexed => {
            return Err("unexpected indexed PNG output after EXPAND".to_string());
        }
    };
    let (pix, w, h) = downscale_if_needed(pix, out_w, out_h, "photo")?;

    let mut png_bytes = Vec::new();
    encode_png(&mut png_bytes, &pix, w, h).map_err(|e| format!("png encode: {e}"))?;
    if png_bytes.len() as u64 <= MAX_UPLOAD_BYTES {
        return Ok(PhotoPrep::Upload(write_temp(&png_bytes, "png")?));
    }
    log::debug!(
        "PNG {w}x{h} still over {MAX_UPLOAD_BYTES}B upload cap ({} bytes) after processing; transcoding to JPEG",
        png_bytes.len()
    );
    finish_as_jpeg(pix, w, h)
}

/// JPEG decode branch (called only when [`inspect_photo`] planned `Decode`):
/// zune-jpeg decode → EXIF orientation → Lanczos downscale → jpeg-encoder
/// quality/downscale ladder.
fn decode_and_process_jpeg(bytes: &[u8]) -> Result<PhotoPrep, String> {
    let mut decoder = zune_jpeg::JpegDecoder::new(std::io::Cursor::new(bytes));
    decoder
        .decode_headers()
        .map_err(|e| format!("jpeg headers: {e}"))?;
    let info = decoder.info().ok_or("jpeg info unavailable")?;
    let (w, h) = (info.width as u32, info.height as u32);
    let orientation = parse_jpeg_exif_orientation(bytes);
    let pixels = decoder.decode().map_err(|e| format!("jpeg decode: {e}"))?;
    let (pixels, w, h) = apply_exif_orientation_rgb(pixels, w, h, orientation);
    let (pix, w, h) = downscale_if_needed(PixBuf::Rgb(pixels), w, h, "jpeg")?;
    finish_as_jpeg(pix, w, h)
}

/// WebP decode branch (called only when [`inspect_photo`] planned `Decode` for
/// static WebP): image-webp decode (alpha flattened over white) → Lanczos
/// downscale → JPEG encode (Telegram refuses `.webp` on `sendPhoto`).
fn decode_and_process_webp(bytes: &[u8]) -> Result<PhotoPrep, String> {
    let mut decoder = image_webp::WebPDecoder::new(std::io::Cursor::new(bytes))
        .map_err(|e| format!("webp headers: {e}"))?;
    let (w, h) = decoder.dimensions();
    let has_alpha = decoder.has_alpha();
    let buf_size = decoder
        .output_buffer_size()
        .ok_or("webp output buffer size")?;
    let mut buf = vec![0u8; buf_size];
    decoder
        .read_image(&mut buf)
        .map_err(|e| format!("webp decode: {e}"))?;
    let pix = if has_alpha {
        PixBuf::Rgb(flatten_rgba_to_rgb(&buf))
    } else {
        PixBuf::Rgb(buf)
    };
    let (pix, w, h) = downscale_if_needed(pix, w, h, "webp")?;
    finish_as_jpeg(pix, w, h)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn png_header(w: u32, h: u32, depth: u8, color: u8) -> Vec<u8> {
        let mut bytes = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR".to_vec();
        bytes.extend(w.to_be_bytes());
        bytes.extend(h.to_be_bytes());
        bytes.extend([depth, color, 0, 0, 0]);
        // A correct IHDR CRC plus an IDAT chunk header: `png::Decoder` verifies
        // the CRC and `read_info` stops at the first IDAT — all the header
        // read needs. The hand-rolled parser this fixture used to feed stopped
        // four bytes earlier and checked neither.
        bytes.extend(crc32(&bytes[12..]).to_be_bytes());
        bytes.extend(0u32.to_be_bytes()); // IDAT payload length (never read)
        bytes.extend(b"IDAT");
        bytes
    }

    /// CRC-32 as PNG chunks use it (IEEE, reflected).
    fn crc32(bytes: &[u8]) -> u32 {
        let mut crc = !0u32;
        for &b in bytes {
            crc ^= b as u32;
            for _ in 0..8 {
                crc = (crc >> 1) ^ (0xEDB8_8320 & (crc & 1).wrapping_neg());
            }
        }
        !crc
    }

    /// The budget is a *process-wide* memory bound: `PREP_SLOTS` (6) caps how
    /// many photos are prepared at once, but six max-size photos would still
    /// hold six peaks of the whole budget each.
    #[tokio::test(start_paused = true)]
    async fn huge_decodes_cannot_overlap_but_do_run_alone() {
        let budget = std::sync::Arc::new(tokio::sync::Semaphore::new(MEMORY_UNITS as usize));
        let max_photo = processing_peak_bytes(MAX_PHOTO_DOWNLOAD_BYTES, MAX_DECODE_BYTES);

        // One max-size photo fits exactly in the whole budget, so it can
        // never wait for budget that cannot exist.
        let first = tokio::time::timeout(
            Duration::from_millis(50),
            reserve(budget.clone(), max_photo),
        )
        .await
        .expect("a max-size photo must not wait");
        // A second one of the same size has to wait for the first to finish.
        assert!(
            tokio::time::timeout(
                Duration::from_millis(50),
                reserve(budget.clone(), max_photo)
            )
            .await
            .is_err(),
            "two max-size decodes overlapped"
        );
        drop(first);
        assert!(
            tokio::time::timeout(
                Duration::from_millis(50),
                reserve(budget.clone(), max_photo)
            )
            .await
            .is_ok(),
            "the budget was not released"
        );
    }

    /// A 10-image album of ordinary photos must not serialize: the conservative
    /// peak still allows several small/medium photos to run together.
    #[tokio::test(start_paused = true)]
    async fn ordinary_photos_share_the_budget() {
        let budget = std::sync::Arc::new(tokio::sync::Semaphore::new(MEMORY_UNITS as usize));
        // A 4 MiB photo that decodes to ~36 MiB (4000x3000 RGB): its peak
        // costs two 64 MiB units, so four fit in the 512 MiB process budget.
        let ordinary = processing_peak_bytes(4 * 1024 * 1024, 36 * 1024 * 1024);
        assert_eq!(memory_units(ordinary), 2);
        let mut held = Vec::new();
        for i in 0..4 {
            held.push(
                tokio::time::timeout(Duration::from_millis(50), reserve(budget.clone(), ordinary))
                    .await
                    .unwrap_or_else(|_| panic!("ordinary photo {i} waited for budget")),
            );
        }
        assert!(
            tokio::time::timeout(Duration::from_millis(50), reserve(budget, ordinary))
                .await
                .is_err(),
            "the budget should reject a fifth two-unit photo"
        );
    }

    #[test]
    fn memory_units_round_up_and_clamp() {
        assert_eq!(memory_units(1), 1);
        assert_eq!(memory_units(MEMORY_UNIT_BYTES), 1);
        assert_eq!(memory_units(MEMORY_UNIT_BYTES + 1), 2);
        // Never more than exists, or the item waits for itself forever.
        assert_eq!(memory_units(u64::MAX), MEMORY_UNITS);
        // One item's worst case (a max download plus a max decode) fits the
        // whole budget exactly: it never waits, and never exceeds the budget.
        let worst = processing_peak_bytes(MAX_PHOTO_DOWNLOAD_BYTES, MAX_DECODE_BYTES);
        assert!(worst <= MEMORY_UNIT_BYTES * MEMORY_UNITS as u64);
        assert_eq!(memory_units(worst), MEMORY_UNITS);
    }

    #[test]
    fn a_wrapping_dimension_sum_never_reads_as_within_limits() {
        // u32::MAX + 2 overflows both the 20:1 ratio and the dimension sum:
        // extreme aspect ratios route to Document without decoding pixels.
        assert!(matches!(
            plan_photo(u32::MAX, 2, 16, 3),
            PhotoPlan::SendAsDocument
        ));
        // Within 20:1 aspect ratio, massive dimensions still hit TooLarge.
        assert!(matches!(
            plan_photo(100_000, 100_000, 16, 3),
            PhotoPlan::TooLarge
        ));
    }

    #[test]
    fn extreme_aspect_ratio_routes_to_document_without_decoding() {
        assert!(!is_extreme_aspect_ratio(2000, 100)); // exact 20:1 stays photo
        assert!(is_extreme_aspect_ratio(2001, 100)); // >20:1 goes document
        assert!(is_extreme_aspect_ratio(100, 2001));
        assert!(is_extreme_aspect_ratio(0, 100));

        // 2001x100 PNG (dim sum 2101 <= 10000) still routes to SendAsDocument
        let tall = png_header(100, 2001, 8, 2);
        assert_eq!(prepare_budget_bytes(&tall), tall.len() as u64);

        let mut bytes = Vec::new();
        let mut encoder = png::Encoder::new(&mut bytes, 100, 2001);
        encoder.set_color(png::ColorType::Rgb);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().unwrap();
        writer
            .write_image_data(&vec![128u8; 100 * 2001 * 3])
            .unwrap();
        drop(writer);
        assert!(matches!(
            prepare_photo(&bytes).unwrap(),
            PhotoPrep::SendAsDocument(_)
        ));
    }

    /// What the reservation is charged is decided by the header, and it has to
    /// agree with what the pipeline does: a photo uploaded as-is costs only
    /// its buffered bytes, while a processed one costs its conservative peak.
    /// Minimal valid-header JPEG with arbitrary dimensions: encodes a 1x1 JPEG
    /// and patches the SOF0 height/width bytes so header-only inspection
    /// (`jpeg_dims`) succeeds without encoding millions of pixels.
    fn jpeg_header(w: u16, h: u16) -> Vec<u8> {
        let mut out = Vec::new();
        jpeg_encoder::Encoder::new(&mut out, 80)
            .encode(&[0u8; 3], 1, 1, jpeg_encoder::ColorType::Rgb)
            .unwrap();
        let sof0 = out
            .windows(2)
            .position(|pair| pair == [0xFF, 0xC0])
            .expect("1x1 baseline JPEG contains SOF0");
        // SOF0 layout: FF C0 <len:2> <precision:1> <height:2> <width:2>
        out[sof0 + 5..sof0 + 7].copy_from_slice(&h.to_be_bytes());
        out[sof0 + 7..sof0 + 9].copy_from_slice(&w.to_be_bytes());
        out
    }

    #[test]
    fn prepare_budget_follows_the_processing_decision() {
        // 9500x501 (sum 10001, ratio < 20:1) is over the dimension cap → processed → charged.
        let oversized = png_header(9500, 501, 8, 2); // 8-bit RGB
        assert_eq!(
            prepare_budget_bytes(&oversized),
            processing_peak_bytes(oversized.len() as u64, 9500 * 501 * 3)
        );
        // Inside the limits (dimensions, aspect ratio *and* bytes) → uploaded as-is.
        let small = png_header(100, 100, 8, 2);
        assert_eq!(prepare_budget_bytes(&small), small.len() as u64);
        // An unsupported format still keeps its already-buffered bytes alive.
        let unsupported = b"GIF89a not a photo";
        assert_eq!(prepare_budget_bytes(unsupported), unsupported.len() as u64);

        // JPEG: 9500x501 is over the cap, so its RGB decode buffer is charged.
        let bytes = jpeg_header(9500, 501);
        assert_eq!(
            prepare_budget_bytes(&bytes),
            processing_peak_bytes(bytes.len() as u64, 9500 * 501 * 3)
        );
    }

    #[test]
    fn parses_png_header() {
        let bytes = png_header(8979, 5316, 16, 6); // 16-bit RGBA
        let (w, h, depth, color) = parse_png_header(&bytes).unwrap();
        assert_eq!((w, h), (8979, 5316));
        assert_eq!(depth, png::BitDepth::Sixteen);
        assert_eq!(color, png::ColorType::Rgba);

        let (_, _, depth, color) = parse_png_header(&png_header(10, 10, 8, 0)).unwrap();
        assert_eq!(depth, png::BitDepth::Eight);
        assert_eq!(color, png::ColorType::Grayscale);

        assert!(parse_png_header(b"not a png").is_none());
    }

    #[test]
    fn flatten_rgba_to_rgb_composites_over_white() {
        // opaque red stays red
        assert_eq!(flatten_rgba_to_rgb(&[255, 0, 0, 255]), vec![255, 0, 0]);
        // fully transparent → white
        assert_eq!(flatten_rgba_to_rgb(&[0, 0, 0, 0]), vec![255, 255, 255]);
        // half alpha red → (255+255)/2 = 255, (0*128 + 255*127)/255 = 127
        let out = flatten_rgba_to_rgb(&[255, 0, 0, 128]);
        assert_eq!(out[0], 255);
        assert_eq!(out[1], 127);
        assert_eq!(out[2], 127);
    }

    #[test]
    fn target_dims_stay_under_the_cap() {
        for (w, h) in [(12000u32, 7000u32), (10000, 10000), (8979, 5316)] {
            let (nw, nh) = target_dims(w, h);
            assert!(nw + nh <= PHOTO_MAX_DIMENSION_SUM, "{w}x{h} -> {nw}x{nh}");
            assert!(nw >= 1 && nh >= 1);
        }
        // already within limits: no change expected from the caller, but the
        // helper must not produce zero dimensions.
        let (nw, nh) = target_dims(500, 400);
        assert!(nw >= 1 && nh >= 1);
    }

    #[test]
    fn resize_pix_changes_dimensions() {
        // 300x200 RGB → 100x66
        let buf: Vec<u8> = (0..300 * 200 * 3).map(|i| (i % 251) as u8).collect();
        let resized = resize_pix(PixBuf::Rgb(buf), 300, 200, 100, 66).unwrap();
        match resized {
            PixBuf::Rgb(v) => assert_eq!(v.len(), 100 * 66 * 3),
            other => panic!("expected rgb, got {other:?}"),
        }
    }

    #[test]
    fn png_encode_roundtrip_keeps_gray() {
        let gray = vec![128u8; 4 * 4];
        let mut out = Vec::new();
        encode_png(&mut out, &PixBuf::Gray(gray), 4, 4).unwrap();
        assert!(!out.is_empty());
        let (_, _, depth, color) = parse_png_header(&out).unwrap();
        assert_eq!(depth, png::BitDepth::Eight);
        assert_eq!(color, png::ColorType::Grayscale);
    }

    #[test]
    fn jpeg_encode_produces_bytes() {
        let rgb = vec![128u8; 8 * 8 * 3];
        let out = encode_jpeg(&PixBuf::Rgb(rgb), 8, 8).unwrap();
        assert!(out.len() > 100);
        assert!(out.starts_with(&[0xFF, 0xD8]));
    }

    /// Writes a small dimension-oversized PNG (9500x501 → sum 10001, ratio < 20:1)
    /// to a temp file and runs the full pipeline.
    fn run_pipeline(w: u32, h: u32, color: png::ColorType, fill: u8) -> Result<PhotoPrep, String> {
        let (channels, data): (usize, Vec<u8>) = match color {
            png::ColorType::Grayscale => (1, vec![fill; (w * h) as usize]),
            png::ColorType::Rgb => (3, vec![fill; (w * h * 3) as usize]),
            _ => unreachable!(),
        };
        let mut bytes = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut bytes, w, h);
            encoder.set_color(color);
            encoder.set_depth(png::BitDepth::Eight);
            let mut writer = encoder.write_header().unwrap();
            writer.write_image_data(&data).unwrap();
        }
        assert_eq!(data.len(), channels * (w * h) as usize);
        prepare_photo(&bytes)
    }

    #[test]
    fn pipeline_downscales_oversized_png_keeping_format() {
        let prep = run_pipeline(9500, 501, png::ColorType::Rgb, 128).unwrap();
        match prep {
            PhotoPrep::Upload(file) => {
                let out = std::fs::read(file.path()).unwrap();
                let (w, h, depth, color) = parse_png_header(&out).unwrap();
                assert!(w + h <= PHOTO_MAX_DIMENSION_SUM, "{w}x{h}");
                assert_eq!(depth, png::BitDepth::Eight);
                assert_eq!(color, png::ColorType::Rgb);
            }
            PhotoPrep::SendAsDocument(_) | PhotoPrep::UseFallback => {
                panic!("over-dimension PNG should have been resized")
            }
        }
    }

    #[test]
    fn pipeline_keeps_gray_png_gray() {
        let prep = run_pipeline(9500, 501, png::ColorType::Grayscale, 200).unwrap();
        match prep {
            PhotoPrep::Upload(file) => {
                let out = std::fs::read(file.path()).unwrap();
                let (_, _, _, color) = parse_png_header(&out).unwrap();
                assert_eq!(color, png::ColorType::Grayscale, "gray must not upconvert");
            }
            PhotoPrep::SendAsDocument(_) | PhotoPrep::UseFallback => {
                panic!("over-dimension gray PNG should have been resized")
            }
        }
    }

    fn encode_solid_rgb_jpeg(w: u16, h: u16, fill: u8) -> Vec<u8> {
        let rgb = vec![fill; (w as usize) * (h as usize) * 3];
        let mut out = Vec::new();
        jpeg_encoder::Encoder::new(&mut out, 90)
            .encode(&rgb, w, h, jpeg_encoder::ColorType::Rgb)
            .unwrap();
        out
    }

    fn encode_solid_rgb_webp(w: u32, h: u32, fill: u8) -> Vec<u8> {
        let mut out = Vec::new();
        image_webp::WebPEncoder::new(&mut out)
            .encode(
                &vec![fill; (w * h * 3) as usize],
                w,
                h,
                image_webp::ColorType::Rgb8,
            )
            .unwrap();
        out
    }

    #[test]
    fn pipeline_resizes_oversized_jpeg() {
        // Build a small over-dimension JPEG with jpeg-encoder: 9500x501 sums to
        // one over the cap while staying under 20:1.
        let (w, h) = (9500u16, 501u16);
        let bytes = encode_solid_rgb_jpeg(w, h, 90);
        match prepare_photo(&bytes).unwrap() {
            PhotoPrep::Upload(file) => {
                let out = std::fs::read(file.path()).unwrap();
                assert!(out.starts_with(&[0xFF, 0xD8]), "output must stay jpeg");
                let (nw, nh) = jpeg_dims(&out).unwrap();
                assert!(
                    nw + nh <= PHOTO_MAX_DIMENSION_SUM,
                    "still over the cap: {nw}x{nh}"
                );
                assert_ne!((nw, nh), (w as u32, h as u32), "output was not resized");
            }
            PhotoPrep::SendAsDocument(_) | PhotoPrep::UseFallback => {
                panic!("over-dimension JPEG should have been resized")
            }
        }
    }

    #[test]
    #[ignore = "heavy: generates a >10 MiB PNG (run explicitly)"]
    fn heavy_pipeline_transcodes_oversized_png_to_jpeg() {
        // 6000x4000 (sum 10000 — under the dimension cap) smooth gradient with
        // small per-pixel noise: PNG-incompressible (delta filters defeated)
        // but JPEG-friendly (DCT smooths the small noise). Verified with
        // ffmpeg: 8000x6000 amp-5 variant is a 59 MB PNG / 3.3 MB JPEG.
        let (w, h) = (6000u32, 4000u32);
        let mut rng = 0x1234_5678_9abc_def0u64;
        let mut data = Vec::with_capacity((w * h * 3) as usize);
        for y in 0..h {
            for x in 0..w {
                let base = (x + y) * 255 / (w + h);
                rng = rng
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                let n = ((rng >> 33) % 11) as i32 - 5; // noise in [-5, 5]
                let v = (base as i32 + n).clamp(0, 255) as u8;
                data.extend_from_slice(&[v, v, v]);
            }
        }
        let mut bytes = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut bytes, w, h);
            encoder.set_color(png::ColorType::Rgb);
            encoder.set_depth(png::BitDepth::Eight);
            let mut writer = encoder.write_header().unwrap();
            writer.write_image_data(&data).unwrap();
        }
        assert!(
            bytes.len() as u64 > MAX_UPLOAD_BYTES,
            "test needs a >10MiB PNG, got {}",
            bytes.len()
        );

        match prepare_photo(&bytes).unwrap() {
            PhotoPrep::Upload(file) => {
                let out = std::fs::read(file.path()).unwrap();
                assert!(out.starts_with(&[0xFF, 0xD8]), "must transcode to JPEG");
                assert!(out.len() as u64 <= MAX_UPLOAD_BYTES);
            }
            PhotoPrep::SendAsDocument(_) | PhotoPrep::UseFallback => {
                panic!("PNG over the byte cap must transcode to JPEG")
            }
        }
    }

    #[test]
    fn pipeline_handles_indexed_png_with_trns_transparency() {
        let (w, h) = (9500u32, 501u32);
        let mut bytes = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut bytes, w, h);
            encoder.set_color(png::ColorType::Indexed);
            encoder.set_depth(png::BitDepth::Eight);
            // Palette: entry 0 = red, entry 1 = green.
            encoder.set_palette(vec![255, 0, 0, 0, 255, 0]);
            // tRNS: entry 0 = fully transparent (alpha 0), entry 1 = opaque (alpha 255).
            encoder.set_trns(vec![0, 255]);
            let mut writer = encoder.write_header().unwrap();
            let indices: Vec<u8> = (0..(w * h) as usize).map(|i| (i % 2) as u8).collect();
            writer.write_image_data(&indices).unwrap();
        }
        assert_eq!(
            prepare_budget_bytes(&bytes),
            processing_peak_bytes(bytes.len() as u64, (w as u64) * (h as u64) * 4),
            "Indexed+tRNS expands to 4-channel RGBA and must reserve 4 channels"
        );

        match prepare_photo(&bytes).unwrap() {
            PhotoPrep::Upload(out_file) => {
                let out = std::fs::read(out_file.path()).unwrap();
                let (nw, nh, depth, color) = parse_png_header(&out).unwrap();
                assert!(nw + nh <= PHOTO_MAX_DIMENSION_SUM, "{nw}x{nh}");
                assert_eq!(depth, png::BitDepth::Eight);
                assert_eq!(color, png::ColorType::Rgb);
            }
            PhotoPrep::SendAsDocument(_) | PhotoPrep::UseFallback => {
                panic!("Indexed+tRNS PNG should have been processed")
            }
        }
    }

    #[test]
    fn pipeline_handles_sub_8bit_grayscale_png() {
        let (w, h) = (9500u32, 501u32);
        let mut bytes = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut bytes, w, h);
            encoder.set_color(png::ColorType::Grayscale);
            encoder.set_depth(png::BitDepth::One);
            let mut writer = encoder.write_header().unwrap();
            let row_bytes = (w as usize).div_ceil(8);
            let data = vec![0xAAu8; row_bytes * h as usize];
            writer.write_image_data(&data).unwrap();
        }
        match prepare_photo(&bytes).unwrap() {
            PhotoPrep::Upload(out_file) => {
                let out = std::fs::read(out_file.path()).unwrap();
                let (nw, nh, depth, color) = parse_png_header(&out).unwrap();
                assert!(nw + nh <= PHOTO_MAX_DIMENSION_SUM, "{nw}x{nh}");
                assert_eq!(depth, png::BitDepth::Eight);
                assert_eq!(color, png::ColorType::Grayscale);
            }
            PhotoPrep::SendAsDocument(_) | PhotoPrep::UseFallback => {
                panic!("1-bit grayscale PNG should have been processed")
            }
        }
    }

    #[test]
    fn prepare_photo_rotates_exif_oriented_jpeg() {
        // End-to-end: 9500x501 JPEG (>10000 dim sum, <20:1 aspect ratio) with
        // Orientation=6 swaps stored orientation from landscape to portrait.
        let jpeg = encode_solid_rgb_jpeg(9500, 501, 100);
        let rotated_jpeg =
            exif::tests::inject_app1_into_jpeg(&jpeg, &exif::tests::build_exif_app1(true, 6));
        match prepare_photo(&rotated_jpeg).unwrap() {
            PhotoPrep::Upload(out_file) => {
                let out = std::fs::read(out_file.path()).unwrap();
                let (out_w, out_h) = jpeg_dims(&out).unwrap();
                // After 90 deg rotation, height > width (approx 501:9500 scaled to sum<=9900).
                assert!(
                    out_h > out_w,
                    "expected portrait after rot6, got {out_w}x{out_h}"
                );
                assert!(out_w + out_h <= PHOTO_MAX_DIMENSION_SUM);
            }
            other => panic!("expected Upload, got {other:?}"),
        }
    }

    #[test]
    fn webp_decodes_transcodes_resizes_and_routes_extreme_ratios() {
        // 1. Static RGBA WebP (transparent) transcodes to JPEG with white composite
        let (w, h) = (32u32, 24u32);
        let mut rgba = Vec::with_capacity((w * h * 4) as usize);
        for _ in 0..(w * h) {
            rgba.extend_from_slice(&[200, 40, 20, 128]);
        }
        let mut webp_bytes = Vec::new();
        image_webp::WebPEncoder::new(&mut webp_bytes)
            .encode(&rgba, w, h, image_webp::ColorType::Rgba8)
            .unwrap();
        assert_eq!(
            prepare_budget_bytes(&webp_bytes),
            processing_peak_bytes(webp_bytes.len() as u64, (w * h * 4) as u64)
        );
        match prepare_photo(&webp_bytes).unwrap() {
            PhotoPrep::Upload(out_file) => {
                let out = std::fs::read(out_file.path()).unwrap();
                assert!(
                    out.starts_with(&[0xFF, 0xD8]),
                    "static WebP must transcode to JPEG"
                );
                let mut dec = zune_jpeg::JpegDecoder::new(std::io::Cursor::new(out.as_slice()));
                let rgb = dec.decode().unwrap();
                // [200, 40, 20, alpha=128] composited over white [255, 255, 255]:
                // R≈227, G≈147, B≈137 (allow small JPEG quantization drift).
                let center = ((h / 2) * w + (w / 2)) as usize * 3;
                let (r, g, b) = (rgb[center], rgb[center + 1], rgb[center + 2]);
                assert!(
                    r.abs_diff(227) <= 5 && g.abs_diff(147) <= 5 && b.abs_diff(137) <= 5,
                    "expected white-composited RGB near (227, 147, 137), got ({r}, {g}, {b})"
                );
            }
            other => panic!("expected JPEG Upload for static WebP, got {other:?}"),
        }

        // 2. Oversized WebP (9500x501) downscales and transcodes to JPEG
        let big_webp = encode_solid_rgb_webp(9500, 501, 90);
        match prepare_photo(&big_webp).unwrap() {
            PhotoPrep::Upload(out_file) => {
                let out = std::fs::read(out_file.path()).unwrap();
                let (out_w, out_h) = jpeg_dims(&out).unwrap();
                assert!(out_w + out_h <= PHOTO_MAX_DIMENSION_SUM);
            }
            other => panic!("expected resized JPEG Upload for big WebP, got {other:?}"),
        }

        // 3. Extreme >20:1 WebP routes directly to SendAsDocument
        let tall_webp = encode_solid_rgb_webp(100, 2100, 90);
        assert_eq!(prepare_budget_bytes(&tall_webp), tall_webp.len() as u64);
        assert!(matches!(
            prepare_photo(&tall_webp).unwrap(),
            PhotoPrep::SendAsDocument(_)
        ));

        // 4. Animated WebP (VP8X animation flag + ANIM + ANMF frame) degrades to UseFallback.
        let frame_webp = encode_solid_rgb_webp(2, 2, 128);
        let frame_chunk = &frame_webp[12..]; // VP8L/VP8 chunk after RIFF<len>WEBP
        let mut anmf_payload = Vec::with_capacity(16 + frame_chunk.len());
        anmf_payload.extend_from_slice(&[
            0, 0, 0, // frame x
            0, 0, 0, // frame y
            1, 0, 0, // width - 1 = 1 (2px)
            1, 0, 0, // height - 1 = 1 (2px)
            100, 0, 0, // duration = 100ms
            0, // flags
        ]);
        anmf_payload.extend_from_slice(frame_chunk);
        let mut body = Vec::new();
        body.extend_from_slice(b"WEBP");
        // VP8X chunk (10 bytes): bit 1 (0x02) = animation.
        body.extend_from_slice(b"VP8X");
        body.extend_from_slice(&10u32.to_le_bytes());
        body.extend_from_slice(&[0x02, 0, 0, 0, 1, 0, 0, 1, 0, 0]);
        // ANIM chunk (6 bytes): bg color + loop count.
        body.extend_from_slice(b"ANIM");
        body.extend_from_slice(&6u32.to_le_bytes());
        body.extend_from_slice(&[0u8; 6]);
        // ANMF chunk.
        body.extend_from_slice(b"ANMF");
        body.extend_from_slice(&(anmf_payload.len() as u32).to_le_bytes());
        body.extend_from_slice(&anmf_payload);
        if body.len() % 2 == 1 {
            body.push(0);
        }
        let mut animated_webp = Vec::with_capacity(8 + body.len());
        animated_webp.extend_from_slice(b"RIFF");
        animated_webp.extend_from_slice(&(body.len() as u32).to_le_bytes());
        animated_webp.extend_from_slice(&body);

        let inspected = inspect_photo(&animated_webp).unwrap();
        assert_eq!(inspected.kind, InspectedKind::AnimatedWebP);
        assert!(matches!(
            prepare_photo(&animated_webp).unwrap(),
            PhotoPrep::UseFallback
        ));
    }

    #[test]
    fn jpeg_quality_ladder_and_downscale_fit_under_tight_cap() {
        let (w, h) = (512u32, 512u32);
        let mut rng = 0x5555_6666_7777_8888u64;
        let mut rgb = Vec::with_capacity((w * h * 3) as usize);
        for _ in 0..(w * h * 3) {
            rng = rng
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            rgb.push((rng >> 56) as u8);
        }
        let pix = PixBuf::Rgb(rgb);
        let q90_len = encode_jpeg(&pix, w, h).unwrap().len() as u64;
        // Tight cap well below Q90 forces stepped quality + secondary downscale.
        let tight_cap = q90_len / 4;
        let fitted = encode_jpeg_under_cap(pix, w, h, tight_cap)
            .unwrap()
            .expect("quality/downscale ladder must fit image under tight cap");
        assert!(fitted.len() as u64 <= tight_cap);
        assert!(fitted.starts_with(&[0xFF, 0xD8]));
    }

    #[tokio::test]
    async fn upgrade_reservation_merges_without_gap_and_avoids_deadlock() {
        // Fast path: enough free permits -> merges in place without dropping.
        let budget = std::sync::Arc::new(tokio::sync::Semaphore::new(4));
        let held = reserve(std::sync::Arc::clone(&budget), MEMORY_UNIT_BYTES).await;
        assert_eq!(budget.available_permits(), 3);
        let upgraded =
            upgrade_reservation(std::sync::Arc::clone(&budget), held, 3 * MEMORY_UNIT_BYTES).await;
        assert_eq!(upgraded.num_permits(), 3);
        assert_eq!(budget.available_permits(), 1);
        drop(upgraded);
        assert_eq!(budget.available_permits(), 4);

        // Contended path: 3 tasks all hold 1 of 4 units simultaneously and all
        // want 3 units. Naive hold-and-wait would deadlock; dropping on
        // contention lets all 3 complete.
        let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(3));
        let mut handles = Vec::new();
        for _ in 0..3 {
            let budget = std::sync::Arc::clone(&budget);
            let barrier = std::sync::Arc::clone(&barrier);
            handles.push(tokio::spawn(async move {
                let held = reserve(std::sync::Arc::clone(&budget), MEMORY_UNIT_BYTES).await;
                barrier.wait().await;
                let upgraded = upgrade_reservation(budget, held, 3 * MEMORY_UNIT_BYTES).await;
                assert_eq!(upgraded.num_permits(), 3);
            }));
        }
        tokio::time::timeout(Duration::from_secs(2), async {
            for h in handles {
                h.await.unwrap();
            }
        })
        .await
        .expect("concurrent reservation upgrades must not deadlock");
        assert_eq!(budget.available_permits(), 4);
    }

    #[test]
    fn photo_pipeline_passthrough_fallback_and_corrupted_inputs() {
        // 1. Small JPEG and PNG pass through untouched (PhotoPlan::AsIs).
        let small_jpg = encode_solid_rgb_jpeg(64, 48, 120);
        match prepare_photo(&small_jpg).unwrap() {
            PhotoPrep::Upload(file) => assert_eq!(std::fs::read(file.path()).unwrap(), small_jpg),
            other => panic!("expected AsIs Upload for small JPEG, got {other:?}"),
        }
        let mut small_png = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut small_png, 32, 32);
            enc.set_color(png::ColorType::Rgb);
            enc.set_depth(png::BitDepth::Eight);
            enc.write_header()
                .unwrap()
                .write_image_data(&vec![80u8; 32 * 32 * 3])
                .unwrap();
        }
        match prepare_photo(&small_png).unwrap() {
            PhotoPrep::Upload(file) => assert_eq!(std::fs::read(file.path()).unwrap(), small_png),
            other => panic!("expected AsIs Upload for small PNG, got {other:?}"),
        }

        // 2. Unsupported format (GIF) and TooLarge PNG degrade to UseFallback.
        assert!(matches!(
            prepare_photo(b"GIF89a not a photo").unwrap(),
            PhotoPrep::UseFallback
        ));
        let giant_png = png_header(100_000, 100_000, 8, 2);
        assert!(matches!(
            prepare_photo(&giant_png).unwrap(),
            PhotoPrep::UseFallback
        ));

        // 3. Impossible JPEG byte cap returns Ok(None).
        let pix = PixBuf::Rgb(vec![100u8; 64 * 64 * 3]);
        assert!(encode_jpeg_under_cap(pix, 64, 64, 10).unwrap().is_none());

        // 4. Corrupted oversized PNG/JPEG fail cleanly with Err instead of panicking.
        let broken_png = png_header(9500, 501, 8, 2);
        assert!(prepare_photo(&broken_png).is_err());
        let mut broken_jpg = jpeg_header(9500, 501);
        let sos = broken_jpg
            .windows(2)
            .position(|pair| pair == [0xFF, 0xDA])
            .expect("jpeg contains SOS");
        broken_jpg.truncate(sos + 2);
        broken_jpg.extend_from_slice(&[0xFF, 0x00]); // malformed SOS length
        assert!(prepare_photo(&broken_jpg).is_err());
    }

    #[test]
    fn pipeline_handles_16bit_rgba_and_grayscale_alpha_pngs() {
        let (w, h) = (9500u32, 501u32);

        // 1. 16-bit RGB PNG downscales to 8-bit RGB PNG.
        let mut png16 = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut png16, w, h);
            enc.set_color(png::ColorType::Rgb);
            enc.set_depth(png::BitDepth::Sixteen);
            enc.write_header()
                .unwrap()
                .write_image_data(&vec![0x80u8; (w * h * 6) as usize])
                .unwrap();
        }
        match prepare_photo(&png16).unwrap() {
            PhotoPrep::Upload(file) => {
                let out = std::fs::read(file.path()).unwrap();
                let (nw, nh, depth, color) = parse_png_header(&out).unwrap();
                assert!(nw + nh <= PHOTO_MAX_DIMENSION_SUM);
                assert_eq!(depth, png::BitDepth::Eight);
                assert_eq!(color, png::ColorType::Rgb);
            }
            other => panic!("expected Upload for 16-bit PNG, got {other:?}"),
        }

        // 2. 8-bit RGBA PNG flattens transparency over white and outputs RGB PNG.
        let mut rgba_png = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut rgba_png, w, h);
            enc.set_color(png::ColorType::Rgba);
            enc.set_depth(png::BitDepth::Eight);
            enc.write_header()
                .unwrap()
                .write_image_data(&vec![128u8; (w * h * 4) as usize])
                .unwrap();
        }
        match prepare_photo(&rgba_png).unwrap() {
            PhotoPrep::Upload(file) => {
                let out = std::fs::read(file.path()).unwrap();
                let (nw, nh, _, color) = parse_png_header(&out).unwrap();
                assert!(nw + nh <= PHOTO_MAX_DIMENSION_SUM);
                assert_eq!(color, png::ColorType::Rgb);
            }
            other => panic!("expected Upload for RGBA PNG, got {other:?}"),
        }

        // 3. GrayscaleAlpha PNG resizes cleanly while preserving grayscale+alpha.
        let mut ga_png = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut ga_png, w, h);
            enc.set_color(png::ColorType::GrayscaleAlpha);
            enc.set_depth(png::BitDepth::Eight);
            enc.write_header()
                .unwrap()
                .write_image_data(&vec![100u8; (w * h * 2) as usize])
                .unwrap();
        }
        match prepare_photo(&ga_png).unwrap() {
            PhotoPrep::Upload(file) => {
                let out = std::fs::read(file.path()).unwrap();
                let (nw, nh, _, color) = parse_png_header(&out).unwrap();
                assert!(nw + nh <= PHOTO_MAX_DIMENSION_SUM);
                assert_eq!(color, png::ColorType::GrayscaleAlpha);
            }
            other => panic!("expected Upload for GrayscaleAlpha PNG, got {other:?}"),
        }
    }

    #[test]
    fn target_dims_clamps_exact_20_to_1_rounding_within_telegram_limit() {
        for (w, h) in [(10_000, 500), (500, 10_000), (12_000, 600), (600, 12_000)] {
            let (nw, nh) = target_dims(w, h);
            assert!(nw + nh <= PHOTO_MAX_DIMENSION_SUM, "{w}x{h} -> {nw}x{nh}");
            assert!(
                !is_extreme_aspect_ratio(nw, nh),
                "{w}x{h} -> {nw}x{nh} exceeds 20:1 aspect ratio"
            );
        }
    }
}
