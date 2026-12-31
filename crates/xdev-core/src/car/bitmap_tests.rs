use super::{build_mlec_chunks, read_u32_be_to_le, verify_mlec_body};
use sha2::{Digest as _, Sha256};

#[test]
fn bitmap_strips_compress_independently_and_round_trip() {
    let stride = 128;
    let pixels = [11, 22, 33, 255].repeat(32 * 257);
    let body = build_mlec_chunks(&pixels, 257, stride).unwrap();
    assert_eq!(body, build_mlec_chunks(&pixels, 257, stride).unwrap());
    assert!(body.len() < pixels.len() / 4);
    verify_mlec_body(&body, 32, 257, Some(stride)).unwrap();
    assert_eq!(read_u32_be_to_le(&body, 12).unwrap(), 2);
    let mut pos = 16;
    for rows in [256, 1] {
        assert_eq!(read_u32_be_to_le(&body, pos + 12).unwrap(), rows);
        let len = read_u32_be_to_le(&body, pos + 16).unwrap() as usize;
        pos += 20;
        let stream = &body[pos..pos + len];
        assert!(stream.starts_with(b"bvx2") || stream.starts_with(b"bvxn"));
        let mut decoded = Vec::new();
        lzfse_rust::decode_bytes(stream, &mut decoded).unwrap();
        assert_eq!(decoded, pixels[..rows as usize * stride]);
        pos += len;
    }
    assert_eq!(pos, body.len());
}

#[test]
fn tiny_and_incompressible_strips_keep_raw_lzfse_framing() {
    let noisy: Vec<_> = (0u32..512)
        .flat_map(|i| Sha256::digest(i.to_le_bytes()))
        .collect();
    for pixels in [&[0u8; 4][..], noisy.as_slice()] {
        let body = build_mlec_chunks(pixels, 1, pixels.len()).unwrap();
        assert_eq!(&body[36..40], b"bvx-");
        assert_eq!(&body[44..body.len() - 4], pixels);
        assert!(body.ends_with(b"bvx$"));
        let width = u32::try_from(pixels.len() / 4).unwrap();
        verify_mlec_body(&body, width, 1, Some(pixels.len())).unwrap();
    }
}

#[test]
fn validation_rejects_excess_output_bad_lengths_and_trailing_bytes() {
    let mut body = build_mlec_chunks(&[0; 8192], 16, 512).unwrap();
    assert!(verify_mlec_body(&body, 64, 16, Some(256)).is_err());
    assert!(verify_mlec_body(&body, 128, 16, Some(1024)).is_err());
    assert!(verify_mlec_body(&body, 128, 16, Some(usize::MAX)).is_err());
    let check = |bytes: &[u8]| verify_mlec_body(bytes, 128, 16, Some(512));
    check(&body).unwrap();
    body.push(0);
    assert!(check(&body).is_err());
    let len = u32::try_from(body.len() - 36).unwrap();
    body[32..36].copy_from_slice(&len.to_le_bytes());
    assert!(check(&body).is_err());
    body[32..36].copy_from_slice(&(len - 2).to_le_bytes());
    body.truncate(body.len() - 2);
    assert!(check(&body).is_err());
    body[32..36].copy_from_slice(&u32::MAX.to_le_bytes());
    assert!(check(&body).is_err());
}
