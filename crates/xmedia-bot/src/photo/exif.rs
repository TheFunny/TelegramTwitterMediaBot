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
        5 => {
            for by in (0..uh).step_by(TRANSPOSE_TILE) {
                let y_end = (by + TRANSPOSE_TILE).min(uh);
                for bx in (0..uw).step_by(TRANSPOSE_TILE) {
                    let x_end = (bx + TRANSPOSE_TILE).min(uw);
                    for y in by..y_end {
                        let src_row = y * uw;
                        for x in bx..x_end {
                            let src = (src_row + x) * 3;
                            let dst = (x * uh + y) * 3;
                            out[dst..dst + 3].copy_from_slice(&pixels[src..src + 3]);
                        }
                    }
                }
            }
        }
        // Rotate 90° CW: (x, y) -> (uh - 1 - y, x).
        6 => {
            for by in (0..uh).step_by(TRANSPOSE_TILE) {
                let y_end = (by + TRANSPOSE_TILE).min(uh);
                for bx in (0..uw).step_by(TRANSPOSE_TILE) {
                    let x_end = (bx + TRANSPOSE_TILE).min(uw);
                    for y in by..y_end {
                        let src_row = y * uw;
                        let dx = uh - 1 - y;
                        for x in bx..x_end {
                            let src = (src_row + x) * 3;
                            let dst = (x * uh + dx) * 3;
                            out[dst..dst + 3].copy_from_slice(&pixels[src..src + 3]);
                        }
                    }
                }
            }
        }
        // Transverse: (x, y) -> (uh - 1 - y, uw - 1 - x).
        7 => {
            for by in (0..uh).step_by(TRANSPOSE_TILE) {
                let y_end = (by + TRANSPOSE_TILE).min(uh);
                for bx in (0..uw).step_by(TRANSPOSE_TILE) {
                    let x_end = (bx + TRANSPOSE_TILE).min(uw);
                    for y in by..y_end {
                        let src_row = y * uw;
                        let dx = uh - 1 - y;
                        for x in bx..x_end {
                            let src = (src_row + x) * 3;
                            let dst = ((uw - 1 - x) * uh + dx) * 3;
                            out[dst..dst + 3].copy_from_slice(&pixels[src..src + 3]);
                        }
                    }
                }
            }
        }
        // Rotate 270° CW: (x, y) -> (y, uw - 1 - x).
        8 => {
            for by in (0..uh).step_by(TRANSPOSE_TILE) {
                let y_end = (by + TRANSPOSE_TILE).min(uh);
                for bx in (0..uw).step_by(TRANSPOSE_TILE) {
                    let x_end = (bx + TRANSPOSE_TILE).min(uw);
                    for y in by..y_end {
                        let src_row = y * uw;
                        for x in bx..x_end {
                            let src = (src_row + x) * 3;
                            let dst = ((uw - 1 - x) * uh + y) * 3;
                            out[dst..dst + 3].copy_from_slice(&pixels[src..src + 3]);
                        }
                    }
                }
            }
        }
        _ => unreachable!(),
    }
    (out, nw, nh)
}

#[cfg(test)]
mod tests {
    use super::*;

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
