//! Inspect the keys and records actually emitted by actool, including when no
//! platform rasterizer is available.
use super::{ParsedBom, dwar_payload, jpeg, read_u16_le, read_u32_be_to_le, validate_car_bytes};
use crate::actool::{VectorRasterizer, run_actool};
use crate::png_codec::{ColorSpaceHint, RgbaImage, encode_png};
use std::fs;
use std::path::Path;
use tempfile::TempDir;

fn compile(dir: &Path, raster: Option<VectorRasterizer<'_>>) -> Vec<u8> {
    let args = [
        "--compile".to_owned(),
        dir.join("out").display().to_string(),
        dir.join("Images.xcassets").display().to_string(),
    ];
    let mut err = Vec::new();
    let code = run_actool(&args, raster, &mut Vec::new(), &mut err);
    assert_eq!(code, 0, "{}", String::from_utf8_lossy(&err));
    let bytes = fs::read(dir.join("out/Assets.car")).unwrap();
    validate_car_bytes(&bytes).unwrap();
    bytes
}

fn rows(car: &[u8]) -> Vec<([u16; 9], &[u8])> {
    let bom = ParsedBom::parse(car).unwrap();
    bom.leaves("RENDITIONS")
        .unwrap()
        .into_iter()
        .map(|(k, v)| {
            let key = bom.block(k).unwrap();
            let fields = std::array::from_fn(|i| read_u16_le(key, i * 2).unwrap());
            (fields, bom.block(v).unwrap())
        })
        .collect()
}

#[test]
fn mixed_formats_share_a_facet_and_keep_their_lookup_traits() {
    let dir = TempDir::new().unwrap();
    let set = dir.path().join("Images.xcassets/Photo.imageset");
    fs::create_dir_all(&set).unwrap();
    let jpg = jpeg::sample();
    let svg = b"<svg/>";
    fs::write(set.join("photo.JPEG"), &jpg).unwrap();
    fs::write(set.join("night.svg"), svg).unwrap();
    fs::write(set.join("Contents.json"), r#"{
      "properties":{"template-rendering-intent":"template"},
      "images":[{"idiom":"ipad","filename":"photo.JPEG","scale":"2x"},
        {"idiom":"ipad","filename":"night.svg","appearances":[{"appearance":"luminosity","value":"dark"}]}]
    }"#).unwrap();
    let car = compile(dir.path(), None);
    assert_eq!(car, compile(dir.path(), None));
    let summary = validate_car_bytes(&car).unwrap();
    assert_eq!((summary.facets, summary.renditions), (1, 2));
    let records = rows(&car);
    let (day, day_csi) = records[0];
    let (night, night_csi) = records[1];
    assert_eq!(day, [0, 0, 2, 2, 0, 0, day[6], 85, 181]);
    assert_eq!(night, [1, 0, 1, 2, 0, 0, day[6], 85, 42]);
    assert_eq!(read_u32_be_to_le(day_csi, 8).unwrap(), 8);
    assert_eq!(dwar_payload(day_csi).unwrap(), (jpg.as_slice(), false));
    assert_eq!(dwar_payload(night_csi).unwrap(), (svg.as_slice(), false));
    assert_eq!(fs::read(dir.path().join("out/Photo@2x.jpeg")).unwrap(), jpg);
    let mut broken = car.clone();
    let at = broken.windows(4).position(|b| b == b"DWAR").unwrap();
    broken[at + 8] ^= 1;
    assert!(validate_car_bytes(&broken).is_err());
}

#[test]
fn pdf_source_key_never_overwrites_the_bitmap_fallback() {
    let dir = TempDir::new().unwrap();
    let set = dir.path().join("Images.xcassets/Map.imageset");
    fs::create_dir_all(&set).unwrap();
    let pdf = b"%PDF-1.4\n%%EOF\n";
    fs::write(set.join("map.pdf"), pdf).unwrap();
    let png = encode_png(&RgbaImage {
        width: 16,
        height: 16,
        rgba: [0, 0, 0, 255].repeat(256),
        color_space: ColorSpaceHint::Srgb,
    })
    .unwrap();
    let raster = |_: &Path, dst: &Path, _: u8| fs::write(dst, &png).is_ok();
    for (preserve, scale, part, flags) in [(true, 1, 42, 0x104), (false, 0, 181, 4)] {
        let catalog = serde_json::json!({
            "properties":{"preserves-vector-representation":preserve, "template-rendering-intent":"original"},
            "images":[{"filename":"map.pdf","scale":"1x"}]
        });
        fs::write(set.join("Contents.json"), catalog.to_string()).unwrap();
        let car = compile(dir.path(), Some(&raster));
        let records = rows(&car);
        assert_eq!(records.len(), 2);
        let (key, source) = records[0];
        assert_eq!((key[2], key[8]), (scale, part));
        assert_eq!(dwar_payload(source).unwrap(), (pdf.as_slice(), false));
        let (bitmap, fallback) = records[1];
        assert_eq!((bitmap[2], bitmap[6], bitmap[8]), (1, key[6], 181));
        assert_eq!(read_u32_be_to_le(fallback, 8).unwrap(), flags);
        assert!(fallback.windows(4).any(|b| b == b"MLEC"));
    }
}
