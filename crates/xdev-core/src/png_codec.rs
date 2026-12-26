//! Pure-Rust PNG decoder, RGBA encoder, premultiplied BGRA converter, and downsampler.
//!
//! Avoids external image crate dependencies by reusing the workspace `flate2` zlib backend under
//! `#![forbid(unsafe_code)]` with bounded allocation limits for untrusted catalog inputs.

use std::io::Read as _;
use std::io::Write as _;

use flate2::Compression;
use flate2::read::ZlibDecoder;
use flate2::write::ZlibEncoder;

const PNG_SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
const PNG_MAX_DIM: u32 = 8_192;
const PNG_MAX_RAW_BYTES: u64 = 64 * 1024 * 1024;
const PNG_MAX_RGBA_BYTES: usize = 64 * 1024 * 1024;
const PNG_MAX_CHUNKS: usize = 4_096;

const ADAM7_PASSES: [(usize, usize, usize, usize); 7] = [
    (0, 8, 0, 8),
    (4, 8, 0, 8),
    (0, 4, 4, 8),
    (2, 4, 0, 4),
    (0, 2, 2, 4),
    (1, 2, 0, 2),
    (0, 1, 1, 2),
];

/// Color profile hint extracted from PNG metadata chunks (`iCCP` / `cICP`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ColorSpaceHint {
    /// Standard sRGB or untagged asset.
    #[default]
    Srgb,
    /// Display P3 wide-gamut color profile.
    DisplayP3,
}

/// Decoded straight-alpha RGBA8 image buffer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RgbaImage {
    /// Image width in pixels.
    pub width: u32,
    /// Image height in pixels.
    pub height: u32,
    /// Straight-alpha RGBA8 pixel buffer (`width * height * 4` bytes).
    pub rgba: Vec<u8>,
    /// Color profile hint detected from PNG metadata.
    pub color_space: ColorSpaceHint,
}

#[derive(Debug, Clone, Copy)]
struct Ihdr {
    width: u32,
    height: u32,
    bit_depth: u8,
    color_type: u8,
    interlace: u8,
}

#[derive(Debug, Default)]
struct ParsedChunks {
    ihdr: Option<Ihdr>,
    palette: Vec<[u8; 3]>,
    trns: Vec<u8>,
    idat: Vec<u8>,
    color_space: ColorSpaceHint,
}

/// Decodes PNG bytes into straight-alpha RGBA8 pixels.
///
/// Supports color types `0` (grayscale), `2` (RGB), `3` (indexed palette), `4` (grayscale+alpha),
/// and `6` (RGBA) at bit depths `1`, `2`, `4`, `8`, and `16`, all five scanline filters, and
/// non-interlaced or Adam7-interlaced layouts.
///
/// # Errors
///
/// Returns a descriptive error string on malformed signatures, corrupt CRCs, unsupported PNG
/// modes, or oversized image dimensions.
pub fn decode_png(bytes: &[u8]) -> Result<RgbaImage, String> {
    if bytes.get(..PNG_SIGNATURE.len()) != Some(PNG_SIGNATURE.as_slice()) {
        return Err("invalid PNG signature".to_owned());
    }
    let chunks = parse_png_chunks(bytes.get(PNG_SIGNATURE.len()..).unwrap_or_default())?;
    let ihdr = chunks
        .ihdr
        .ok_or_else(|| "PNG missing IHDR chunk".to_owned())?;
    if chunks.idat.is_empty() {
        return Err("PNG missing IDAT data".to_owned());
    }

    let raw_limit = expected_decompressed_limit(&ihdr)?;
    let decompressed = decompress_idat(&chunks.idat, raw_limit)?;
    let rgba = decode_passes(&ihdr, &chunks, &decompressed)?;

    Ok(RgbaImage {
        width: ihdr.width,
        height: ihdr.height,
        rgba,
        color_space: chunks.color_space,
    })
}

/// Encodes a straight-alpha RGBA8 image as a non-interlaced 8-bit RGBA PNG.
///
/// # Errors
///
/// Returns an error string if dimensions are zero, exceed limits, or `rgba.len()` does not match
/// `width * height * 4`.
pub fn encode_png(image: &RgbaImage) -> Result<Vec<u8>, String> {
    if image.width == 0 || image.height == 0 {
        return Err("PNG dimensions must be non-zero".to_owned());
    }
    if image.width > PNG_MAX_DIM || image.height > PNG_MAX_DIM {
        return Err(format!("PNG dimensions exceed {PNG_MAX_DIM}"));
    }
    let row_bytes = usize::try_from(image.width)
        .ok()
        .and_then(|w| w.checked_mul(4))
        .ok_or_else(|| "PNG row size overflow".to_owned())?;
    let expected = row_bytes
        .checked_mul(usize::try_from(image.height).unwrap_or(usize::MAX))
        .ok_or_else(|| "PNG buffer size overflow".to_owned())?;
    if image.rgba.len() != expected {
        return Err(format!(
            "RGBA buffer length {} does not match expected {expected}",
            image.rgba.len()
        ));
    }

    let compressed = compress_scanlines(&image.rgba, row_bytes)?;
    let mut out = Vec::with_capacity(PNG_SIGNATURE.len() + 25 + compressed.len() + 24);
    out.extend_from_slice(&PNG_SIGNATURE);

    let mut ihdr = [0u8; 13];
    ihdr[0..4].copy_from_slice(&image.width.to_be_bytes());
    ihdr[4..8].copy_from_slice(&image.height.to_be_bytes());
    ihdr[8] = 8;
    ihdr[9] = 6;
    append_chunk(&mut out, *b"IHDR", &ihdr);
    append_chunk(&mut out, *b"IDAT", &compressed);
    append_chunk(&mut out, *b"IEND", &[]);
    Ok(out)
}

/// Converts straight-alpha RGBA8 pixels to `CoreUI` premultiplied BGRA8 bytes.
#[must_use]
pub fn rgba_to_premultiplied_bgra(rgba: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(rgba.len());
    let (pixels, _) = rgba.as_chunks::<4>();
    for &[r, g, b, a] in pixels {
        out.push(premultiply_channel(b, a));
        out.push(premultiply_channel(g, a));
        out.push(premultiply_channel(r, a));
        out.push(a);
    }
    out
}

/// Area-average downsampler preserving alpha by premultiplying RGB during box filtering.
///
/// # Errors
///
/// Returns an error if source or target dimensions are invalid or source buffer length does not
/// match `width * height * 4`.
pub fn downsample_rgba(
    image: &RgbaImage,
    target_w: u32,
    target_h: u32,
) -> Result<RgbaImage, String> {
    if image.width == 0 || image.height == 0 || target_w == 0 || target_h == 0 {
        return Err("image dimensions must be non-zero for downsampling".to_owned());
    }
    let src_w = usize::try_from(image.width).map_err(|_| "width overflow".to_owned())?;
    let src_h = usize::try_from(image.height).map_err(|_| "height overflow".to_owned())?;
    let dst_w = usize::try_from(target_w).map_err(|_| "target width overflow".to_owned())?;
    let dst_h = usize::try_from(target_h).map_err(|_| "target height overflow".to_owned())?;
    let expected = src_w
        .checked_mul(src_h)
        .and_then(|n| n.checked_mul(4))
        .ok_or_else(|| "source size overflow".to_owned())?;
    if image.rgba.len() != expected {
        return Err("invalid source RGBA buffer length".to_owned());
    }

    let mut out = Vec::with_capacity(dst_w.saturating_mul(dst_h).saturating_mul(4));
    for dy in 0..dst_h {
        let y0 = dy * src_h / dst_h;
        let y1 = ((dy + 1) * src_h / dst_h).max(y0 + 1).min(src_h);
        for dx in 0..dst_w {
            let x0 = dx * src_w / dst_w;
            let x1 = ((dx + 1) * src_w / dst_w).max(x0 + 1).min(src_w);
            let px = average_premultiplied_box(&image.rgba, src_w, x0..x1, y0..y1);
            out.extend_from_slice(&px);
        }
    }
    Ok(RgbaImage {
        width: target_w,
        height: target_h,
        rgba: out,
        color_space: image.color_space,
    })
}

fn premultiply_channel(channel: u8, alpha: u8) -> u8 {
    let scaled = u16::from(channel) * u16::from(alpha) + 127;
    u8::try_from(scaled / 255).unwrap_or(channel)
}

fn average_premultiplied_box(
    src: &[u8],
    src_w: usize,
    xs: std::ops::Range<usize>,
    ys: std::ops::Range<usize>,
) -> [u8; 4] {
    let mut sum_r = 0u64;
    let mut sum_g = 0u64;
    let mut sum_b = 0u64;
    let mut sum_a = 0u64;
    let mut count = 0u64;
    for sy in ys {
        for sx in xs.clone() {
            let base = (sy * src_w + sx) * 4;
            if let Some(&[r, g, b, a_byte]) = src.get(base..).and_then(|s| s.first_chunk::<4>()) {
                let a = u64::from(a_byte);
                sum_r += u64::from(r) * a;
                sum_g += u64::from(g) * a;
                sum_b += u64::from(b) * a;
                sum_a += a;
                count += 1;
            }
        }
    }
    if count == 0 {
        return [0, 0, 0, 0];
    }
    if sum_a == 0 {
        return [0, 0, 0, 0];
    }
    let out_a = (sum_a + count / 2) / count;
    let unpre =
        |acc: u64| -> u8 { u8::try_from(((acc + sum_a / 2) / sum_a).min(255)).unwrap_or(255) };
    [
        unpre(sum_r),
        unpre(sum_g),
        unpre(sum_b),
        u8::try_from(out_a.min(255)).unwrap_or(255),
    ]
}

fn read_u16_be_at(buf: &[u8], off: usize) -> Option<u16> {
    buf.get(off..)
        .and_then(|s| s.first_chunk::<2>())
        .copied()
        .map(u16::from_be_bytes)
}

fn read_u32_be_at(buf: &[u8], off: usize) -> Option<u32> {
    buf.get(off..)
        .and_then(|s| s.first_chunk::<4>())
        .copied()
        .map(u32::from_be_bytes)
}

fn parse_png_chunks(mut rest: &[u8]) -> Result<ParsedChunks, String> {
    let mut parsed = ParsedChunks::default();
    let mut seen_iend = false;
    for _ in 0..PNG_MAX_CHUNKS {
        if rest.is_empty() {
            break;
        }
        let len_val =
            read_u32_be_at(rest, 0).ok_or_else(|| "truncated PNG chunk header".to_owned())?;
        let len = usize::try_from(len_val).map_err(|_| "PNG chunk length overflow".to_owned())?;
        let need = len
            .checked_add(12)
            .ok_or_else(|| "PNG chunk offset overflow".to_owned())?;
        let Some(chunk_slice) = rest.get(..need) else {
            return Err("truncated PNG chunk body".to_owned());
        };
        let kind = chunk_slice.get(4..8).unwrap_or_default();
        let data = chunk_slice.get(8..8 + len).unwrap_or_default();
        let crc_bytes = chunk_slice.get(8 + len..12 + len).unwrap_or_default();
        verify_chunk_crc(kind, data, crc_bytes)?;
        apply_png_chunk(&mut parsed, kind, data, &mut seen_iend)?;
        rest = rest.get(need..).unwrap_or_default();
        if seen_iend {
            break;
        }
    }
    if !seen_iend {
        return Err("PNG missing IEND chunk".to_owned());
    }
    Ok(parsed)
}

fn verify_chunk_crc(kind: &[u8], data: &[u8], crc_bytes: &[u8]) -> Result<(), String> {
    let expected =
        read_u32_be_at(crc_bytes, 0).ok_or_else(|| "invalid PNG CRC length".to_owned())?;
    let actual = crc32_two_parts(kind, data);
    if actual != expected {
        return Err(format!(
            "PNG CRC mismatch in chunk {:?}",
            String::from_utf8_lossy(kind)
        ));
    }
    Ok(())
}

fn apply_png_chunk(
    parsed: &mut ParsedChunks,
    kind: &[u8],
    data: &[u8],
    seen_iend: &mut bool,
) -> Result<(), String> {
    match kind {
        b"IHDR" => {
            if parsed.ihdr.is_some() {
                return Err("duplicate PNG IHDR chunk".to_owned());
            }
            parsed.ihdr = Some(parse_ihdr(data)?);
        }
        b"PLTE" => parsed.palette = parse_plte(data)?,
        b"tRNS" => {
            if data.len() > 256 {
                return Err("PNG tRNS chunk exceeds 256 bytes".to_owned());
            }
            parsed.trns = data.to_vec();
        }
        b"iCCP" => {
            if is_display_p3_iccp(data) {
                parsed.color_space = ColorSpaceHint::DisplayP3;
            }
        }
        b"cICP" => {
            if data.first().copied() == Some(12) {
                parsed.color_space = ColorSpaceHint::DisplayP3;
            }
        }
        b"IDAT" => {
            let next_len = parsed.idat.len().saturating_add(data.len());
            if u64::try_from(next_len).unwrap_or(u64::MAX) > PNG_MAX_RAW_BYTES {
                return Err("PNG compressed IDAT exceeds limit".to_owned());
            }
            parsed.idat.extend_from_slice(data);
        }
        b"IEND" => *seen_iend = true,
        _ => {}
    }
    Ok(())
}

fn parse_ihdr(data: &[u8]) -> Result<Ihdr, String> {
    let &[
        w0,
        w1,
        w2,
        w3,
        h0,
        h1,
        h2,
        h3,
        bit_depth,
        color_type,
        compression,
        filter,
        interlace,
    ] = data
        .first_chunk::<13>()
        .filter(|_| data.len() == 13)
        .ok_or_else(|| "invalid PNG IHDR length".to_owned())?;
    let width = u32::from_be_bytes([w0, w1, w2, w3]);
    let height = u32::from_be_bytes([h0, h1, h2, h3]);
    if width == 0 || height == 0 || width > PNG_MAX_DIM || height > PNG_MAX_DIM {
        return Err(format!("unsupported PNG dimensions {width}x{height}"));
    }
    let rgba_bytes = usize::try_from(width)
        .ok()
        .and_then(|w| w.checked_mul(usize::try_from(height).ok()?))
        .and_then(|px| px.checked_mul(4))
        .filter(|&total| total <= PNG_MAX_RGBA_BYTES)
        .ok_or_else(|| {
            format!("PNG decoded RGBA size exceeds {PNG_MAX_RGBA_BYTES} bytes for {width}x{height}")
        })?;
    let _ = rgba_bytes;
    if compression != 0 || filter != 0 || interlace > 1 {
        return Err("unsupported PNG compression, filter, or interlace method".to_owned());
    }
    let valid_depth = match color_type {
        0 => matches!(bit_depth, 1 | 2 | 4 | 8 | 16),
        2 | 4 | 6 => matches!(bit_depth, 8 | 16),
        3 => matches!(bit_depth, 1 | 2 | 4 | 8),
        _ => false,
    };
    if !valid_depth {
        return Err(format!(
            "unsupported PNG color_type={color_type} bit_depth={bit_depth}"
        ));
    }
    Ok(Ihdr {
        width,
        height,
        bit_depth,
        color_type,
        interlace,
    })
}

fn parse_plte(data: &[u8]) -> Result<Vec<[u8; 3]>, String> {
    if data.is_empty() || !data.len().is_multiple_of(3) || data.len() > 256 * 3 {
        return Err("invalid PNG PLTE chunk".to_owned());
    }
    let (entries, _) = data.as_chunks::<3>();
    Ok(entries.to_vec())
}

fn is_display_p3_iccp(data: &[u8]) -> bool {
    let nul_pos = data.iter().position(|b| *b == 0).unwrap_or(data.len());
    let name =
        String::from_utf8_lossy(data.get(..nul_pos).unwrap_or_default()).to_ascii_lowercase();
    name.contains("p3")
}

fn color_channels(color_type: u8) -> usize {
    match color_type {
        2 => 3,
        4 => 2,
        6 => 4,
        _ => 1,
    }
}

fn expected_decompressed_limit(ihdr: &Ihdr) -> Result<u64, String> {
    let channels = color_channels(ihdr.color_type);
    let bits_per_pixel = usize::from(ihdr.bit_depth).saturating_mul(channels);
    let w = usize::try_from(ihdr.width).map_err(|_| "width overflow".to_owned())?;
    let h = usize::try_from(ihdr.height).map_err(|_| "height overflow".to_owned())?;
    let max_bytes = w
        .checked_mul(bits_per_pixel)
        .map(|bits| bits.div_ceil(8).saturating_add(1))
        .and_then(|row| row.checked_mul(h))
        // Adam7 adds at most 7 extra filter bytes and tiny byte-rounding slack.
        .and_then(|total| total.checked_add(usize::from(ihdr.interlace) * (h * 7 + 64)))
        .ok_or_else(|| "PNG decoded size overflow".to_owned())?;
    let limit = u64::try_from(max_bytes).unwrap_or(u64::MAX);
    if limit > PNG_MAX_RAW_BYTES {
        return Err(format!("PNG exceeds {PNG_MAX_RAW_BYTES} decoded bytes"));
    }
    Ok(limit)
}

fn decompress_idat(idat: &[u8], raw_limit: u64) -> Result<Vec<u8>, String> {
    let mut decoder = ZlibDecoder::new(idat).take(raw_limit.saturating_add(1));
    let mut out = Vec::new();
    decoder
        .read_to_end(&mut out)
        .map_err(|err| format!("failed decompressing PNG IDAT: {err}"))?;
    if u64::try_from(out.len()).unwrap_or(u64::MAX) > raw_limit {
        return Err("PNG IDAT decompressed past expected scanline size".to_owned());
    }
    Ok(out)
}

fn decode_passes(ihdr: &Ihdr, chunks: &ParsedChunks, raw: &[u8]) -> Result<Vec<u8>, String> {
    let full_w = usize::try_from(ihdr.width).map_err(|_| "width overflow".to_owned())?;
    let full_h = usize::try_from(ihdr.height).map_err(|_| "height overflow".to_owned())?;
    let rgba_len = full_w
        .checked_mul(full_h)
        .and_then(|px| px.checked_mul(4))
        .filter(|&n| n <= PNG_MAX_RGBA_BYTES)
        .ok_or_else(|| format!("PNG decoded RGBA size exceeds {PNG_MAX_RGBA_BYTES} bytes"))?;
    let mut out = vec![0u8; rgba_len];
    let passes: &[(usize, usize, usize, usize)] = if ihdr.interlace == 1 {
        &ADAM7_PASSES
    } else {
        &[(0, 1, 0, 1)]
    };

    let channels = color_channels(ihdr.color_type);
    let bits_per_pixel = usize::from(ihdr.bit_depth) * channels;
    let bpp = bits_per_pixel.div_ceil(8).max(1);

    let mut cursor = 0usize;
    for &(x0, dx, y0, dy) in passes {
        if x0 >= full_w || y0 >= full_h {
            continue;
        }
        let pass_w = (full_w - x0).div_ceil(dx);
        let pass_h = (full_h - y0).div_ceil(dy);
        let row_bytes = (pass_w * bits_per_pixel).div_ceil(8);
        let pass_slice = raw
            .get(cursor..)
            .ok_or_else(|| "PNG IDAT truncated inside scanlines".to_owned())?;
        let mut target = PassTarget {
            out: &mut out,
            full_w,
            pass_w,
            pass_h,
            row_bytes,
            bpp,
            x0,
            dx,
            y0,
            dy,
        };
        let consumed = decode_single_pass(ihdr, chunks, pass_slice, &mut target)?;
        cursor += consumed;
    }
    Ok(out)
}

struct PassTarget<'a> {
    out: &'a mut [u8],
    full_w: usize,
    pass_w: usize,
    pass_h: usize,
    row_bytes: usize,
    bpp: usize,
    x0: usize,
    dx: usize,
    y0: usize,
    dy: usize,
}

fn decode_single_pass(
    ihdr: &Ihdr,
    chunks: &ParsedChunks,
    src: &[u8],
    target: &mut PassTarget<'_>,
) -> Result<usize, String> {
    let mut prev_row = vec![0u8; target.row_bytes];
    let mut cur_row = vec![0u8; target.row_bytes];
    let step = target.row_bytes + 1;
    for py in 0..target.pass_h {
        let row_start = py * step;
        let filter = *src
            .get(row_start)
            .ok_or_else(|| "PNG scanline filter missing".to_owned())?;
        let filtered = src
            .get(row_start + 1..row_start + step)
            .ok_or_else(|| "PNG scanline truncated".to_owned())?;
        unfilter_scanline(filter, filtered, &prev_row, &mut cur_row, target.bpp)?;

        let out_y = target.y0 + py * target.dy;
        for px in 0..target.pass_w {
            let rgba = sample_pixel_to_rgba(ihdr, chunks, &cur_row, px)?;
            let out_x = target.x0 + px * target.dx;
            let dst_idx = (out_y * target.full_w + out_x) * 4;
            if let Some(dst) = target.out.get_mut(dst_idx..dst_idx + 4) {
                dst.copy_from_slice(&rgba);
            }
        }
        std::mem::swap(&mut prev_row, &mut cur_row);
    }
    Ok(target.pass_h * step)
}

fn unfilter_scanline(
    filter: u8,
    src: &[u8],
    prev: &[u8],
    dst: &mut [u8],
    bpp: usize,
) -> Result<(), String> {
    for idx in 0..src.len() {
        let raw_b = src.get(idx).copied().unwrap_or(0);
        let left = idx
            .checked_sub(bpp)
            .and_then(|i| dst.get(i).copied())
            .unwrap_or(0);
        let up = prev.get(idx).copied().unwrap_or(0);
        let up_left = idx
            .checked_sub(bpp)
            .and_then(|i| prev.get(i).copied())
            .unwrap_or(0);
        let val = match filter {
            0 => raw_b,
            1 => raw_b.wrapping_add(left),
            2 => raw_b.wrapping_add(up),
            3 => {
                let avg = u16::midpoint(u16::from(left), u16::from(up));
                raw_b.wrapping_add(u8::try_from(avg).unwrap_or(0))
            }
            4 => raw_b.wrapping_add(paeth_predictor(left, up, up_left)),
            other => return Err(format!("invalid PNG filter type {other}")),
        };
        if let Some(slot) = dst.get_mut(idx) {
            *slot = val;
        }
    }
    Ok(())
}

fn paeth_predictor(a: u8, b: u8, c: u8) -> u8 {
    let ai = i16::from(a);
    let bi = i16::from(b);
    let ci = i16::from(c);
    let p = ai + bi - ci;
    let pa = (p - ai).abs();
    let pb = (p - bi).abs();
    let pc = (p - ci).abs();
    if pa <= pb && pa <= pc {
        a
    } else if pb <= pc {
        b
    } else {
        c
    }
}

fn sample_pixel_to_rgba(
    ihdr: &Ihdr,
    chunks: &ParsedChunks,
    row: &[u8],
    px: usize,
) -> Result<[u8; 4], String> {
    match ihdr.color_type {
        0 => decode_gray(ihdr.bit_depth, row, px, &chunks.trns),
        2 => Ok(decode_rgb(ihdr.bit_depth, row, px, &chunks.trns)),
        3 => decode_indexed(ihdr.bit_depth, row, px, &chunks.palette, &chunks.trns),
        4 => Ok(decode_gray_alpha(ihdr.bit_depth, row, px)),
        6 => Ok(decode_rgba(ihdr.bit_depth, row, px)),
        other => Err(format!("unsupported PNG color type {other}")),
    }
}

fn extract_sub_byte(row: &[u8], bit_depth: u8, idx: usize) -> u8 {
    let depth = usize::from(bit_depth);
    let bit_pos = idx * depth;
    let byte = row.get(bit_pos / 8).copied().unwrap_or(0);
    let shift = 8 - depth - (bit_pos % 8);
    let mask = (1u8 << depth) - 1;
    (byte >> shift) & mask
}

fn scale_gray_sample(bit_depth: u8, raw_sample: u8) -> u8 {
    match bit_depth {
        1 => {
            if raw_sample == 0 {
                0
            } else {
                255
            }
        }
        2 => raw_sample * 85,
        4 => raw_sample * 17,
        _ => raw_sample,
    }
}

fn read_u16_be_sample(row: &[u8], idx: usize) -> u16 {
    read_u16_be_at(row, idx * 2).unwrap_or(0)
}

fn decode_gray(bit_depth: u8, row: &[u8], px: usize, trns: &[u8]) -> Result<[u8; 4], String> {
    let key = read_u16_be_at(trns, 0);
    if bit_depth == 16 {
        let raw = read_u16_be_sample(row, px);
        let g = u8::try_from(raw >> 8).unwrap_or(0);
        let a = if key == Some(raw) { 0 } else { 255 };
        return Ok([g, g, g, a]);
    }
    let raw = if bit_depth < 8 {
        extract_sub_byte(row, bit_depth, px)
    } else {
        row.get(px)
            .copied()
            .ok_or_else(|| "PNG gray row OOB".to_owned())?
    };
    let a = if key == Some(u16::from(raw)) { 0 } else { 255 };
    let g = scale_gray_sample(bit_depth, raw);
    Ok([g, g, g, a])
}

fn decode_rgb(bit_depth: u8, row: &[u8], px: usize, trns: &[u8]) -> [u8; 4] {
    let key = trns.first_chunk::<6>().map(|&[r0, r1, g0, g1, b0, b1]| {
        [
            u16::from_be_bytes([r0, r1]),
            u16::from_be_bytes([g0, g1]),
            u16::from_be_bytes([b0, b1]),
        ]
    });
    if bit_depth == 16 {
        let raw = [
            read_u16_be_sample(row, px * 3),
            read_u16_be_sample(row, px * 3 + 1),
            read_u16_be_sample(row, px * 3 + 2),
        ];
        let a = if key == Some(raw) { 0 } else { 255 };
        return [
            u8::try_from(raw[0] >> 8).unwrap_or(0),
            u8::try_from(raw[1] >> 8).unwrap_or(0),
            u8::try_from(raw[2] >> 8).unwrap_or(0),
            a,
        ];
    }
    let off = px * 3;
    let r = row.get(off).copied().unwrap_or(0);
    let g = row.get(off + 1).copied().unwrap_or(0);
    let b = row.get(off + 2).copied().unwrap_or(0);
    let a = if key == Some([u16::from(r), u16::from(g), u16::from(b)]) {
        0
    } else {
        255
    };
    [r, g, b, a]
}

fn decode_indexed(
    bit_depth: u8,
    row: &[u8],
    px: usize,
    palette: &[[u8; 3]],
    trns: &[u8],
) -> Result<[u8; 4], String> {
    let idx = if bit_depth < 8 {
        usize::from(extract_sub_byte(row, bit_depth, px))
    } else {
        usize::from(row.get(px).copied().unwrap_or(0))
    };
    let rgb = palette
        .get(idx)
        .copied()
        .ok_or_else(|| format!("PNG palette index {idx} out of range"))?;
    let a = trns.get(idx).copied().unwrap_or(255);
    Ok([rgb[0], rgb[1], rgb[2], a])
}

fn decode_gray_alpha(bit_depth: u8, row: &[u8], px: usize) -> [u8; 4] {
    if bit_depth == 16 {
        let g = row.get(px * 4).copied().unwrap_or(0);
        let a = row.get(px * 4 + 2).copied().unwrap_or(0);
        return [g, g, g, a];
    }
    let g = row.get(px * 2).copied().unwrap_or(0);
    let a = row.get(px * 2 + 1).copied().unwrap_or(0);
    [g, g, g, a]
}

fn decode_rgba(bit_depth: u8, row: &[u8], px: usize) -> [u8; 4] {
    if bit_depth == 16 {
        let off = px * 8;
        return [
            row.get(off).copied().unwrap_or(0),
            row.get(off + 2).copied().unwrap_or(0),
            row.get(off + 4).copied().unwrap_or(0),
            row.get(off + 6).copied().unwrap_or(0),
        ];
    }
    let off = px * 4;
    [
        row.get(off).copied().unwrap_or(0),
        row.get(off + 1).copied().unwrap_or(0),
        row.get(off + 2).copied().unwrap_or(0),
        row.get(off + 3).copied().unwrap_or(0),
    ]
}

fn compress_scanlines(rgba: &[u8], row_bytes: usize) -> Result<Vec<u8>, String> {
    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
    for row in rgba.chunks_exact(row_bytes) {
        encoder
            .write_all(&[0u8])
            .and_then(|()| encoder.write_all(row))
            .map_err(|err| format!("failed encoding PNG scanline: {err}"))?;
    }
    encoder
        .finish()
        .map_err(|err| format!("failed finishing PNG IDAT stream: {err}"))
}

fn append_chunk(out: &mut Vec<u8>, kind: [u8; 4], data: &[u8]) {
    let len = u32::try_from(data.len()).unwrap_or(0);
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(&kind);
    out.extend_from_slice(data);
    out.extend_from_slice(&crc32_two_parts(&kind, data).to_be_bytes());
}

fn crc32_two_parts(first: &[u8], second: &[u8]) -> u32 {
    let mut crc = flate2::Crc::new();
    crc.update(first);
    crc.update(second);
    crc.sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunk_crc_covers_type_and_data() {
        assert_eq!(crc32_two_parts(b"1234", b"56789"), 0xcbf4_3926);
        assert_eq!(crc32_two_parts(b"IEND", b""), 0xae42_6082);
        assert!(verify_chunk_crc(b"IEND", b"x", &0xae42_6082_u32.to_be_bytes()).is_err());
    }

    fn raw_chunk(kind: [u8; 4], data: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        append_chunk(&mut out, kind, data);
        out
    }

    fn build_png(
        width: u32,
        height: u32,
        bit_depth: u8,
        color_type: u8,
        interlace: u8,
        extra_chunks: &[([u8; 4], Vec<u8>)],
        raw_scanlines: &[u8],
    ) -> Vec<u8> {
        let mut out = PNG_SIGNATURE.to_vec();
        let mut ihdr = [0u8; 13];
        ihdr[0..4].copy_from_slice(&width.to_be_bytes());
        ihdr[4..8].copy_from_slice(&height.to_be_bytes());
        ihdr[8] = bit_depth;
        ihdr[9] = color_type;
        ihdr[12] = interlace;
        out.extend_from_slice(&raw_chunk(*b"IHDR", &ihdr));
        for (k, d) in extra_chunks {
            out.extend_from_slice(&raw_chunk(*k, d));
        }
        let mut enc = ZlibEncoder::new(Vec::new(), Compression::default());
        enc.write_all(raw_scanlines).unwrap();
        let idat = enc.finish().unwrap();
        out.extend_from_slice(&raw_chunk(*b"IDAT", &idat));
        out.extend_from_slice(&raw_chunk(*b"IEND", &[]));
        out
    }

    #[test]
    fn round_trips_rgba_and_premultiplies_bgra() {
        let img = RgbaImage {
            width: 2,
            height: 2,
            rgba: vec![
                255, 0, 0, 255, // red
                0, 255, 0, 128, // semi-transparent green
                0, 0, 255, 0, // zero alpha blue
                200, 100, 50, 255,
            ],
            color_space: ColorSpaceHint::Srgb,
        };
        let encoded = encode_png(&img).unwrap();
        let decoded = decode_png(&encoded).unwrap();
        assert_eq!(decoded, img);

        let bgra = rgba_to_premultiplied_bgra(&img.rgba);
        assert_eq!(
            bgra,
            vec![
                0, 0, 255, 255, //
                0, 128, 0, 128, //
                0, 0, 0, 0, //
                50, 100, 200, 255,
            ]
        );
    }

    #[test]
    fn decodes_indexed_trns_filtered_gray_and_p3_iccp() {
        let plte = vec![10, 20, 30, 200, 210, 220];
        let trns = vec![255, 64];
        let mut iccp = b"Display P3\0\0".to_vec();
        iccp.push(0);
        let raw_idx = [0u8, 0b01_00_00_00];
        let png = build_png(
            2,
            1,
            2,
            3,
            0,
            &[(*b"PLTE", plte), (*b"tRNS", trns), (*b"iCCP", iccp)],
            &raw_idx,
        );
        let dec = decode_png(&png).unwrap();
        assert_eq!(dec.color_space, ColorSpaceHint::DisplayP3);
        assert_eq!(dec.rgba, vec![200, 210, 220, 64, 10, 20, 30, 255]);

        let rgb = [
            1u8, 10, 20, 30, 5, 5, 5, 10, 20, 30, //
            4u8, 200, 100, 50, 0, 0, 0, 0, 0, 0,
        ];
        let rgb_png = build_png(3, 2, 8, 2, 0, &[], &rgb);
        let dec_rgb = decode_png(&rgb_png).unwrap();
        assert_eq!(
            &dec_rgb.rgba[..12],
            &[10, 20, 30, 255, 15, 25, 35, 255, 25, 45, 65, 255]
        );
    }

    #[test]
    fn decodes_adam7_16bit_rgba_and_downsamples() {
        let mut raw = Vec::new();
        // Pass 1 (x0=0, dx=8, y0=0, dy=8): (0,0) = red
        raw.extend_from_slice(&[0, 0xFF, 0x00, 0x00, 0x00, 0x00, 0x00, 0xFF, 0x00]);
        // Pass 4 (x0=2, dx=4, y0=0, dy=4): (2,0) = blue
        raw.extend_from_slice(&[0, 0x00, 0x00, 0x00, 0x00, 0xFF, 0x00, 0xFF, 0x00]);
        // Pass 6 (x0=1, dx=2, y0=0, dy=2): (1,0) = green, (3,0) = white
        raw.extend_from_slice(&[
            0, //
            0x00, 0x00, 0xFF, 0x00, 0x00, 0x00, 0xFF, 0x00, //
            0xFF, 0x00, 0xFF, 0x00, 0xFF, 0x00, 0xFF, 0x00,
        ]);
        // Pass 7 (x0=0, dx=1, y0=1, dy=2): 4 pixels on y=1
        raw.extend_from_slice(&[0]);
        for _ in 0..4 {
            raw.extend_from_slice(&[0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xFF, 0x00]);
        }
        let png = build_png(4, 2, 16, 6, 1, &[], &raw);
        let dec = decode_png(&png).unwrap();
        assert_eq!(
            &dec.rgba[..16],
            &[
                255, 0, 0, 255, //
                0, 255, 0, 255, //
                0, 0, 255, 255, //
                255, 255, 255, 255,
            ]
        );

        let solid = RgbaImage {
            width: 4,
            height: 4,
            rgba: [20u8, 120, 220, 255].repeat(16),
            color_space: ColorSpaceHint::DisplayP3,
        };
        let down = downsample_rgba(&solid, 2, 2).unwrap();
        assert_eq!(down.width, 2);
        assert_eq!(down.height, 2);
        assert_eq!(down.color_space, ColorSpaceHint::DisplayP3);
        assert_eq!(down.rgba, [20u8, 120, 220, 255].repeat(4));
    }

    #[test]
    fn rejects_oversized_rgba_amplification_and_trns_chunks() {
        // 1-bit 8192x8192 PNG would expand to 256 MiB RGBA8 (> 64 MiB cap).
        let huge_1bit = build_png(8_192, 8_192, 1, 0, 0, &[], &[0u8; 4]);
        let huge_err = decode_png(&huge_1bit).unwrap_err();
        assert!(huge_err.contains("decoded RGBA size exceeds"));

        // Oversized tRNS chunk (> 256 bytes) must be rejected cleanly.
        let big_trns = build_png(1, 1, 8, 2, 0, &[(*b"tRNS", vec![0u8; 257])], &[0, 0, 0, 0]);
        let trns_err = decode_png(&big_trns).unwrap_err();
        assert!(trns_err.contains("tRNS chunk exceeds 256 bytes"));
    }
}
