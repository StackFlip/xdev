//! Preserved SVG and PDF sources for image sets. The source is independent of the
//! bitmap fallbacks. Its CSI header has zero dimensions and scale, even at key scale 1.

use std::io::Read as _;

use quick_xml::{Reader, events::Event};

use super::{
    CSI_HEADER_LEN, CsiHeaderSpec, build_csi_record, build_dwar, build_simple_tvls, dwar_payload,
    read_u16_le, read_u32_be_to_le,
};

pub(crate) const LAYOUT: u16 = 9;
const FLAGS: u32 = 4;
const SVG: u32 = u32::from_be_bytes(*b"SVG ");
const PDF: u32 = u32::from_be_bytes(*b"PDF ");
const SOURCE_BYTES_MAX: usize = 64 * 1024 * 1024;
const SVG_DEPTH_MAX: usize = 256;
const ATTRIBUTES_MAX: usize = 256;

/// Keep PDF bytes verbatim. For SVG, use LZFSE only if the stream is smaller than the XML.
pub(crate) fn prepare(source: &[u8], is_pdf: bool, name: &str) -> Result<Vec<u8>, String> {
    let format = if is_pdf { PDF } else { SVG };
    check_source(source, format)?;
    let mut compressed = Vec::new();
    if format == SVG {
        lzfse_rust::encode_bytes(source, &mut compressed)
            .map_err(|error| format!("SVG compression failed: {error}"))?;
    }
    let body = if format == SVG && compressed.len() < source.len() {
        build_dwar(&compressed, true)?
    } else {
        build_dwar(source, false)?
    };
    Ok(build_csi_record(&CsiHeaderSpec {
        name,
        flags: FLAGS,
        width: 0,
        height: 0,
        scale_factor: 0,
        pixel_format: format,
        color_space_id: 0,
        layout: LAYOUT,
        tvls: &build_simple_tvls(1.0),
        body: &body,
    }))
}

pub(crate) fn verify(csi: &[u8]) -> Result<(), String> {
    let tvls = build_simple_tvls(1.0);
    if csi.get(..4) != Some(b"ISTC".as_slice())
        || read_u32_be_to_le(csi, 4)? != 1
        || read_u16_le(csi, 36)? != LAYOUT
        || read_u32_be_to_le(csi, 8)? != FLAGS
        || csi.get(12..24) != Some(&[0; 12])
        || read_u32_be_to_le(csi, 28)? != 0
        || read_u32_be_to_le(csi, 168)? as usize != tvls.len()
        || read_u32_be_to_le(csi, 172)? != 1
        || csi.get(CSI_HEADER_LEN..CSI_HEADER_LEN + tvls.len()) != Some(tvls.as_slice())
    {
        return Err("invalid vector CSI metadata".to_owned());
    }
    let format = read_u32_be_to_le(csi, 24)?;
    let (payload, compressed) = dwar_payload(csi)?;
    if !compressed {
        return check_source(payload, format);
    }
    if format != SVG || payload.len() > SOURCE_BYTES_MAX {
        return Err("invalid compressed vector source".to_owned());
    }
    let mut source = Vec::new();
    lzfse_rust::LzfseRingDecoder::default()
        .reader_bytes(payload)
        .take(SOURCE_BYTES_MAX as u64 + 1)
        .read_to_end(&mut source)
        .map_err(|error| format!("invalid SVG LZFSE payload: {error}"))?;
    check_source(&source, format)
}

fn check_source(source: &[u8], format: u32) -> Result<(), String> {
    if source.len() > SOURCE_BYTES_MAX {
        return Err("vector source exceeds asset size limit".to_owned());
    }
    match format {
        SVG => check_svg(source),
        PDF => check_pdf(source),
        _ => Err("unknown vector pixel format".to_owned()),
    }
}

/// Check PDF framing without interpreting objects or decompressing embedded streams.
fn check_pdf(source: &[u8]) -> Result<(), String> {
    let header = matches!(
        source.strip_prefix(b"%PDF-"),
        Some([b'1' | b'2', b'.', b'0'..=b'9', b'\r' | b'\n', ..])
    );
    if !header || !source.trim_ascii_end().ends_with(b"%%EOF") {
        return Err("invalid PDF header or missing EOF marker".to_owned());
    }
    Ok(())
}

/// Check one balanced SVG root. Never resolve external resources or expand entities.
fn check_svg(source: &[u8]) -> Result<(), String> {
    let text = std::str::from_utf8(source).map_err(|_| "SVG is not UTF-8".to_owned())?;
    let mut reader = Reader::from_str(text);
    reader.config_mut().enable_all_checks(true);
    reader.config_mut().expand_empty_elements = true;
    let mut depth = 0_usize;
    let mut found_root = false;

    // Even an expanded empty tag consumes more bytes than events.
    for _ in 0..=source.len() {
        match reader
            .read_event()
            .map_err(|_| "invalid SVG XML".to_owned())?
        {
            Event::Start(tag) => {
                if depth == 0 && (found_root || tag.local_name().as_ref() != "svg") {
                    return Err("expected one SVG root".to_owned());
                }
                found_root = true;
                depth += 1;
                if depth > SVG_DEPTH_MAX {
                    return Err("SVG nesting limit exceeded".to_owned());
                }
                if tag
                    .attributes()
                    .enumerate()
                    .any(|(index, attribute)| index >= ATTRIBUTES_MAX || attribute.is_err())
                {
                    return Err("invalid or excessive SVG attributes".to_owned());
                }
            }
            Event::End(_) => {
                depth = depth.checked_sub(1).ok_or("unexpected SVG end tag")?;
            }
            Event::Eof if found_root && depth == 0 => return Ok(()),
            Event::Eof => return Err("incomplete SVG".to_owned()),
            Event::DocType(dtd) if dtd.contains('[') => {
                return Err("SVG internal DTD subsets are unsupported".to_owned());
            }
            Event::Text(value) if depth == 0 && !value.trim().is_empty() => {
                return Err("unexpected text outside SVG".to_owned());
            }
            Event::CData(_) | Event::GeneralRef(_) if depth == 0 => {
                return Err("unexpected content outside SVG".to_owned());
            }
            _ => {}
        }
    }
    Err("SVG event limit exceeded".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_raw_pdf_and_small_svg_with_scale_free_headers() {
        let pdf = b"%PDF-1.7\r\n%\xfe\xff\n%%EOF\n".as_slice();
        let svg = b"<svg/>".as_slice();
        for (name, source, pixel_format) in [("mark.pdf", pdf, b" FDP"), ("mark.svg", svg, b" GVS")]
        {
            let csi = prepare(source, pixel_format == b" FDP", name).unwrap();
            verify(&csi).unwrap();
            assert_eq!(&csi[8..12], &4_u32.to_le_bytes());
            assert_eq!(&csi[12..24], &[0; 12]);
            assert_eq!(&csi[24..28], pixel_format);
            assert_eq!(&csi[36..38], &9_u16.to_le_bytes());
            assert_eq!(&csi[40..40 + name.len()], name.as_bytes());
            assert_eq!(read_u32_be_to_le(&csi, 168).unwrap(), 28);
            assert_eq!(&csi[212..216], b"DWAR");
            assert_eq!(dwar_payload(&csi).unwrap(), (source, false));
            for end in 0..csi.len() {
                assert!(verify(&csi[..end]).is_err());
            }
        }
    }

    #[test]
    fn compresses_svg_without_rewriting_xml_and_detects_damage() {
        let path = r#"<path d="M0 0L10 10"/>"#.repeat(200);
        let svg = format!(r#"<?xml version="1.0"?><!-- image --><svg>{path}</svg>"#);
        let mut csi = prepare(svg.as_bytes(), false, "art.svg").unwrap();
        verify(&csi).unwrap();
        let (payload, compressed) = dwar_payload(&csi).unwrap();
        assert!(compressed);
        assert!(payload.len() < svg.len());
        let mut decoded = Vec::new();
        lzfse_rust::decode_bytes(payload, &mut decoded).unwrap();
        assert_eq!(decoded, svg.as_bytes());
        let start = csi.len() - payload.len();
        csi[start] ^= 1;
        assert!(verify(&csi).is_err());
    }

    #[test]
    fn rejects_bad_sources_and_inconsistent_metadata() {
        for source in [
            "",
            "<html><svg/></html>",
            "<svg/><svg/>",
            "<svg><g></svg>",
            "<svg>",
            "<svg broken/>",
            "<!DOCTYPE svg [<!ENTITY x 'value'>]><svg>&x;</svg>",
            "<svg/>extra",
        ] {
            assert!(prepare(source.as_bytes(), false, "mark.svg").is_err());
        }
        let deep = format!(
            "<svg>{}{}</svg>",
            "<g>".repeat(SVG_DEPTH_MAX),
            "</g>".repeat(SVG_DEPTH_MAX)
        );
        assert!(prepare(deep.as_bytes(), false, "deep.svg").is_err());
        assert!(prepare(b"%PDF-1.3\n", true, "missing.pdf").is_err());
        assert!(prepare(b"<svg/>", true, "mismatch.pdf").is_err());
        let csi = prepare(b"<svg/>", false, "art.svg").unwrap();
        for offset in [
            0, 4, 8, 12, 20, 24, 28, 36, 168, 172, 180, 184, 212, 216, 220, 224,
        ] {
            let mut damaged = csi.clone();
            damaged[offset] ^= 1;
            assert!(verify(&damaged).is_err(), "offset {offset}");
        }
    }
}
