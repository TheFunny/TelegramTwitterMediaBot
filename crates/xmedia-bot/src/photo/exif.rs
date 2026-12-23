//! Pure-Rust JPEG APP1/TIFF IFD0 EXIF orientation reader and RGB rotator.

/// Reads the TIFF EXIF orientation tag (`0x0112`, values 1..=8) from a JPEG's
/// APP1 segment without allocating or pulling in a full EXIF crate. Returns `1`
/// (normal) if missing or malformed.
pub(super) fn parse_jpeg_exif_orientation(bytes: &[u8]) -> u16 {
    if bytes.len() < 4 || bytes[0] != 0xFF || bytes[1] != 0xD8 {
        return 1;
    }
    let mut pos = 2usize;
    while pos < bytes.len() {
        while pos < bytes.len() && bytes[pos] == 0xFF {
            pos += 1;
        }
        let Some(&marker) = bytes.get(pos) else {
            break;
        };
        pos += 1;
        // SOS (0xDA) / EOI (0xD9) end the header metadata area.
        if matches!(marker, 0xDA | 0xD9) {
            break;
        }
        // Standalone markers without length field (padding/RST/SOI).
        if matches!(marker, 0x00 | 0x01 | 0xD0..=0xD8) {
            continue;
        }
        let Some(len_bytes) = bytes.get(pos..pos + 2) else {
            break;
        };
        let seg_len = u16::from_be_bytes([len_bytes[0], len_bytes[1]]) as usize;
        if seg_len < 2 || pos + seg_len > bytes.len() {
            break;
        }
        let payload = &bytes[pos + 2..pos + seg_len];
        if marker == 0xE1
            && let Some(tiff) = payload.strip_prefix(b"Exif\0\0")
            && let Some(orientation) = parse_tiff_orientation(tiff)
        {
            return orientation;
        }
        pos += seg_len;
    }
    1
}

fn parse_tiff_orientation(tiff: &[u8]) -> Option<u16> {
    if tiff.len() < 8 {
        return None;
    }
    let little_endian = match &tiff[0..2] {
        b"II" => true,
        b"MM" => false,
        _ => return None,
    };
    let read_u16 = |off: usize| -> Option<u16> {
        let s = tiff.get(off..off + 2)?;
        Some(if little_endian {
            u16::from_le_bytes([s[0], s[1]])
        } else {
            u16::from_be_bytes([s[0], s[1]])
        })
    };
    let read_u32 = |off: usize| -> Option<u32> {
        let s = tiff.get(off..off + 4)?;
        Some(if little_endian {
            u32::from_le_bytes([s[0], s[1], s[2], s[3]])
        } else {
            u32::from_be_bytes([s[0], s[1], s[2], s[3]])
        })
    };
    if read_u16(2)? != 42 {
        return None;
    }
    let ifd_offset = usize::try_from(read_u32(4)?).ok()?;
    let count = usize::from(read_u16(ifd_offset)?);
    let entries_start = ifd_offset.checked_add(2)?;
    for i in 0..count {
        let entry = entries_start.checked_add(i.checked_mul(12)?)?;
        let tag = read_u16(entry)?;
        if tag != 0x0112 {
            continue;
        }
        let field_type = read_u16(entry + 2)?;
        let field_count = read_u32(entry + 4)?;
        if field_type == 3 && field_count == 1 {
            let value = read_u16(entry + 8)?;
            if (1..=8).contains(&value) {
                return Some(value);
            }
        }
        return None;
    }
    None
}

/// Tile edge length for cache-friendly transposed EXIF rotations (5..=8):
/// a 32×32 RGB tile (~3 KiB) fits comfortably inside L1 data cache.
const TRANSPOSE_TILE: usize = 32;

/// Cache-friendly 32×32 tiled transpose for EXIF orientations 5..=8,
/// parameterized by the destination `(dx, dy)` coordinate mapping.
#[inline(always)]
fn transpose_tiled(
    pixels: &[u8],
    out: &mut [u8],
    uw: usize,
    uh: usize,
    map: impl Fn(usize, usize) -> (usize, usize),
) {
    for by in (0..uh).step_by(TRANSPOSE_TILE) {
        let y_end = (by + TRANSPOSE_TILE).min(uh);
        for bx in (0..uw).step_by(TRANSPOSE_TILE) {
            let x_end = (bx + TRANSPOSE_TILE).min(uw);
            for y in by..y_end {
                let src_row = y * uw;
                for x in bx..x_end {
                    let (dx, dy) = map(x, y);
                    let src = (src_row + x) * 3;
                    let dst = (dy * uh + dx) * 3;
                    out[dst..dst + 3].copy_from_slice(&pixels[src..src + 3]);
                }
            }
        }
    }
}

/// Applies the EXIF orientation (`2..=8`) to a tightly packed 3-byte RGB buffer
/// and returns the reoriented `(pixels, width, height)`.
pub(super) fn apply_exif_orientation_rgb(
    pixels: Vec<u8>,
    w: u32,
    h: u32,
    orientation: u16,
) -> (Vec<u8>, u32, u32) {
    if !(2..=8).contains(&orientation) || w == 0 || h == 0 {
        return (pixels, w, h);
    }
    let (uw, uh) = (w as usize, h as usize);
    let row_bytes = uw.saturating_mul(3);
    if pixels.len() != row_bytes.saturating_mul(uh) {
        return (pixels, w, h);
    }
    let (nw, nh) = if orientation >= 5 { (h, w) } else { (w, h) };
    let mut out = vec![0u8; pixels.len()];
    match orientation {
        // Horizontal flip: reverse pixels within each row.
        2 => {
            for (src_row, dst_row) in pixels
                .chunks_exact(row_bytes)
                .zip(out.chunks_exact_mut(row_bytes))
            {
                let src_px = src_row.as_chunks::<3>().0;
                let dst_px = dst_row.as_chunks_mut::<3>().0;
                for (dst, src) in dst_px.iter_mut().zip(src_px.iter().rev()) {
                    *dst = *src;
                }
            }
        }
        // 180° rotation: reverse both row order and pixel order within each row.
        3 => {
            for (src_row, dst_row) in pixels
                .chunks_exact(row_bytes)
                .zip(out.chunks_exact_mut(row_bytes).rev())
            {
                let src_px = src_row.as_chunks::<3>().0;
                let dst_px = dst_row.as_chunks_mut::<3>().0;
                for (dst, src) in dst_px.iter_mut().zip(src_px.iter().rev()) {
                    *dst = *src;
                }
            }
        }
        // Vertical flip: copy whole rows in reverse order.
        4 => {
            for (src_row, dst_row) in pixels
                .chunks_exact(row_bytes)
                .zip(out.chunks_exact_mut(row_bytes).rev())
            {
                dst_row.copy_from_slice(src_row);
            }
        }
        // Transpose: (x, y) -> (y, x).
        5 => transpose_tiled(&pixels, &mut out, uw, uh, |x, y| (y, x)),
        // Rotate 90° CW: (x, y) -> (uh - 1 - y, x).
        6 => transpose_tiled(&pixels, &mut out, uw, uh, |x, y| (uh - 1 - y, x)),
        // Transverse: (x, y) -> (uh - 1 - y, uw - 1 - x).
        7 => transpose_tiled(&pixels, &mut out, uw, uh, |x, y| (uh - 1 - y, uw - 1 - x)),
        // Rotate 270° CW: (x, y) -> (y, uw - 1 - x).
        8 => transpose_tiled(&pixels, &mut out, uw, uh, |x, y| (y, uw - 1 - x)),
        _ => unreachable!(),
    }
    (out, nw, nh)
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    pub(in super::super) fn build_exif_app1(little_endian: bool, orientation: u16) -> Vec<u8> {
        let mut tiff = Vec::new();
        if little_endian {
            tiff.extend_from_slice(b"II");
            tiff.extend_from_slice(&42u16.to_le_bytes());
            tiff.extend_from_slice(&8u32.to_le_bytes()); // IFD0 offset
            tiff.extend_from_slice(&1u16.to_le_bytes()); // 1 entry
            tiff.extend_from_slice(&0x0112u16.to_le_bytes()); // Orientation tag
            tiff.extend_from_slice(&3u16.to_le_bytes()); // SHORT
            tiff.extend_from_slice(&1u32.to_le_bytes()); // count
            tiff.extend_from_slice(&orientation.to_le_bytes());
            tiff.extend_from_slice(&0u16.to_le_bytes());
        } else {
            tiff.extend_from_slice(b"MM");
            tiff.extend_from_slice(&42u16.to_be_bytes());
            tiff.extend_from_slice(&8u32.to_be_bytes());
            tiff.extend_from_slice(&1u16.to_be_bytes());
            tiff.extend_from_slice(&0x0112u16.to_be_bytes());
            tiff.extend_from_slice(&3u16.to_be_bytes());
            tiff.extend_from_slice(&1u32.to_be_bytes());
            tiff.extend_from_slice(&orientation.to_be_bytes());
            tiff.extend_from_slice(&0u16.to_be_bytes());
        }
        let mut app1 = Vec::new();
        app1.extend_from_slice(&[0xFF, 0xE1]);
        let seg_len = (2 + 6 + tiff.len()) as u16;
        app1.extend_from_slice(&seg_len.to_be_bytes());
        app1.extend_from_slice(b"Exif\0\0");
        app1.extend_from_slice(&tiff);
        app1
    }

    pub(in super::super) fn inject_app1_into_jpeg(jpeg: &[u8], app1: &[u8]) -> Vec<u8> {
        assert!(jpeg.starts_with(&[0xFF, 0xD8]));
        let mut out = Vec::with_capacity(jpeg.len() + app1.len());
        out.extend_from_slice(&jpeg[..2]);
        out.extend_from_slice(app1);
        out.extend_from_slice(&jpeg[2..]);
        out
    }

    #[test]
    fn parses_jpeg_exif_orientation_le_be_and_malformed() {
        let rgb = vec![128u8; 8 * 8 * 3];
        let mut jpeg = Vec::new();
        jpeg_encoder::Encoder::new(&mut jpeg, 90)
            .encode(&rgb, 8, 8, jpeg_encoder::ColorType::Rgb)
            .unwrap();
        assert_eq!(parse_jpeg_exif_orientation(&jpeg), 1);

        let le6 = inject_app1_into_jpeg(&jpeg, &build_exif_app1(true, 6));
        assert_eq!(parse_jpeg_exif_orientation(&le6), 6);

        let be8 = inject_app1_into_jpeg(&jpeg, &build_exif_app1(false, 8));
        assert_eq!(parse_jpeg_exif_orientation(&be8), 8);

        assert_eq!(parse_jpeg_exif_orientation(b"\xFF\xD8\xFF\xE1\x00\x04"), 1);
        assert_eq!(parse_jpeg_exif_orientation(b"not a jpeg"), 1);

        // Multi-segment header: APP0 + XMP APP1 + 0xFF fill bytes before Exif APP1.
        let mut multi = vec![0xFF, 0xD8];
        multi.extend_from_slice(&[0xFF, 0xE0, 0x00, 0x06, b'J', b'F', b'I', b'F']);
        multi.extend_from_slice(&[0xFF, 0xE1, 0x00, 0x06, b'X', b'M', b'P', 0]);
        multi.extend_from_slice(&[0xFF, 0xFF]); // fill bytes before marker
        multi.extend_from_slice(&build_exif_app1(true, 5));
        multi.extend_from_slice(&[0xFF, 0xDA]); // SOS
        assert_eq!(parse_jpeg_exif_orientation(&multi), 5);

        // Exif APP1 placed after SOS is ignored (returns 1).
        let mut after_sos = vec![0xFF, 0xD8, 0xFF, 0xDA];
        after_sos.extend_from_slice(&build_exif_app1(true, 6));
        assert_eq!(parse_jpeg_exif_orientation(&after_sos), 1);

        // Malformed TIFF cases safely return 1: out-of-range orientation (9),
        // wrong TIFF magic (!= 42), truncated/OOB IFD offset.
        let bad_orient = inject_app1_into_jpeg(&jpeg, &build_exif_app1(true, 9));
        assert_eq!(parse_jpeg_exif_orientation(&bad_orient), 1);
        let mut bad_magic = build_exif_app1(true, 6);
        bad_magic[12] = 99; // corrupt 42 magic
        assert_eq!(
            parse_jpeg_exif_orientation(&inject_app1_into_jpeg(&jpeg, &bad_magic)),
            1
        );
        let mut bad_ifd = build_exif_app1(true, 6);
        bad_ifd[14..18].copy_from_slice(&9999u32.to_le_bytes());
        assert_eq!(
            parse_jpeg_exif_orientation(&inject_app1_into_jpeg(&jpeg, &bad_ifd)),
            1
        );
    }

    #[test]
    fn apply_exif_orientation_moves_expected_pixels() {
        // 2x3 RGB grid with distinct pixel markers (0..6):
        // row 0: p0, p1
        // row 1: p2, p3
        // row 2: p4, p5
        let src: Vec<u8> = (0..6u8)
            .flat_map(|i| [i * 10, i * 10 + 1, i * 10 + 2])
            .collect();
        let px = |buf: &[u8], w: usize, x: usize, y: usize| -> u8 { buf[(y * w + x) * 3] / 10 };

        // Orientation 6 (rotate 90 CW): 2x3 -> 3x2, old bottom-left (0,2)=p4 -> (0,0), old (0,0)=p0 -> (2,0)
        let (rot6, w6, h6) = apply_exif_orientation_rgb(src.clone(), 2, 3, 6);
        assert_eq!((w6, h6), (3, 2));
        assert_eq!(px(&rot6, 3, 0, 0), 4);
        assert_eq!(px(&rot6, 3, 2, 0), 0);
        assert_eq!(px(&rot6, 3, 2, 1), 1);

        // Orientation 8 (rotate 270 CW): 2x3 -> 3x2, old (1,0)=p1 -> (0,0)
        let (rot8, w8, h8) = apply_exif_orientation_rgb(src.clone(), 2, 3, 8);
        assert_eq!((w8, h8), (3, 2));
        assert_eq!(px(&rot8, 3, 0, 0), 1);
        assert_eq!(px(&rot8, 3, 2, 1), 4);

        // Orientation 3 (180 deg): 2x3 -> 2x3, old (1,2)=p5 -> (0,0)
        let (rot3, w3, h3) = apply_exif_orientation_rgb(src.clone(), 2, 3, 3);
        assert_eq!((w3, h3), (2, 3));
        assert_eq!(px(&rot3, 2, 0, 0), 5);

        // Orientation 2 (horizontal flip): row 0 becomes [p1, p0]
        let (rot2, w2, h2) = apply_exif_orientation_rgb(src.clone(), 2, 3, 2);
        assert_eq!((w2, h2), (2, 3));
        assert_eq!((px(&rot2, 2, 0, 0), px(&rot2, 2, 1, 0)), (1, 0));

        // Orientation 4 (vertical flip): row 0 becomes [p4, p5]
        let (rot4, w4, h4) = apply_exif_orientation_rgb(src.clone(), 2, 3, 4);
        assert_eq!((w4, h4), (2, 3));
        assert_eq!((px(&rot4, 2, 0, 0), px(&rot4, 2, 1, 0)), (4, 5));

        // Orientation 5 (transpose): 2x3 -> 3x2, row 0 = [p0, p2, p4]
        let (rot5, w5, h5) = apply_exif_orientation_rgb(src.clone(), 2, 3, 5);
        assert_eq!((w5, h5), (3, 2));
        assert_eq!(
            (px(&rot5, 3, 0, 0), px(&rot5, 3, 1, 0), px(&rot5, 3, 2, 0)),
            (0, 2, 4)
        );

        // Orientation 7 (transverse): 2x3 -> 3x2, row 0 = [p5, p3, p1]
        let (rot7, w7, h7) = apply_exif_orientation_rgb(src.clone(), 2, 3, 7);
        assert_eq!((w7, h7), (3, 2));
        assert_eq!(
            (px(&rot7, 3, 0, 0), px(&rot7, 3, 1, 0), px(&rot7, 3, 2, 0)),
            (5, 3, 1)
        );

        // Guard clauses: out-of-range orientation, zero dims, or mismatched buffer pass through.
        assert_eq!(
            apply_exif_orientation_rgb(src.clone(), 2, 3, 0),
            (src.clone(), 2, 3)
        );
        assert_eq!(
            apply_exif_orientation_rgb(src.clone(), 2, 3, 9),
            (src.clone(), 2, 3)
        );
        assert_eq!(apply_exif_orientation_rgb(vec![], 0, 3, 6), (vec![], 0, 3));
        assert_eq!(
            apply_exif_orientation_rgb(vec![1, 2, 3], 2, 3, 6),
            (vec![1, 2, 3], 2, 3)
        );
    }

    fn reference_orient(pixels: &[u8], w: u32, h: u32, orientation: u16) -> (Vec<u8>, u32, u32) {
        if !(2..=8).contains(&orientation) {
            return (pixels.to_vec(), w, h);
        }
        let (uw, uh) = (w as usize, h as usize);
        let (nw, nh) = if orientation >= 5 { (h, w) } else { (w, h) };
        let unw = nw as usize;
        let mut out = vec![0u8; pixels.len()];
        for y in 0..uh {
            for x in 0..uw {
                let (dx, dy) = match orientation {
                    2 => (uw - 1 - x, y),
                    3 => (uw - 1 - x, uh - 1 - y),
                    4 => (x, uh - 1 - y),
                    5 => (y, x),
                    6 => (uh - 1 - y, x),
                    7 => (uh - 1 - y, uw - 1 - x),
                    8 => (y, uw - 1 - x),
                    _ => (x, y),
                };
                let src = (y * uw + x) * 3;
                let dst = (dy * unw + dx) * 3;
                out[dst..dst + 3].copy_from_slice(&pixels[src..src + 3]);
            }
        }
        (out, nw, nh)
    }

    #[test]
    fn optimized_exif_orientations_match_reference_across_tile_boundaries() {
        // Non-square dimensions crossing multiple 32x32 tile edges + remainders.
        let (w, h) = (70u32, 45u32);
        let mut src = Vec::with_capacity((w * h * 3) as usize);
        for y in 0..h {
            for x in 0..w {
                src.extend_from_slice(&[x as u8, y as u8, ((x + y) % 251) as u8]);
            }
        }
        for orientation in 1..=8 {
            let expected = reference_orient(&src, w, h, orientation);
            let actual = apply_exif_orientation_rgb(src.clone(), w, h, orientation);
            assert_eq!(actual, expected, "mismatch for orientation {orientation}");
        }
    }
}
