//! Preserved JPEG renditions for `CoreUI` 970. `CoreUI` decodes the complete JPEG
//! stream in a raw DWAR envelope. Only its metadata is needed at compile time.

use super::{
    CSI_FLAG_AUTOMATIC, CSI_FLAG_TEMPLATE, CSI_HEADER_LEN, CSI_LAYOUT_BITMAP, CsiHeaderSpec,
    build_csi_record, build_dwar, build_image_tvls, dwar_payload, read_u16_be, read_u16_le,
    read_u32_be, read_u32_be_to_le,
};

pub(crate) const PIXEL_FORMAT: u32 = u32::from_be_bytes(*b"JPEG");
const JPEG_BYTES_MAX: usize = 64 * 1024 * 1024;
const SEGMENTS_MAX: usize = 4_096;
const DIMENSION_MAX: u32 = 8_192;

pub(crate) fn prepare(
    source: &[u8],
    name: &str,
    scale: u16,
    flags: u32,
) -> Result<Vec<u8>, String> {
    if !matches!(flags, 0 | CSI_FLAG_TEMPLATE | CSI_FLAG_AUTOMATIC) {
        return Err("invalid JPEG template mode".to_owned());
    }
    let tvls = image_metadata(source)?;
    let body = build_dwar(source, false)?;
    Ok(build_csi_record(&CsiHeaderSpec {
        name,
        flags,
        // For preserved sources the dimensions live exclusively in the TVLs.
        width: 0,
        height: 0,
        scale_factor: u32::from(scale.max(1)) * 100,
        pixel_format: PIXEL_FORMAT,
        color_space_id: 0,
        layout: CSI_LAYOUT_BITMAP,
        tvls: &tvls,
        body: &body,
    }))
}

pub(crate) fn verify(csi: &[u8]) -> Result<(), String> {
    let (source, compressed) = dwar_payload(csi)?;
    let scale = read_u32_be_to_le(csi, 20)?;
    if compressed
        || scale == 0
        || !scale.is_multiple_of(100)
        || !matches!(
            read_u32_be_to_le(csi, 8)?,
            0 | CSI_FLAG_TEMPLATE | CSI_FLAG_AUTOMATIC
        )
        || read_u16_le(csi, 36)? != CSI_LAYOUT_BITMAP
        || read_u32_be_to_le(csi, 24)? != PIXEL_FORMAT
        || read_u32_be_to_le(csi, 12)? != 0
        || read_u32_be_to_le(csi, 16)? != 0
        || read_u32_be_to_le(csi, 28)? != 0
    {
        return Err("invalid preserved JPEG header".to_owned());
    }
    let expected = image_metadata(source)?;
    if read_u32_be_to_le(csi, 168)? as usize != expected.len()
        || csi.get(CSI_HEADER_LEN..CSI_HEADER_LEN + expected.len()) != Some(expected.as_slice())
    {
        return Err("JPEG dimensions or orientation disagree with CSI metadata".to_owned());
    }
    Ok(())
}

// Inspect markers through EOI, including scans separated by new tables in
// progressive files. Leave entropy decoding to CoreUI.
fn image_metadata(source: &[u8]) -> Result<Vec<u8>, String> {
    if source.len() > JPEG_BYTES_MAX {
        return Err("JPEG exceeds the asset size limit".to_owned());
    }
    let mut data = source
        .strip_prefix(&[0xff, 0xd8])
        .ok_or("missing JPEG SOI")?;
    let mut frame = None;
    let mut orientation = 1;
    let mut scanned = false;
    for _ in 0..SEGMENTS_MAX {
        let rest = data.strip_prefix(&[0xff]).ok_or("expected JPEG marker")?;
        let mut bytes = rest.iter();
        let &marker = bytes.find(|&&b| b != 0xff).ok_or("truncated JPEG marker")?;
        data = bytes.as_slice();
        if marker == 0xd9 {
            if !scanned {
                return Err("missing JPEG scan".to_owned());
            }
            let (width, height, _) = frame.ok_or("missing JPEG frame")?;
            return Ok(build_image_tvls(width, height, orientation));
        }
        let size = usize::from(read_u16_be(data, 0)?);
        let (segment, next) = data
            .split_at_checked(size)
            .ok_or("truncated JPEG segment")?;
        let payload = segment.get(2..).ok_or("invalid JPEG segment length")?;
        data = next;
        match marker {
            0xc0..=0xc2 if frame.is_none() => frame = Some(parse_frame(payload)?),
            0xda => {
                let (_, _, components) = frame.ok_or("JPEG scan before frame")?;
                data = skip_scan(payload, components, data)?;
                scanned = true;
            }
            0xe1 if payload.starts_with(b"Exif\0\0") => {
                orientation = exif_orientation(payload.get(6..).ok_or("truncated EXIF")?)?;
            }
            0xdb if payload.len() >= 65 => {}
            0xc4 if payload.len() >= 18 => {}
            0xdd if payload.len() == 2 => {}
            0xe0..=0xef | 0xfe => {}
            _ => return Err(format!("unsupported or invalid JPEG marker {marker:#x}")),
        }
    }
    Err("JPEG segment limit exceeded".to_owned())
}

fn parse_frame(payload: &[u8]) -> Result<(u32, u32, u8), String> {
    let [8, _, _, _, _, components @ (1 | 3 | 4), channels @ ..] = payload else {
        return Err("invalid or unsupported JPEG frame".to_owned());
    };
    let height = u32::from(read_u16_be(payload, 1)?);
    let width = u32::from(read_u16_be(payload, 3)?);
    if !(1..=DIMENSION_MAX).contains(&width) || !(1..=DIMENSION_MAX).contains(&height) {
        return Err(format!("invalid JPEG dimensions {width}x{height}"));
    }
    if channels.len() != usize::from(*components) * 3 {
        return Err("invalid JPEG frame component count".to_owned());
    }
    Ok((width, height, *components))
}

fn skip_scan<'a>(header: &[u8], components: u8, data: &'a [u8]) -> Result<&'a [u8], String> {
    let &count = header.first().ok_or("missing JPEG scan header")?;
    if !(1..=components).contains(&count) || header.len() != 4 + usize::from(count) * 2 {
        return Err("invalid JPEG scan component count".to_owned());
    }
    // FF00 represents an escaped FF; restart markers D0-D7 do not end the scan.
    let end = data
        .windows(2)
        .position(|pair| matches!(pair, [0xff, byte] if !matches!(byte, 0 | 0xff | 0xd0..=0xd7)))
        .ok_or("unterminated JPEG scan")?;
    if data
        .get(..end)
        .is_none_or(|scan| scan.iter().all(|&b| b == 0xff))
    {
        return Err("empty JPEG scan".to_owned());
    }
    data.get(end..)
        .ok_or_else(|| "truncated JPEG scan".to_owned())
}

// Read only the primary TIFF directory. Thumbnail and nested directories
// carry independent orientations and their offsets must never be followed.
fn exif_orientation(tiff: &[u8]) -> Result<u32, String> {
    let little = match tiff.first_chunk::<4>() {
        Some(b"II*\0") => true,
        Some(b"MM\0*") => false,
        _ => return Err("invalid JPEG EXIF header".to_owned()),
    };
    let short = if little { read_u16_le } else { read_u16_be };
    let long = if little {
        read_u32_be_to_le
    } else {
        read_u32_be
    };
    let offset = long(tiff, 4)? as usize;
    let directory = tiff
        .get(offset..)
        .filter(|_| offset >= 8)
        .ok_or("invalid JPEG EXIF directory")?;
    let count = usize::from(short(directory, 0)?);
    // A segment length and an entry count are both u16, so these ranges
    // are bounded even if the EXIF directory is corrupt.
    let entries = directory
        .get(2..2 + count * 12)
        .ok_or("truncated JPEG EXIF directory")?;
    for entry in entries.as_chunks::<12>().0 {
        if short(entry, 0)? == 0x0112 {
            let value = short(entry, 8)?;
            if short(entry, 2)? != 3 || long(entry, 4)? != 1 || !(1..=8).contains(&value) {
                return Err("invalid JPEG EXIF orientation".to_owned());
            }
            return Ok(u32::from(value));
        }
    }
    Ok(1)
}

/// A 3x2 grayscale JPEG with one constant block and one-symbol Huffman tables.
#[cfg(test)]
pub(crate) fn sample() -> Vec<u8> {
    let mut bytes = vec![0xff, 0xd8, 0xff, 0xdb, 0, 67, 0];
    bytes.extend([1; 64]);
    bytes.extend([0xff, 0xc0, 0, 11, 8, 0, 2, 0, 3, 1, 1, 0x11, 0]);
    bytes.extend([0xff, 0xc4, 0, 38]);
    for table in [0, 0x10] {
        bytes.extend([table, 1]);
        bytes.extend([0; 16]);
    }
    bytes.extend([
        0xff, 0xda, 0, 8, 1, 1, 0, 0, 63, 0, 0x3f, 0xff, 0xff, 0xff, 0xd9,
    ]);
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_the_source_and_emits_bitmap_metadata_without_a_stride() {
        let source = sample();
        let csi = prepare(&source, "Photo@2x.jpg", 2, 16).unwrap();
        verify(&csi).unwrap();
        assert_eq!(&csi[24..28], b"GEPJ");
        assert_eq!(read_u32_be_to_le(&csi, 8).unwrap(), 0x10);
        assert_eq!(read_u32_be_to_le(&csi, 20).unwrap(), 200);
        assert_eq!(read_u32_be_to_le(&csi, 168).unwrap(), 92);
        assert_eq!(read_u32_be_to_le(&csi, CSI_HEADER_LEN + 20).unwrap(), 3);
        assert_eq!(read_u32_be_to_le(&csi, CSI_HEADER_LEN + 24).unwrap(), 2);
        assert_eq!(&csi[CSI_HEADER_LEN + 92..CSI_HEADER_LEN + 96], b"DWAR");
        assert_eq!(&csi[CSI_HEADER_LEN + 104..], source);
    }

    #[test]
    fn accepts_progressive_dc_and_ac_scans() {
        let mut source = sample();
        source[72] = 0xc2;
        source.truncate(124);
        source.extend([0xff, 0xda, 0, 8, 1, 1, 0, 0, 0, 0, 0x7f]);
        source.extend([0xff, 0xda, 0, 8, 1, 1, 0, 1, 63, 0, 0x7f, 0xff, 0xd9]);
        let csi = prepare(&source, "progressive.jpg", 1, 16).unwrap();
        verify(&csi).unwrap();
    }

    #[test]
    fn rejects_truncated_segments_and_malformed_frames() {
        let source = sample();
        for end in 0..source.len() {
            assert!(image_metadata(&source[..end]).is_err());
        }
        let mut empty_scan = source.clone();
        empty_scan.remove(134);
        assert!(image_metadata(&empty_scan).is_err());
        for (offset, value) in [(0, 0), (5, 1), (5, 255), (77, 0), (78, 255), (80, 3)] {
            let mut corrupted = source.clone();
            corrupted[offset] = value;
            assert!(image_metadata(&corrupted).is_err());
        }
    }

    #[test]
    fn validates_raw_envelope_and_dimensions() {
        let csi = prepare(&sample(), "photo.jpg", 1, 8).unwrap();
        assert_eq!(read_u32_be_to_le(&csi, 8).unwrap(), 8);
        for offset in [
            8,
            12,
            20,
            24,
            36,
            CSI_HEADER_LEN + 20,
            CSI_HEADER_LEN + 96,
            CSI_HEADER_LEN + 100,
        ] {
            let mut corrupted = csi.clone();
            corrupted[offset] ^= 1;
            assert!(verify(&corrupted).is_err());
        }
    }

    #[test]
    fn reads_orientation_in_both_byte_orders_and_rejects_invalid_offsets() {
        for tiff in [
            b"II*\0\x08\0\0\0\x01\0\x12\x01\x03\0\x01\0\0\0\x06\0\0\0\0\0\0\0",
            b"MM\0*\0\0\0\x08\0\x01\x01\x12\0\x03\0\0\0\x01\0\x06\0\0\0\0\0\0",
        ] {
            let mut photo = sample();
            let mut segment = b"\xff\xe1\0\x22Exif\0\0".to_vec();
            segment.extend(tiff);
            photo.splice(2..2, segment);
            let mut csi = prepare(&photo, "oriented.jpg", 1, 0).unwrap();
            assert_eq!(read_u32_be_to_le(&csi, CSI_HEADER_LEN + 88).unwrap(), 6);
            verify(&csi).unwrap();
            csi[CSI_HEADER_LEN + 88] = 1;
            assert!(verify(&csi).is_err());
            photo[16..20].fill(0xff);
            assert!(image_metadata(&photo).is_err());
        }
    }
}
