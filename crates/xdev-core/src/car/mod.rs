//! Pure-Rust Apple `BOMStore` and `CoreUI` (`Assets.car`) compiler and structural validator.
//!
//! Binary structures follow the Apple `BOMStore` / `CoreUI` `Assets.car` format verified against
//! Xcode `actool` fixtures and structural validation documented in `joshuaswarren/omarchy-apple-dev`
//! (MIT). Built strictly under `#![forbid(unsafe_code)]` with zero external native libraries.

pub(crate) mod jpeg;
pub(crate) mod vector;

use std::collections::{BTreeMap, BTreeSet};

use sha2::{Digest as _, Sha256};

use crate::png_codec::{ColorSpaceHint, RgbaImage, rgba_to_premultiplied_bgra};

const KEYFORMAT_ATTRS: [u32; 9] = [7, 13, 12, 15, 16, 9, 17, 1, 2];
const CARHEADER_LEN: usize = 436;
const EXTENDED_METADATA_LEN: usize = 1_028;
const BITMAPKEYS_TREE_BLOCK_SIZE: usize = 1_024;
const STANDARD_TREE_BLOCK_SIZE: usize = 4_096;
const CSI_HEADER_LEN: usize = 184;
const CSI_NAME_LEN: usize = 128;
const MAX_ROWS_PER_CHUNK: usize = 256;

const LOOK_DEFAULT: u16 = 85;
const PART_VECTOR_SOURCE: u16 = 42;
const PART_IMAGE: u16 = 181;
const PART_COLOR: u16 = 217;
const PART_MSIS: u16 = 218;
const PART_APP_ICON: u16 = 220;

const CSI_LAYOUT_BITMAP: u16 = 12;
const CSI_LAYOUT_COLOR: u16 = 1009;
const CSI_LAYOUT_MSIS: u16 = 1010;

pub(crate) const CSI_FLAG_TEMPLATE: u32 = 0x08;
pub(crate) const CSI_FLAG_AUTOMATIC: u32 = 0x10;
pub(crate) const CSI_FLAG_FROM_VECTOR: u32 = 0x04;
pub(crate) const CSI_FLAG_PRESERVED: u32 = 0x100;
const PIXFMT_ARGB: u32 = 0x4152_4742;

const TVL_PART_INFO: u32 = 1001;
const TVL_SLICE_RECT: u32 = 1003;
const TVL_OPACITY: u32 = 1004;
const TVL_EXIF_ORIENTATION: u32 = 1006;
const TVL_ROW_BYTES: u32 = 1007;

/// Compilation metadata stamped into `CARHEADER` and `EXTENDED_METADATA`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CarCompileOptions {
    /// Target platform flag passed to `actool` (for example `iphoneos` or `iphonesimulator`).
    pub platform: String,
    /// Minimum deployment target version (for example `17.0`).
    pub deployment_target: String,
}

impl Default for CarCompileOptions {
    fn default() -> Self {
        Self {
            platform: "iphoneos".to_owned(),
            deployment_target: "17.0".to_owned(),
        }
    }
}

/// Appearance variant token matching `APPEARANCEKEYS` in `CoreUI`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
#[repr(u16)]
pub enum CarAppearance {
    /// Any / unspecified appearance (`UIAppearanceAny` = `0`).
    #[default]
    Any = 0,
    /// Dark appearance (`UIAppearanceDark` = `1`).
    Dark = 1,
    /// Light appearance (`UIAppearanceLight` = `4`).
    Light = 4,
    /// Tinted app icon appearance (`ISAppearanceTintable` = `10`).
    Tinted = 10,
}

/// Device idiom token in `KEYFORMAT` attribute `15`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
#[repr(u16)]
pub enum CarIdiom {
    /// Universal idiom (`0`).
    #[default]
    Universal = 0,
    /// iPhone idiom (`1`).
    Phone = 1,
    /// iPad idiom (`2`).
    Pad = 2,
    /// Apple TV idiom (`3`).
    Tv = 3,
    /// `CarPlay` idiom (`4`).
    Car = 4,
    /// Apple Watch idiom (`5`).
    Watch = 5,
    /// App Store / Marketing icon idiom (`6`).
    Marketing = 6,
    /// macOS idiom (`7`).
    Mac = 7,
    /// visionOS idiom (`8`).
    Vision = 8,
}

/// `CoreUI` color space code for `RLOC` color renditions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u32)]
pub enum CarColorSpace {
    /// Standard sRGB (`1`).
    #[default]
    Srgb = 1,
    /// Grayscale gamma 2.2 (`2`).
    GrayGamma22 = 2,
    /// Display P3 wide gamut (`3`).
    DisplayP3 = 3,
    /// Extended range sRGB (`4`).
    ExtendedSrgb = 4,
    /// Extended linear sRGB (`5`).
    ExtendedLinearSrgb = 5,
    /// Extended range grayscale (`6`).
    ExtendedGray = 6,
}

/// One color rendition inside a `.colorset`.
#[derive(Debug, Clone, PartialEq)]
pub struct CarColorRendition {
    /// Appearance token (`Any`, `Dark`, `Light`).
    pub appearance: CarAppearance,
    /// Target device idiom.
    pub idiom: CarIdiom,
    /// Color space identifier.
    pub color_space: CarColorSpace,
    /// Floating-point components (`[r, g, b, a]` or `[white, a]`).
    pub components: Vec<f64>,
    /// Optional dynamic system color reference (for example `"labelColor"`).
    pub system_reference: Option<String>,
}

/// One scale, appearance and device variant of a named image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CarImageRendition {
    /// Appearance token.
    pub appearance: CarAppearance,
    /// Target device idiom.
    pub idiom: CarIdiom,
    /// Key scale, including zero for a PDF without vector scaling.
    pub scale: u16,
    /// Decoded pixels or an original source wrapped in a CSI record.
    pub content: CarImageContent,
}

/// Image payloads emitted by the asset catalog compiler.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CarImageContent {
    /// Raster image or vector fallback, encoded in bitmap strips.
    Bitmap {
        /// Filename stored in the CSI header.
        name: String,
        /// Template intent and vector rasterization flags.
        flags: u32,
        /// Straight RGBA8 pixels.
        image: RgbaImage,
    },
    /// Original JPEG, SVG or PDF bytes and metadata.
    Source(CarSource),
}

/// A validated source rendition. Its lookup slot can differ from the bitmap slot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CarSource {
    csi: Vec<u8>,
    part: u16,
}

impl CarImageRendition {
    pub(crate) fn source(
        appearance: CarAppearance,
        idiom: CarIdiom,
        scale: u16,
        vector_slot: bool,
        csi: Vec<u8>,
    ) -> Self {
        let part = if vector_slot {
            PART_VECTOR_SOURCE
        } else {
            PART_IMAGE
        };
        Self {
            appearance,
            idiom,
            scale,
            content: CarImageContent::Source(CarSource { csi, part }),
        }
    }
}

/// One icon slot rendition inside an `.appiconset`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CarAppIconEntry {
    /// Source filename stored in the `CSI` name field.
    pub rendition_name: String,
    /// Appearance token (`Any`, `Dark`, `Tinted`).
    pub appearance: CarAppearance,
    /// Target device idiom (`Phone`, `Pad`, `Marketing`, etc.).
    pub idiom: CarIdiom,
    /// Scale factor (`1`, `2`, or `3`).
    pub scale: u16,
    /// Point width from `Contents.json` `size`.
    pub point_width: u32,
    /// Point height from `Contents.json` `size`.
    pub point_height: u32,
    /// Straight RGBA8 image payload.
    pub image: RgbaImage,
}

/// Logical asset entry compiled into `Assets.car`.
#[derive(Debug, Clone, PartialEq)]
pub enum CarAsset {
    /// Named color asset (`.colorset`).
    Color {
        /// Asset name (including optional namespace prefix).
        name: String,
        /// Color renditions.
        renditions: Vec<CarColorRendition>,
    },
    /// Named image asset (`.imageset`).
    Image {
        /// Asset name (including optional namespace prefix).
        name: String,
        /// Bitmap renditions across scales, idioms, and appearances.
        renditions: Vec<CarImageRendition>,
    },
    /// App icon asset (`.appiconset`).
    AppIcon {
        /// Icon set name (for example `AppIcon`).
        name: String,
        /// Expanded icon size/idiom/appearance entries.
        entries: Vec<CarAppIconEntry>,
    },
}

/// Output of compiling assets into an `Assets.car` byte buffer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompiledCar {
    /// Serialized `BOMStore` (`Assets.car`) bytes.
    pub bytes: Vec<u8>,
    /// Number of renditions stored in `RENDITIONS`.
    pub rendition_count: u32,
    /// Number of named facets stored in `FACETKEYS`.
    pub facet_count: u32,
}

/// Summary returned by [`validate_car_bytes`] on a structurally valid `Assets.car`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CarSummary {
    /// Count of entries in `RENDITIONS`.
    pub renditions: u32,
    /// Count of entries in `FACETKEYS`.
    pub facets: u32,
    /// Count of entries in `BITMAPKEYS`.
    pub bitmap_keys: u32,
}

#[derive(Debug, Clone)]
struct PreparedRendition {
    key: [u16; 9],
    key_bytes: [u8; 18],
    csi_bytes: Vec<u8>,
}

#[derive(Debug, Default)]
struct BomStoreBuilder {
    data: Vec<u8>,
    blocks: Vec<(u32, u32)>,
    vars: BTreeMap<String, u32>,
}

impl BomStoreBuilder {
    fn new() -> Self {
        Self {
            data: vec![0u8; 512],
            blocks: vec![(0, 0)],
            vars: BTreeMap::new(),
        }
    }

    fn alloc_block(&mut self, bytes: &[u8]) -> Result<u32, String> {
        let pad = (16 - (self.data.len() % 16)) % 16;
        self.data.extend(std::iter::repeat_n(0u8, pad));
        let off = u32::try_from(self.data.len()).map_err(|_| "BOM offset overflow".to_owned())?;
        let len = u32::try_from(bytes.len()).map_err(|_| "BOM length overflow".to_owned())?;
        self.data.extend_from_slice(bytes);
        self.blocks.push((off, len));
        u32::try_from(self.blocks.len() - 1).map_err(|_| "BOM block count overflow".to_owned())
    }

    fn resolve_fixed_key_size(&self, entries: &[(u32, u32)], mode: u8) -> Result<u32, String> {
        if mode != 0 || entries.is_empty() {
            return Ok(0);
        }
        let mut first_len: Option<u32> = None;
        for &(_, key_blk) in entries {
            let idx =
                usize::try_from(key_blk).map_err(|_| "BOM key block index overflow".to_owned())?;
            let &(_, len) = self
                .blocks
                .get(idx)
                .ok_or_else(|| format!("BOM key block index {key_blk} out of bounds"))?;
            if len == 0 {
                return Ok(u32::MAX);
            }
            match first_len {
                None => first_len = Some(len),
                Some(expected) if expected != len => return Ok(u32::MAX),
                Some(_) => {}
            }
        }
        Ok(first_len.unwrap_or(0))
    }

    fn write_inline_fixed_keys(
        &self,
        node: &mut [u8],
        entries: &[(u32, u32)],
        key_len: usize,
    ) -> Result<(), String> {
        let inline_start = 12usize
            .checked_add(
                entries
                    .len()
                    .checked_mul(8)
                    .ok_or_else(|| "BOM tree index overflow".to_owned())?,
            )
            .and_then(|v| v.checked_add(4))
            .ok_or_else(|| "BOM inline key offset overflow".to_owned())?;
        for (idx, &(_, key_blk)) in entries.iter().enumerate() {
            let blk_idx =
                usize::try_from(key_blk).map_err(|_| "BOM key block index overflow".to_owned())?;
            let &(off, len) = self
                .blocks
                .get(blk_idx)
                .ok_or_else(|| format!("BOM key block index {key_blk} out of bounds"))?;
            if usize::try_from(len).ok() != Some(key_len) {
                return Err(format!("BOM fixed key length mismatch for block {key_blk}"));
            }
            let off_usize =
                usize::try_from(off).map_err(|_| "BOM key offset overflow".to_owned())?;
            let src = self
                .data
                .get(off_usize..off_usize + key_len)
                .ok_or_else(|| "BOM key block slice out of bounds".to_owned())?;
            let dst_start = inline_start + idx * key_len;
            let dst = node
                .get_mut(dst_start..dst_start + key_len)
                .ok_or_else(|| "BOM inline key slot out of bounds".to_owned())?;
            dst.copy_from_slice(src);
        }
        Ok(())
    }

    fn alloc_tree(
        &mut self,
        var_name: &str,
        entries: &[(u32, u32)],
        block_size: usize,
        mode: u8,
    ) -> Result<(), String> {
        let fixed_key_size = self.resolve_fixed_key_size(entries, mode)?;
        let required = 12usize
            .saturating_add(entries.len().saturating_mul(8))
            .saturating_add(4);
        let actual_bsz = block_size.max(required.div_ceil(block_size).max(1) * block_size);
        let inline_key_len = (mode == 0 && fixed_key_size > 0 && fixed_key_size != u32::MAX)
            .then(|| {
                usize::try_from(fixed_key_size).map_err(|_| "BOM key size overflow".to_owned())
            })
            .transpose()?;
        let total_node_len = match inline_key_len {
            Some(klen) => entries
                .len()
                .checked_mul(klen)
                .and_then(|tail| actual_bsz.checked_add(tail))
                .ok_or_else(|| "BOM tree node size overflow".to_owned())?,
            None => actual_bsz,
        };
        let mut node = vec![0u8; total_node_len];
        write_bytes_at(&mut node, 0, &1u16.to_be_bytes());
        let count_u16 = u16::try_from(entries.len())
            .map_err(|_| "BOM tree exceeds 65535 entries".to_owned())?;
        write_bytes_at(&mut node, 2, &count_u16.to_be_bytes());
        for (idx, &(val_blk, key_or_blk)) in entries.iter().enumerate() {
            let base = 12 + idx * 8;
            write_bytes_at(&mut node, base, &val_blk.to_be_bytes());
            write_bytes_at(&mut node, base + 4, &key_or_blk.to_be_bytes());
        }
        if let Some(klen) = inline_key_len {
            self.write_inline_fixed_keys(&mut node, entries, klen)?;
        }
        let root_idx = self.alloc_block(&node)?;

        let mut hdr = Vec::with_capacity(29);
        hdr.extend_from_slice(b"tree");
        hdr.extend_from_slice(&1u32.to_be_bytes());
        hdr.extend_from_slice(&root_idx.to_be_bytes());
        let bsz_u32 =
            u32::try_from(actual_bsz).map_err(|_| "tree block size overflow".to_owned())?;
        hdr.extend_from_slice(&bsz_u32.to_be_bytes());
        let cnt_u32 = u32::try_from(entries.len()).map_err(|_| "tree count overflow".to_owned())?;
        hdr.extend_from_slice(&cnt_u32.to_be_bytes());
        hdr.push(mode);
        hdr.extend_from_slice(&fixed_key_size.to_be_bytes());
        hdr.extend_from_slice(&0u32.to_be_bytes());

        let tree_idx = self.alloc_block(&hdr)?;
        self.vars.insert(var_name.to_owned(), tree_idx);
        Ok(())
    }

    fn finalize(mut self) -> Result<Vec<u8>, String> {
        let pad_v = (16 - (self.data.len() % 16)) % 16;
        self.data.extend(std::iter::repeat_n(0u8, pad_v));
        let vars_off =
            u32::try_from(self.data.len()).map_err(|_| "BOM vars offset overflow".to_owned())?;
        let var_count =
            u32::try_from(self.vars.len()).map_err(|_| "BOM vars count overflow".to_owned())?;
        self.data.extend_from_slice(&var_count.to_be_bytes());
        for (name, blk_idx) in &self.vars {
            self.data.extend_from_slice(&blk_idx.to_be_bytes());
            let nlen = u8::try_from(name.len())
                .map_err(|_| format!("BOM variable name too long: {name}"))?;
            self.data.push(nlen);
            self.data.extend_from_slice(name.as_bytes());
        }
        let vars_len = u32::try_from(self.data.len())
            .ok()
            .and_then(|end| end.checked_sub(vars_off))
            .ok_or_else(|| "BOM vars length overflow".to_owned())?;

        let pad_i = (16 - (self.data.len() % 16)) % 16;
        self.data.extend(std::iter::repeat_n(0u8, pad_i));
        let idx_off =
            u32::try_from(self.data.len()).map_err(|_| "BOM index offset overflow".to_owned())?;
        let table_slots = self.blocks.len().max(1).div_ceil(256) * 256;
        let slots_u32 =
            u32::try_from(table_slots).map_err(|_| "BOM index slots overflow".to_owned())?;
        self.data.extend_from_slice(&slots_u32.to_be_bytes());
        for &(off, len) in &self.blocks {
            self.data.extend_from_slice(&off.to_be_bytes());
            self.data.extend_from_slice(&len.to_be_bytes());
        }
        let unused = table_slots.saturating_sub(self.blocks.len());
        self.data.extend(std::iter::repeat_n(0u8, unused * 8 + 20));
        let idx_len = u32::try_from(self.data.len())
            .ok()
            .and_then(|end| end.checked_sub(idx_off))
            .ok_or_else(|| "BOM index length overflow".to_owned())?;

        let non_empty_blocks = u32::try_from(self.blocks.len().saturating_sub(1))
            .map_err(|_| "BOM non-empty block overflow".to_owned())?;
        write_bytes_at(&mut self.data, 0, b"BOMStore");
        write_bytes_at(&mut self.data, 8, &1u32.to_be_bytes());
        write_bytes_at(&mut self.data, 12, &non_empty_blocks.to_be_bytes());
        write_bytes_at(&mut self.data, 16, &idx_off.to_be_bytes());
        write_bytes_at(&mut self.data, 20, &idx_len.to_be_bytes());
        write_bytes_at(&mut self.data, 24, &vars_off.to_be_bytes());
        write_bytes_at(&mut self.data, 28, &vars_len.to_be_bytes());
        Ok(self.data)
    }
}

/// Compiles asset catalog items into a `CoreUI` `Assets.car` binary archive.
///
/// # Errors
///
/// Returns an error string on oversized dimensions or invalid rendition metadata.
pub fn compile_car(assets: &[CarAsset], opts: &CarCompileOptions) -> Result<CompiledCar, String> {
    if assets.len() > usize::from(u16::MAX) {
        return Err("too many assets for nonzero 16-bit identifiers".to_owned());
    }
    let mut used_ids = BTreeSet::new();
    let mut facets: BTreeMap<String, (u16, u16)> = BTreeMap::new();
    let mut renditions_by_key: BTreeMap<[u8; 18], PreparedRendition> = BTreeMap::new();
    let mut appearances_used: BTreeSet<CarAppearance> = BTreeSet::from([CarAppearance::Any]);

    for asset in assets {
        let name = asset_name(asset);
        let ident = assign_identifier(name, &mut used_ids);
        // Every key includes this fresh identifier, so the first rendition must grow the map.
        let before = renditions_by_key.len();
        let facet_part = match asset {
            CarAsset::Color { renditions, .. } => {
                collect_color_renditions(
                    name,
                    ident,
                    renditions,
                    &mut renditions_by_key,
                    &mut appearances_used,
                );
                PART_COLOR
            }
            CarAsset::Image { renditions, .. } => {
                collect_image_renditions(
                    ident,
                    renditions,
                    &mut renditions_by_key,
                    &mut appearances_used,
                )?;
                PART_IMAGE
            }
            CarAsset::AppIcon {
                name: icon_name,
                entries,
            } => {
                collect_appicon_renditions(
                    icon_name,
                    ident,
                    entries,
                    &mut renditions_by_key,
                    &mut appearances_used,
                )?;
                PART_APP_ICON
            }
        };
        if renditions_by_key.len() > before {
            facets.insert(name.to_owned(), (facet_part, ident));
        }
    }

    let rendition_count = u32::try_from(renditions_by_key.len())
        .map_err(|_| "rendition count overflow".to_owned())?;
    let bytes = write_car_bom(
        renditions_by_key.into_values(),
        &facets,
        &appearances_used,
        opts,
    )?;
    let facet_count = u32::try_from(facets.len()).map_err(|_| "facet count overflow".to_owned())?;
    Ok(CompiledCar {
        bytes,
        rendition_count,
        facet_count,
    })
}

fn asset_name(asset: &CarAsset) -> &str {
    match asset {
        CarAsset::Color { name, .. }
        | CarAsset::Image { name, .. }
        | CarAsset::AppIcon { name, .. } => name,
    }
}

fn assign_identifier(name: &str, used: &mut BTreeSet<u16>) -> u16 {
    let mut hasher = Sha256::new();
    hasher.update(name.as_bytes());
    let digest = hasher.finalize();
    let seed = digest
        .as_slice()
        .first_chunk::<2>()
        .copied()
        .map_or(1, u16::from_le_bytes)
        .max(1);
    let mut candidate = seed;
    while !used.insert(candidate) {
        candidate = if candidate == u16::MAX {
            1
        } else {
            candidate + 1
        };
    }
    candidate
}

fn encode_rendition_key(
    appearance: CarAppearance,
    scale: u16,
    idiom: CarIdiom,
    dimension1: u16,
    ident: u16,
    part: u16,
) -> ([u16; 9], [u8; 18]) {
    let key = [
        appearance as u16,
        0,
        scale,
        idiom as u16,
        0,
        dimension1,
        ident,
        LOOK_DEFAULT,
        part,
    ];
    let mut bytes = [0u8; 18];
    for (idx, &val) in key.iter().enumerate() {
        if let Some(slot) = bytes.get_mut(idx * 2..idx * 2 + 2) {
            slot.copy_from_slice(&val.to_le_bytes());
        }
    }
    (key, bytes)
}

fn collect_color_renditions(
    name: &str,
    ident: u16,
    renditions: &[CarColorRendition],
    out: &mut BTreeMap<[u8; 18], PreparedRendition>,
    appearances_used: &mut BTreeSet<CarAppearance>,
) {
    for color in renditions {
        if color.components.is_empty() && color.system_reference.is_none() {
            continue;
        }
        appearances_used.insert(color.appearance);
        let (key, key_bytes) =
            encode_rendition_key(color.appearance, 1, color.idiom, 0, ident, PART_COLOR);
        let body = build_color_body(color);
        let tvls = build_simple_tvls(0.0);
        let csi_bytes = build_csi_record(&CsiHeaderSpec {
            name,
            flags: 0,
            width: 0,
            height: 0,
            scale_factor: 0,
            pixel_format: 0,
            color_space_id: 0,
            layout: CSI_LAYOUT_COLOR,
            tvls: &tvls,
            body: &body,
        });
        out.insert(
            key_bytes,
            PreparedRendition {
                key,
                key_bytes,
                csi_bytes,
            },
        );
    }
}

fn collect_image_renditions(
    ident: u16,
    renditions: &[CarImageRendition],
    out: &mut BTreeMap<[u8; 18], PreparedRendition>,
    appearances_used: &mut BTreeSet<CarAppearance>,
) -> Result<(), String> {
    for rendition in renditions {
        let CarImageRendition {
            appearance,
            idiom,
            scale,
            content,
        } = rendition;
        appearances_used.insert(*appearance);
        let (part, scale, csi_bytes) = match content {
            CarImageContent::Bitmap { name, flags, image } => (
                PART_IMAGE,
                (*scale).max(1),
                build_bitmap_csi(name, image, *scale, *flags)?,
            ),
            CarImageContent::Source(source) => (source.part, *scale, source.csi.clone()),
        };
        let (key, key_bytes) = encode_rendition_key(*appearance, scale, *idiom, 0, ident, part);
        out.insert(
            key_bytes,
            PreparedRendition {
                key,
                key_bytes,
                csi_bytes,
            },
        );
    }
    Ok(())
}

fn collect_appicon_renditions(
    icon_name: &str,
    ident: u16,
    entries: &[CarAppIconEntry],
    out: &mut BTreeMap<[u8; 18], PreparedRendition>,
    appearances_used: &mut BTreeSet<CarAppearance>,
) -> Result<(), String> {
    let mut by_idiom: BTreeMap<CarIdiom, Vec<&CarAppIconEntry>> = BTreeMap::new();
    for entry in entries {
        by_idiom.entry(entry.idiom).or_default().push(entry);
    }
    for (idiom, group) in by_idiom {
        let mut sizes: Vec<(u32, u32)> = Vec::new();
        for entry in &group {
            let sz = (entry.point_width, entry.point_height);
            if !sizes.contains(&sz) {
                sizes.push(sz);
            }
        }
        if sizes.is_empty() {
            continue;
        }
        let msis_body = build_msis_body(&sizes);
        let msis_tvls = build_simple_tvls(0.0);
        let (msis_key, msis_key_bytes) =
            encode_rendition_key(CarAppearance::Any, 1, idiom, 0, ident, PART_MSIS);
        let msis_csi = build_csi_record(&CsiHeaderSpec {
            name: icon_name,
            flags: 0,
            width: 0,
            height: 0,
            scale_factor: 0,
            pixel_format: 0,
            color_space_id: 0,
            layout: CSI_LAYOUT_MSIS,
            tvls: &msis_tvls,
            body: &msis_body,
        });
        out.insert(
            msis_key_bytes,
            PreparedRendition {
                key: msis_key,
                key_bytes: msis_key_bytes,
                csi_bytes: msis_csi,
            },
        );

        for entry in group {
            appearances_used.insert(entry.appearance);
            let dim1 = sizes
                .iter()
                .position(|&s| s == (entry.point_width, entry.point_height))
                .and_then(|pos| u16::try_from(pos + 1).ok())
                .unwrap_or(1);
            let scale = entry.scale.max(1);
            let (key, key_bytes) = encode_rendition_key(
                entry.appearance,
                scale,
                entry.idiom,
                dim1,
                ident,
                PART_APP_ICON,
            );
            let csi_bytes = build_bitmap_csi(&entry.rendition_name, &entry.image, scale, 0)?;
            out.insert(
                key_bytes,
                PreparedRendition {
                    key,
                    key_bytes,
                    csi_bytes,
                },
            );
        }
    }
    Ok(())
}

fn write_car_bom(
    renditions: impl ExactSizeIterator<Item = PreparedRendition>,
    facets: &BTreeMap<String, (u16, u16)>,
    appearances_used: &BTreeSet<CarAppearance>,
    opts: &CarCompileOptions,
) -> Result<Vec<u8>, String> {
    let mut bom = BomStoreBuilder::new();
    let rendition_cnt_u32 =
        u32::try_from(renditions.len()).map_err(|_| "rendition count overflow".to_owned())?;
    let header_blk = bom.alloc_block(&build_car_header(rendition_cnt_u32))?;
    bom.vars.insert("CARHEADER".to_owned(), header_blk);

    let mut rend_entries = Vec::with_capacity(renditions.len());
    let mut bitmap_masks: BTreeMap<u16, [u32; 9]> = BTreeMap::new();
    for rend in renditions {
        let key_blk = bom.alloc_block(&rend.key_bytes)?;
        let val_blk = bom.alloc_block(&rend.csi_bytes)?;
        rend_entries.push((val_blk, key_blk));
        let mask_row = bitmap_masks.entry(rend.key[6]).or_insert([0u32; 9]);
        for (slot, &token) in rend.key.iter().enumerate() {
            if token < 32
                && let Some(word) = mask_row.get_mut(slot)
            {
                *word |= 1u32 << token;
            }
        }
    }
    bom.alloc_tree("RENDITIONS", &rend_entries, STANDARD_TREE_BLOCK_SIZE, 0)?;

    let mut facet_entries = Vec::with_capacity(facets.len());
    for (name, &(part, ident)) in facets {
        let key_blk = bom.alloc_block(name.as_bytes())?;
        let val_blk = bom.alloc_block(&build_facet_value(part, ident))?;
        facet_entries.push((val_blk, key_blk));
    }
    bom.alloc_tree("FACETKEYS", &facet_entries, STANDARD_TREE_BLOCK_SIZE, 0)?;

    let app_rows = build_sorted_appearance_rows(appearances_used);
    let mut app_entries = Vec::with_capacity(app_rows.len());
    for (app_name, token) in app_rows {
        let key_blk = bom.alloc_block(app_name.as_bytes())?;
        let val_blk = bom.alloc_block(&token.to_le_bytes())?;
        app_entries.push((val_blk, key_blk));
    }
    bom.alloc_tree("APPEARANCEKEYS", &app_entries, STANDARD_TREE_BLOCK_SIZE, 0)?;

    let keyfmt_blk = bom.alloc_block(&build_key_format_block())?;
    bom.vars.insert("KEYFORMAT".to_owned(), keyfmt_blk);

    let ext_blk = bom.alloc_block(&build_extended_metadata(opts))?;
    bom.vars.insert("EXTENDED_METADATA".to_owned(), ext_blk);

    let mut bmp_entries = Vec::with_capacity(bitmap_masks.len());
    for (ident, masks) in bitmap_masks {
        let val_blk = bom.alloc_block(&build_bitmap_key_descriptor(&masks))?;
        bmp_entries.push((val_blk, u32::from(ident)));
    }
    bom.alloc_tree("BITMAPKEYS", &bmp_entries, BITMAPKEYS_TREE_BLOCK_SIZE, 1)?;

    bom.finalize()
}

fn build_sorted_appearance_rows(used: &BTreeSet<CarAppearance>) -> BTreeMap<&'static str, u16> {
    let mut rows = BTreeMap::new();
    rows.insert("UIAppearanceAny", CarAppearance::Any as u16);
    for &app in used {
        match app {
            CarAppearance::Any => {}
            CarAppearance::Dark => {
                rows.insert("UIAppearanceDark", app as u16);
            }
            CarAppearance::Light => {
                rows.insert("UIAppearanceLight", app as u16);
            }
            CarAppearance::Tinted => {
                rows.insert("ISAppearanceTintable", app as u16);
            }
        }
    }
    rows
}

fn write_nul_padded(dst: &mut [u8], text: &str) {
    let raw = text.as_bytes();
    let max_len = dst.len().saturating_sub(1);
    let copy_len = if raw.len() <= max_len {
        raw.len()
    } else {
        let mut end = max_len;
        while end > 0 && !text.is_char_boundary(end) {
            end -= 1;
        }
        end
    };
    if let (Some(src), Some(target)) = (raw.get(..copy_len), dst.get_mut(..copy_len)) {
        target.copy_from_slice(src);
    }
}

fn write_bytes_at(dst: &mut [u8], off: usize, src: &[u8]) {
    if let Some(slot) = dst.get_mut(off..off + src.len()) {
        slot.copy_from_slice(src);
    }
}

fn build_car_header(rendition_count: u32) -> Vec<u8> {
    let mut buf = vec![0u8; CARHEADER_LEN];
    write_bytes_at(&mut buf, 0, b"RATC");
    write_bytes_at(&mut buf, 4, &1010u32.to_le_bytes());
    write_bytes_at(&mut buf, 8, &17u32.to_le_bytes());
    write_bytes_at(&mut buf, 12, &0u32.to_le_bytes());
    write_bytes_at(&mut buf, 16, &rendition_count.to_le_bytes());
    if let Some(main_ver) = buf.get_mut(20..148) {
        write_nul_padded(main_ver, "@(#)PROGRAM:CoreUI  PROJECT:CoreUI-1010 [LAR]");
    }
    if let Some(ver_str) = buf.get_mut(148..404) {
        write_nul_padded(ver_str, "xdev actool (StackFlip)");
    }
    for (idx, word) in [0u32, 2, 1, 2].iter().enumerate() {
        write_bytes_at(&mut buf, 420 + idx * 4, &word.to_le_bytes());
    }
    buf
}

fn build_key_format_block() -> Vec<u8> {
    let mut buf = Vec::with_capacity(48);
    buf.extend_from_slice(b"tmfk");
    buf.extend_from_slice(&0u32.to_le_bytes());
    let n = u32::try_from(KEYFORMAT_ATTRS.len()).unwrap_or(9);
    buf.extend_from_slice(&n.to_le_bytes());
    for attr in KEYFORMAT_ATTRS {
        buf.extend_from_slice(&attr.to_le_bytes());
    }
    buf
}

fn normalize_car_platform(raw: &str) -> &'static str {
    let lower = raw.trim().to_ascii_lowercase();
    match lower.as_str() {
        "macosx" | "macos" => "macos",
        "appletvos" | "appletvsimulator" | "tvos" => "tvos",
        "watchos" | "watchsimulator" => "watchos",
        "xros" | "xrsimulator" => "xros",
        _ => "ios",
    }
}

fn build_extended_metadata(opts: &CarCompileOptions) -> Vec<u8> {
    let mut buf = vec![0u8; EXTENDED_METADATA_LEN];
    write_bytes_at(&mut buf, 0, b"META");
    if let Some(target_slot) = buf.get_mut(260..516) {
        let target = if opts.deployment_target.trim().is_empty() {
            "17.0"
        } else {
            opts.deployment_target.trim()
        };
        write_nul_padded(target_slot, target);
    }
    if let Some(plat_slot) = buf.get_mut(516..772) {
        write_nul_padded(plat_slot, normalize_car_platform(&opts.platform));
    }
    if let Some(author_slot) = buf.get_mut(772..1028) {
        write_nul_padded(author_slot, "xdev actool (StackFlip)");
    }
    buf
}

fn build_facet_value(part: u16, ident: u16) -> Vec<u8> {
    let mut buf = Vec::with_capacity(18);
    buf.extend_from_slice(&0u16.to_le_bytes());
    buf.extend_from_slice(&0u16.to_le_bytes());
    buf.extend_from_slice(&3u16.to_le_bytes());
    for (k, v) in [(1u16, LOOK_DEFAULT), (2u16, part), (17u16, ident)] {
        buf.extend_from_slice(&k.to_le_bytes());
        buf.extend_from_slice(&v.to_le_bytes());
    }
    buf
}

fn build_bitmap_key_descriptor(masks: &[u32; 9]) -> Vec<u8> {
    let n = u32::try_from(masks.len()).unwrap_or(9);
    let words = [
        1u32,
        0,
        (n + 1) * 4,
        n,
        u32::MAX,
        1,
        masks[2],
        masks[3],
        masks[4],
        masks[5],
        u32::MAX,
        u32::MAX,
        u32::MAX,
    ];
    let mut out = Vec::with_capacity(words.len() * 4);
    for w in words {
        out.extend_from_slice(&w.to_le_bytes());
    }
    out
}

struct CsiHeaderSpec<'a> {
    name: &'a str,
    flags: u32,
    width: u32,
    height: u32,
    scale_factor: u32,
    pixel_format: u32,
    color_space_id: u32,
    layout: u16,
    tvls: &'a [u8],
    body: &'a [u8],
}

fn build_csi_record(spec: &CsiHeaderSpec<'_>) -> Vec<u8> {
    let tvl_len = u32::try_from(spec.tvls.len()).unwrap_or(0);
    let body_len = u32::try_from(spec.body.len()).unwrap_or(0);
    let mut buf = Vec::with_capacity(CSI_HEADER_LEN + spec.tvls.len() + spec.body.len());
    buf.extend_from_slice(b"ISTC");
    buf.extend_from_slice(&1u32.to_le_bytes());
    buf.extend_from_slice(&spec.flags.to_le_bytes());
    buf.extend_from_slice(&spec.width.to_le_bytes());
    buf.extend_from_slice(&spec.height.to_le_bytes());
    buf.extend_from_slice(&spec.scale_factor.to_le_bytes());
    buf.extend_from_slice(&spec.pixel_format.to_le_bytes());
    buf.extend_from_slice(&spec.color_space_id.to_le_bytes());
    buf.extend_from_slice(&0u32.to_le_bytes());
    buf.extend_from_slice(&spec.layout.to_le_bytes());
    buf.extend_from_slice(&0u16.to_le_bytes());

    let mut name_buf = [0u8; CSI_NAME_LEN];
    write_nul_padded(&mut name_buf, spec.name);
    buf.extend_from_slice(&name_buf);

    buf.extend_from_slice(&tvl_len.to_le_bytes());
    buf.extend_from_slice(&1u32.to_le_bytes());
    buf.extend_from_slice(&0u32.to_le_bytes());
    buf.extend_from_slice(&body_len.to_le_bytes());
    buf.extend_from_slice(spec.tvls);
    buf.extend_from_slice(spec.body);
    buf
}

fn push_tvl(out: &mut Vec<u8>, kind: u32, payload: &[u8]) {
    let size = u32::try_from(payload.len()).unwrap_or(0);
    out.extend_from_slice(&kind.to_le_bytes());
    out.extend_from_slice(&size.to_le_bytes());
    out.extend_from_slice(payload);
}

fn build_simple_tvls(opacity: f32) -> Vec<u8> {
    let mut out = Vec::with_capacity(28);
    let mut op = [0u8; 8];
    op[4..8].copy_from_slice(&opacity.to_le_bytes());
    push_tvl(&mut out, TVL_OPACITY, &op);
    push_tvl(&mut out, TVL_EXIF_ORIENTATION, &1u32.to_le_bytes());
    out
}

fn build_image_tvls(width: u32, height: u32, orientation: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity(104);
    let mut part_info = Vec::with_capacity(20);
    for w in [1u32, 0, 0, width, height] {
        part_info.extend_from_slice(&w.to_le_bytes());
    }
    push_tvl(&mut out, TVL_PART_INFO, &part_info);

    let mut slice_rect = Vec::with_capacity(28);
    for w in [1u32, 0, 0, 0, 0, width, height] {
        slice_rect.extend_from_slice(&w.to_le_bytes());
    }
    push_tvl(&mut out, TVL_SLICE_RECT, &slice_rect);

    let mut op = [0u8; 8];
    op[4..8].copy_from_slice(&1.0f32.to_le_bytes());
    push_tvl(&mut out, TVL_OPACITY, &op);
    push_tvl(&mut out, TVL_EXIF_ORIENTATION, &orientation.to_le_bytes());
    out
}

fn build_bitmap_tvls(width: u32, height: u32, stride: u32) -> Vec<u8> {
    let mut out = build_image_tvls(width, height, 1);
    push_tvl(&mut out, TVL_ROW_BYTES, &stride.to_le_bytes());
    out
}

// In CoreUI's DWAR envelope, flag 1 means that the payload is an LZFSE stream.
fn build_dwar(payload: &[u8], compressed: bool) -> Result<Vec<u8>, String> {
    let len = u32::try_from(payload.len()).map_err(|_| "DWAR payload too large")?;
    let mut body = Vec::with_capacity(payload.len() + 12);
    body.extend_from_slice(b"DWAR");
    body.extend_from_slice(&u32::from(compressed).to_le_bytes());
    body.extend_from_slice(&len.to_le_bytes());
    body.extend_from_slice(payload);
    Ok(body)
}

fn dwar_payload(csi: &[u8]) -> Result<(&[u8], bool), String> {
    let tvls = read_u32_be_to_le(csi, 168)? as usize;
    let body = csi
        .get(CSI_HEADER_LEN.saturating_add(tvls)..)
        .ok_or("missing DWAR header")?;
    if !body.starts_with(b"DWAR") || read_u32_be_to_le(csi, 180)? as usize != body.len() {
        return Err("invalid DWAR header".to_owned());
    }
    let flags = read_u32_be_to_le(body, 4)?;
    let payload = body.get(12..).ok_or("truncated DWAR envelope")?;
    if flags > 1 || read_u32_be_to_le(body, 8)? as usize != payload.len() {
        return Err("invalid DWAR flags or length".to_owned());
    }
    Ok((payload, flags == 1))
}

fn build_color_body(color: &CarColorRendition) -> Vec<u8> {
    let has_ref = color.system_reference.is_some();
    let cs_flags = (color.color_space as u32) | if has_ref { 0x100 } else { 0 };
    let comp_len = u32::try_from(color.components.len()).unwrap_or(0);
    let mut out = Vec::with_capacity(16 + color.components.len() * 8 + 32);
    out.extend_from_slice(b"RLOC");
    out.extend_from_slice(&1u32.to_le_bytes());
    out.extend_from_slice(&cs_flags.to_le_bytes());
    out.extend_from_slice(&comp_len.to_le_bytes());
    for &c in &color.components {
        out.extend_from_slice(&c.to_le_bytes());
    }
    if let Some(ref_name) = &color.system_reference {
        let rbytes = ref_name.as_bytes();
        let rlen = u32::try_from(rbytes.len()).unwrap_or(0);
        out.extend_from_slice(b"RLOC");
        out.extend_from_slice(&1u32.to_le_bytes());
        out.extend_from_slice(&rlen.to_le_bytes());
        out.extend_from_slice(rbytes);
    }
    out
}

fn build_msis_body(sizes: &[(u32, u32)]) -> Vec<u8> {
    let count = u32::try_from(sizes.len()).unwrap_or(0);
    let mut out = Vec::with_capacity(12 + sizes.len() * 12);
    out.extend_from_slice(b"SISM");
    out.extend_from_slice(&1u32.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    for (idx, &(pw, ph)) in sizes.iter().enumerate() {
        let dim_index = u32::try_from(idx + 1).unwrap_or(1);
        out.extend_from_slice(&pw.to_le_bytes());
        out.extend_from_slice(&ph.to_le_bytes());
        out.extend_from_slice(&dim_index.to_le_bytes());
    }
    out
}

fn build_bitmap_csi(
    rendition_name: &str,
    image: &RgbaImage,
    scale: u16,
    flags: u32,
) -> Result<Vec<u8>, String> {
    if image.width == 0 || image.height == 0 {
        return Err(format!("bitmap rendition '{rendition_name}' is empty"));
    }
    let width_usize = usize::try_from(image.width).map_err(|_| "width overflow".to_owned())?;
    let stride_usize = width_usize
        .checked_mul(4)
        .ok_or_else(|| "bitmap stride overflow".to_owned())?;
    let expected = stride_usize
        .checked_mul(usize::try_from(image.height).unwrap_or(usize::MAX))
        .ok_or_else(|| "bitmap buffer overflow".to_owned())?;
    if image.rgba.len() != expected {
        return Err(format!(
            "bitmap rendition '{rendition_name}' has mismatched RGBA buffer length"
        ));
    }

    let bgra = rgba_to_premultiplied_bgra(&image.rgba);
    let body = build_mlec_chunks(&bgra, image.height, stride_usize)?;
    let stride_u32 = u32::try_from(stride_usize).map_err(|_| "stride overflow".to_owned())?;
    let tvls = build_bitmap_tvls(image.width, image.height, stride_u32);
    let color_space_id = match image.color_space {
        ColorSpaceHint::Srgb => 1,
        ColorSpaceHint::DisplayP3 => 3,
    };

    Ok(build_csi_record(&CsiHeaderSpec {
        name: rendition_name,
        flags,
        width: image.width,
        height: image.height,
        scale_factor: u32::from(scale.max(1)) * 100,
        pixel_format: PIXFMT_ARGB,
        color_space_id,
        layout: CSI_LAYOUT_BITMAP,
        tvls: &tvls,
        body: &body,
    }))
}

#[cfg(test)]
mod bitmap_tests;
#[cfg(test)]
mod catalog_tests;

// Match the decoded RGBA limit used by the PNG reader.
const BITMAP_BYTES_MAX: usize = 64 * 1024 * 1024;
const RAW_STREAM_OVERHEAD: usize = 12;

fn build_mlec_chunks(bgra: &[u8], height: u32, stride: usize) -> Result<Vec<u8>, String> {
    let height = height as usize;
    if bgra.is_empty()
        || bgra.len() > BITMAP_BYTES_MAX
        || height.checked_mul(stride) != Some(bgra.len())
    {
        return Err("invalid bitmap strip dimensions".to_owned());
    }
    let chunk_max_bytes = MAX_ROWS_PER_CHUNK
        .checked_mul(stride)
        .ok_or_else(|| "chunk byte size overflow".to_owned())?;
    let count = u32::try_from(height.div_ceil(MAX_ROWS_PER_CHUNK))
        .map_err(|_| "bitmap chunk count overflow".to_owned())?;

    let mut out = Vec::new();
    out.extend_from_slice(b"MLEC");
    out.extend_from_slice(&1u32.to_le_bytes());
    out.extend_from_slice(&4u32.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());

    let mut encoder = None;
    for strip in bgra.chunks(chunk_max_bytes) {
        let rows = u32::try_from(strip.len() / stride)
            .map_err(|_| "KCBC row count overflow".to_owned())?;
        out.extend_from_slice(b"KCBC");
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&rows.to_le_bytes());
        let length_at = out.len();
        out.extend_from_slice(&0u32.to_le_bytes());
        let start = out.len();
        append_lzfse_stream(strip, &mut encoder, &mut out)?;
        let len = u32::try_from(out.len() - start)
            .map_err(|_| "KCBC chunk length overflow".to_owned())?;
        out.get_mut(length_at..start)
            .ok_or_else(|| "missing KCBC length field".to_owned())?
            .copy_from_slice(&len.to_le_bytes());
    }
    Ok(out)
}

fn append_lzfse_stream(
    strip: &[u8],
    encoder: &mut Option<lzfse_rust::LzfseEncoder>,
    out: &mut Vec<u8>,
) -> Result<(), String> {
    // Avoid initializing a match table for a handful of pixels. Each strip must
    // decode independently, but the encoder can reuse its scratch space.
    const COMPRESSION_BYTES_MIN: usize = 128;
    if strip.len() >= COMPRESSION_BYTES_MIN {
        let start = out.len();
        encoder
            .get_or_insert_default()
            .encode_bytes(strip, out)
            .map_err(|err| format!("LZFSE bitmap compression failed: {err}"))?;
        if out.len() - start < strip.len() + RAW_STREAM_OVERHEAD
            || out
                .get(start..)
                .is_some_and(|bytes| bytes.starts_with(b"bvx-"))
        {
            return Ok(());
        }
        out.truncate(start);
    }
    let raw_len = u32::try_from(strip.len()).map_err(|_| "bvx- len overflow".to_owned())?;
    out.extend_from_slice(b"bvx-");
    out.extend_from_slice(&raw_len.to_le_bytes());
    out.extend_from_slice(strip);
    out.extend_from_slice(b"bvx$");
    Ok(())
}

struct ParsedBom<'a> {
    data: &'a [u8],
    blocks: Vec<(usize, usize)>,
    vars: BTreeMap<String, usize>,
}

impl<'a> ParsedBom<'a> {
    fn parse(data: &'a [u8]) -> Result<Self, String> {
        if data.get(..8) != Some(b"BOMStore".as_slice()) || data.len() < 32 {
            return Err("not a BOMStore file".to_owned());
        }
        let index_off = read_u32_be(data, 16)? as usize;
        let vars_off = read_u32_be(data, 24)? as usize;
        let vars_len = read_u32_be(data, 28)? as usize;
        let slot_count = read_u32_be(data, index_off)? as usize;
        let table_end = index_off
            .checked_add(4)
            .and_then(|v| v.checked_add(slot_count.checked_mul(8)?))
            .ok_or_else(|| "BOM index table overflow".to_owned())?;
        if table_end > data.len() {
            return Err("BOM index table truncated".to_owned());
        }
        let mut blocks = Vec::with_capacity(slot_count);
        for i in 0..slot_count {
            let off = read_u32_be(data, index_off + 4 + i * 8)? as usize;
            let len = read_u32_be(data, index_off + 8 + i * 8)? as usize;
            if len > 0
                && u32::try_from(off).ok() != Some(u32::MAX)
                && off.saturating_add(len) > data.len()
            {
                return Err(format!("BOM block {i} out of bounds"));
            }
            blocks.push((off, len));
        }

        let var_count = read_u32_be(data, vars_off)? as usize;
        let mut pos = vars_off + 4;
        let mut vars = BTreeMap::new();
        for _ in 0..var_count {
            let blk = read_u32_be(data, pos)? as usize;
            let nlen = usize::from(
                *data
                    .get(pos + 4)
                    .ok_or_else(|| "BOM variable truncated".to_owned())?,
            );
            let name_bytes = data
                .get(pos + 5..pos + 5 + nlen)
                .ok_or_else(|| "BOM variable name truncated".to_owned())?;
            vars.insert(String::from_utf8_lossy(name_bytes).into_owned(), blk);
            pos += 5 + nlen;
        }
        if vars_len > 0 && pos.saturating_sub(vars_off) > vars_len {
            return Err("BOM variable table exceeds declared size".to_owned());
        }
        Ok(Self { data, blocks, vars })
    }

    fn block(&self, idx: usize) -> Result<&'a [u8], String> {
        let &(off, len) = self
            .blocks
            .get(idx)
            .ok_or_else(|| format!("BOM block index {idx} out of range"))?;
        self.data
            .get(off..off.saturating_add(len))
            .ok_or_else(|| format!("BOM block {idx} slice out of bounds"))
    }

    fn leaves(&self, var_name: &str) -> Result<Vec<(usize, usize)>, String> {
        let tree_blk = *self
            .vars
            .get(var_name)
            .ok_or_else(|| format!("missing BOM variable {var_name}"))?;
        let head = self.block(tree_blk)?;
        if head.get(..4) != Some(b"tree".as_slice()) {
            return Err(format!("{var_name} is not a BOM tree"));
        }
        let mut node = read_u32_be(head, 8)? as usize;
        let mut out = Vec::new();
        let mut seen = BTreeSet::new();
        loop {
            if !seen.insert(node) {
                return Err(format!("{var_name} tree loops"));
            }
            let blk = self.block(node)?;
            let is_leaf = read_u16_be(blk, 0)?;
            let count = usize::from(read_u16_be(blk, 2)?);
            let forward = read_u32_be(blk, 4)? as usize;
            if is_leaf == 0 {
                node = read_u32_be(blk, 12)? as usize;
                continue;
            }
            for i in 0..count {
                let val_idx = read_u32_be(blk, 12 + i * 8)? as usize;
                let key_idx = read_u32_be(blk, 16 + i * 8)? as usize;
                out.push((key_idx, val_idx));
            }
            if forward == 0 {
                return Ok(out);
            }
            node = forward;
        }
    }
}

/// Validates the binary structure of an `Assets.car` buffer offline.
///
/// Mirrors the checks Apple's `assetutil --validate-file` enforces (`BOMStore` bounds, required
/// `CoreUI` trees, raw key sort order, exact `BITMAPKEYS` masks, TVL `1007` row stride, and `MLEC`
/// / `KCBC` chunk sizes).
///
/// # Errors
///
/// Returns an error string describing the first structural defect detected.
pub fn validate_car_bytes(data: &[u8]) -> Result<CarSummary, String> {
    let bom = ParsedBom::parse(data)?;
    for required in ["CARHEADER", "KEYFORMAT", "RENDITIONS", "FACETKEYS"] {
        if !bom.vars.contains_key(required) {
            return Err(format!("BOM variable {required} is missing"));
        }
    }
    let key_fmt = parse_key_format(&bom)?;
    verify_fixed_key_tree(&bom, "RENDITIONS")?;
    let renditions = bom.leaves("RENDITIONS")?;
    if renditions.is_empty() {
        return Err("car has no renditions (invalid bitmapindex)".to_owned());
    }
    let masks = verify_renditions(&bom, &key_fmt, &renditions)?;
    let bitmap_key_count = verify_bitmap_keys(&bom, &key_fmt, &masks)?;
    verify_fixed_key_tree(&bom, "FACETKEYS")?;
    let facets = bom.leaves("FACETKEYS")?;
    verify_facets_sorted(&bom, &facets)?;
    if bom.vars.contains_key("APPEARANCEKEYS") {
        verify_fixed_key_tree(&bom, "APPEARANCEKEYS")?;
    }

    Ok(CarSummary {
        renditions: u32::try_from(renditions.len()).unwrap_or(u32::MAX),
        facets: u32::try_from(facets.len()).unwrap_or(u32::MAX),
        bitmap_keys: bitmap_key_count,
    })
}

fn verify_fixed_key_tree(bom: &ParsedBom<'_>, var_name: &str) -> Result<(), String> {
    let tree_blk = *bom
        .vars
        .get(var_name)
        .ok_or_else(|| format!("missing BOM variable {var_name}"))?;
    let head = bom.block(tree_blk)?;
    if head.get(..4) != Some(b"tree".as_slice()) || head.len() < 25 {
        return Err(format!("{var_name} has invalid BOM tree header"));
    }
    let bsz = read_u32_be(head, 12)? as usize;
    let mode = *head
        .get(20)
        .ok_or_else(|| format!("{var_name} header missing mode"))?;
    let fks = read_u32_be(head, 21)?;
    if mode != 0 || fks == 0 || fks == u32::MAX {
        return Ok(());
    }
    let key_len = usize::try_from(fks).map_err(|_| "BOM fixed key size overflow".to_owned())?;
    let mut node = read_u32_be(head, 8)? as usize;
    let mut seen = BTreeSet::new();
    loop {
        if !seen.insert(node) {
            return Err(format!("{var_name} tree loops"));
        }
        let blk = bom.block(node)?;
        let is_leaf = read_u16_be(blk, 0)?;
        let forward = read_u32_be(blk, 4)? as usize;
        if is_leaf == 0 {
            node = read_u32_be(blk, 12)? as usize;
            continue;
        }
        verify_leaf_inline_keys(bom, var_name, blk, bsz, key_len)?;
        if forward == 0 {
            return Ok(());
        }
        node = forward;
    }
}

fn verify_leaf_inline_keys(
    bom: &ParsedBom<'_>,
    var_name: &str,
    blk: &[u8],
    bsz: usize,
    key_len: usize,
) -> Result<(), String> {
    let count = usize::from(read_u16_be(blk, 2)?);
    let tail_len = count
        .checked_mul(key_len)
        .ok_or_else(|| format!("{var_name} inline key length overflow"))?;
    let expected_len = bsz
        .checked_add(tail_len)
        .ok_or_else(|| format!("{var_name} leaf length overflow"))?;
    if blk.len() != expected_len {
        return Err(format!(
            "{var_name} leaf length {} != expected {expected_len}",
            blk.len()
        ));
    }
    let end_ent = 12usize
        .checked_add(
            count
                .checked_mul(8)
                .ok_or_else(|| format!("{var_name} leaf entry count overflow"))?,
        )
        .ok_or_else(|| format!("{var_name} leaf entry offset overflow"))?;
    if read_u32_be(blk, end_ent)? != 0 {
        return Err(format!("{var_name} leaf inline sentinel is non-zero"));
    }
    let inline_start = end_ent + 4;
    for i in 0..count {
        let key_idx = read_u32_be(blk, 16 + i * 8)? as usize;
        let expected_key = bom.block(key_idx)?;
        let slot_start = inline_start + i * key_len;
        let inline_key = blk
            .get(slot_start..slot_start + key_len)
            .ok_or_else(|| format!("{var_name} inline key {i} out of bounds"))?;
        if inline_key != expected_key {
            return Err(format!("{var_name} inline key {i} mismatch"));
        }
    }
    Ok(())
}

fn parse_key_format(bom: &ParsedBom<'_>) -> Result<Vec<u32>, String> {
    let kf_idx = *bom
        .vars
        .get("KEYFORMAT")
        .ok_or_else(|| "KEYFORMAT variable missing".to_owned())?;
    let blk = bom.block(kf_idx)?;
    if blk.get(..4) != Some(b"tmfk".as_slice()) {
        return Err("KEYFORMAT missing tmfk magic".to_owned());
    }
    let count = read_u32_be_to_le(blk, 8)? as usize;
    let mut attrs = Vec::with_capacity(count);
    for i in 0..count {
        attrs.push(read_u32_be_to_le(blk, 12 + i * 4)?);
    }
    Ok(attrs)
}

fn verify_renditions(
    bom: &ParsedBom<'_>,
    key_fmt: &[u32],
    renditions: &[(usize, usize)],
) -> Result<BTreeMap<u16, Vec<u32>>, String> {
    let ident_at = key_fmt
        .iter()
        .position(|&a| a == 17)
        .ok_or_else(|| "KEYFORMAT missing identifier attribute 17".to_owned())?;
    let mut masks: BTreeMap<u16, Vec<u32>> = BTreeMap::new();
    let mut prev_key: Option<&[u8]> = None;

    for &(key_blk, val_blk) in renditions {
        let key_raw = bom.block(key_blk)?;
        if let Some(prev) = prev_key
            && prev >= key_raw
        {
            return Err("RENDITIONS keys are not strictly sorted by raw bytes".to_owned());
        }
        prev_key = Some(key_raw);
        let (tokens, _) = key_raw.as_chunks::<2>();
        let ident = tokens
            .get(ident_at)
            .copied()
            .map(u16::from_le_bytes)
            .ok_or_else(|| "rendition key missing identifier token".to_owned())?;
        let row = masks
            .entry(ident)
            .or_insert_with(|| vec![0u32; key_fmt.len()]);
        for (i, (&bytes, slot)) in tokens.iter().zip(row.iter_mut()).enumerate() {
            let tok = u16::from_le_bytes(bytes);
            if i < key_fmt.len() && tok < 32 {
                *slot |= 1u32 << tok;
            }
        }
        let csi = bom.block(val_blk)?;
        verify_csi_block(csi)?;
    }
    Ok(masks)
}

fn verify_csi_block(csi: &[u8]) -> Result<(), String> {
    if csi.get(..4) != Some(b"ISTC".as_slice()) || csi.len() < CSI_HEADER_LEN {
        return Err("invalid CSI header".to_owned());
    }
    let width = read_u32_be_to_le(csi, 12)?;
    let height = read_u32_be_to_le(csi, 16)?;
    let layout = read_u16_le(csi, 36)?;
    let tvl_len = read_u32_be_to_le(csi, 168)? as usize;
    let body_off = CSI_HEADER_LEN
        .checked_add(tvl_len)
        .filter(|&end| end <= csi.len())
        .ok_or_else(|| "CSI TVL extends past block end".to_owned())?;

    let mut stride = None;
    let mut pos = CSI_HEADER_LEN;
    while pos + 8 <= body_off {
        let kind = read_u32_be_to_le(csi, pos)?;
        let size = read_u32_be_to_le(csi, pos + 4)? as usize;
        if kind == TVL_ROW_BYTES && size == 4 {
            stride = Some(read_u32_be_to_le(csi, pos + 8)? as usize);
        }
        pos = pos
            .checked_add(8 + size)
            .ok_or_else(|| "TVL offset overflow".to_owned())?;
    }

    let body = csi.get(body_off..).unwrap_or_default();
    if pos != body_off || read_u32_be_to_le(csi, 180)? as usize != body.len() {
        return Err("invalid CSI TVL or body length".to_owned());
    }
    match (layout, read_u32_be_to_le(csi, 24)?) {
        (vector::LAYOUT, _) => vector::verify(csi),
        (CSI_LAYOUT_BITMAP, jpeg::PIXEL_FORMAT) => jpeg::verify(csi),
        (CSI_LAYOUT_BITMAP, PIXFMT_ARGB) if body.starts_with(b"MLEC") => {
            verify_mlec_body(body, width, height, stride)
        }
        (CSI_LAYOUT_COLOR | CSI_LAYOUT_MSIS, 0) if !body.starts_with(b"DWAR") => Ok(()),
        _ => Err("unsupported CSI layout or pixel format".to_owned()),
    }
}

fn verify_mlec_body(
    body: &[u8],
    width: u32,
    height: u32,
    stride_opt: Option<usize>,
) -> Result<(), String> {
    let mlec_layout = read_u32_be_to_le(body, 8)?;
    if mlec_layout != 4 {
        return Err(format!("unsupported MLEC layout {mlec_layout}"));
    }
    let stride = stride_opt.ok_or_else(|| "MLEC bitmap missing TVL 1007 stride".to_owned())?;
    let height = height as usize;
    if width == 0
        || height == 0
        || (width as usize).checked_mul(4) != Some(stride)
        || height.saturating_mul(stride) > BITMAP_BYTES_MAX
    {
        return Err("invalid MLEC bitmap dimensions or stride".to_owned());
    }
    let count = read_u32_be_to_le(body, 12)? as usize;
    let mut remaining = body.get(16..).unwrap_or_default();
    let mut total_rows = 0usize;
    let mut decoder = None;
    for chunk_idx in 0..count {
        if !remaining.starts_with(b"KCBC") {
            return Err(format!("chunk {chunk_idx} missing KCBC magic"));
        }
        let rows = read_u32_be_to_le(remaining, 12)? as usize;
        if !(1..=MAX_ROWS_PER_CHUNK).contains(&rows) || rows > height - total_rows {
            return Err(format!("chunk {chunk_idx} has invalid row count {rows}"));
        }
        let len = read_u32_be_to_le(remaining, 16)? as usize;
        let (stream, tail) = remaining
            .get(20..)
            .and_then(|bytes| bytes.split_at_checked(len))
            .ok_or_else(|| format!("chunk {chunk_idx} LZFSE payload truncated"))?;
        verify_lzfse_stream(stream, rows * stride, &mut decoder)
            .map_err(|err| format!("chunk {chunk_idx}: {err}"))?;
        total_rows += rows;
        remaining = tail;
    }
    if total_rows != height {
        return Err(format!(
            "KCBC chunks cover {total_rows} rows != height {height}"
        ));
    }
    if !remaining.is_empty() {
        return Err("trailing bytes after KCBC chunks".to_owned());
    }
    Ok(())
}

fn verify_lzfse_stream(
    stream: &[u8],
    expected: usize,
    decoder: &mut Option<lzfse_rust::LzfseRingDecoder>,
) -> Result<(), String> {
    use std::io::{self, Read as _};

    if stream.starts_with(b"bvx-")
        && stream.len() == expected + RAW_STREAM_OVERHEAD
        && stream.ends_with(b"bvx$")
        && read_u32_be_to_le(stream, 4)? as usize == expected
    {
        return Ok(());
    }
    // Read one extra byte to detect expansion beyond the declared rows and
    // require the decoder to consume the terminator on an exact match.
    let expected = expected as u64;
    let mut reader = decoder
        .get_or_insert_default()
        .reader_bytes(stream)
        .take(expected + 1);
    let bytes_written = io::copy(&mut reader, &mut io::sink())
        .map_err(|err| format!("invalid LZFSE payload: {err}"))?;
    if bytes_written != expected {
        return Err(format!(
            "decoded {bytes_written} bitmap bytes, expected {expected}"
        ));
    }
    Ok(())
}

fn verify_bitmap_keys(
    bom: &ParsedBom<'_>,
    key_fmt: &[u32],
    masks: &BTreeMap<u16, Vec<u32>>,
) -> Result<u32, String> {
    let scale_at = key_fmt
        .iter()
        .position(|&a| a == 12)
        .ok_or_else(|| "KEYFORMAT missing scale attribute 12".to_owned())?;
    if !bom.vars.contains_key("BITMAPKEYS") {
        return Err("missing BITMAPKEYS tree".to_owned());
    }
    let entries = bom.leaves("BITMAPKEYS")?;
    let mut seen = BTreeSet::new();
    let n = u32::try_from(key_fmt.len()).unwrap_or(9);
    let slots = key_fmt.len().saturating_sub(6);

    for &(ident_u32, val_blk) in &entries {
        let ident = u16::try_from(ident_u32).map_err(|_| "BITMAPKEYS ident overflow".to_owned())?;
        seen.insert(ident);
        let row = masks
            .get(&ident)
            .ok_or_else(|| format!("BITMAPKEYS row {ident} has no renditions"))?;
        let raw = bom.block(val_blk)?;
        let (chunks, _) = raw.as_chunks::<4>();
        let stored: Vec<u32> = chunks.iter().copied().map(u32::from_le_bytes).collect();
        let mut expected = vec![
            1u32,
            0,
            (n + 1) * 4,
            n,
            u32::MAX,
            1,
            row.get(scale_at).copied().unwrap_or(0),
        ];
        for s in 0..slots {
            expected.push(row.get(3 + s).copied().unwrap_or(0));
        }
        expected.extend_from_slice(&[u32::MAX, u32::MAX, u32::MAX]);
        if stored != expected {
            return Err(format!("BITMAPKEYS descriptor mismatch for {ident}"));
        }
    }
    for &ident in masks.keys() {
        if !seen.contains(&ident) {
            return Err(format!("BITMAPKEYS missing row for identifier {ident}"));
        }
    }
    Ok(u32::try_from(entries.len()).unwrap_or(u32::MAX))
}

fn verify_facets_sorted(bom: &ParsedBom<'_>, facets: &[(usize, usize)]) -> Result<(), String> {
    let mut prev: Option<&[u8]> = None;
    for &(key_blk, val_blk) in facets {
        let key_bytes = bom.block(key_blk)?;
        if let Some(p) = prev
            && p >= key_bytes
        {
            return Err("FACETKEYS are not strictly sorted".to_owned());
        }
        prev = Some(key_bytes);
        let _ = bom.block(val_blk)?;
    }
    Ok(())
}

fn read_u16_be(buf: &[u8], off: usize) -> Result<u16, String> {
    buf.get(off..)
        .and_then(|s| s.first_chunk::<2>())
        .copied()
        .map(u16::from_be_bytes)
        .ok_or_else(|| format!("truncated u16 BE at {off}"))
}

fn read_u16_le(buf: &[u8], off: usize) -> Result<u16, String> {
    buf.get(off..)
        .and_then(|s| s.first_chunk::<2>())
        .copied()
        .map(u16::from_le_bytes)
        .ok_or_else(|| format!("truncated u16 LE at {off}"))
}

fn read_u32_be(buf: &[u8], off: usize) -> Result<u32, String> {
    buf.get(off..)
        .and_then(|s| s.first_chunk::<4>())
        .copied()
        .map(u32::from_be_bytes)
        .ok_or_else(|| format!("truncated u32 BE at {off}"))
}

fn read_u32_be_to_le(buf: &[u8], off: usize) -> Result<u32, String> {
    buf.get(off..)
        .and_then(|s| s.first_chunk::<4>())
        .copied()
        .map(u32::from_le_bytes)
        .ok_or_else(|| format!("truncated u32 LE at {off}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_rgba(w: u32, h: u32, cs: ColorSpaceHint) -> RgbaImage {
        RgbaImage {
            width: w,
            height: h,
            rgba: [40u8, 120, 200, 255].repeat((w * h) as usize),
            color_space: cs,
        }
    }

    fn sample_app_icon() -> CarAsset {
        CarAsset::AppIcon {
            name: "AppIcon".to_owned(),
            entries: [
                ("icon1024.png", CarAppearance::Any, CarIdiom::Phone),
                ("icon1024-dark.png", CarAppearance::Dark, CarIdiom::Phone),
                ("icon1024-tinted.png", CarAppearance::Tinted, CarIdiom::Pad),
            ]
            .into_iter()
            .map(|(rendition_name, appearance, idiom)| CarAppIconEntry {
                rendition_name: rendition_name.to_owned(),
                appearance,
                idiom,
                scale: 1,
                point_width: 1024,
                point_height: 1024,
                image: sample_rgba(16, 16, ColorSpaceHint::Srgb),
            })
            .collect(),
        }
    }

    fn sample_assets() -> Vec<CarAsset> {
        vec![
            CarAsset::Color {
                name: "AccentColor".to_owned(),
                renditions: vec![
                    CarColorRendition {
                        appearance: CarAppearance::Any,
                        idiom: CarIdiom::Universal,
                        color_space: CarColorSpace::Srgb,
                        components: vec![0.1, 0.2, 0.9, 1.0],
                        system_reference: None,
                    },
                    CarColorRendition {
                        appearance: CarAppearance::Dark,
                        idiom: CarIdiom::Universal,
                        color_space: CarColorSpace::DisplayP3,
                        components: vec![0.2, 0.3, 1.0, 1.0],
                        system_reference: None,
                    },
                    CarColorRendition {
                        appearance: CarAppearance::Light,
                        idiom: CarIdiom::Universal,
                        color_space: CarColorSpace::GrayGamma22,
                        components: vec![0.95, 1.0],
                        system_reference: Some("labelColor".to_owned()),
                    },
                ],
            },
            CarAsset::Image {
                name: "Icons/Logo".to_owned(),
                renditions: vec![
                    CarImageRendition {
                        appearance: CarAppearance::Any,
                        idiom: CarIdiom::Universal,
                        scale: 1,
                        content: CarImageContent::Bitmap {
                            name: "logo.png".to_owned(),
                            flags: CSI_FLAG_AUTOMATIC,
                            image: sample_rgba(4, 300, ColorSpaceHint::Srgb),
                        },
                    },
                    CarImageRendition {
                        appearance: CarAppearance::Dark,
                        idiom: CarIdiom::Universal,
                        scale: 2,
                        content: CarImageContent::Bitmap {
                            name: "logo@2x-dark.png".to_owned(),
                            flags: CSI_FLAG_TEMPLATE,
                            image: sample_rgba(8, 8, ColorSpaceHint::DisplayP3),
                        },
                    },
                ],
            },
            sample_app_icon(),
        ]
    }

    #[test]
    fn skipped_and_repeated_renditions_do_not_add_facets() {
        let mut assets = sample_assets();
        assets.push(CarAsset::Color {
            name: "NoComponents".into(),
            renditions: vec![CarColorRendition {
                appearance: CarAppearance::Any,
                idiom: CarIdiom::Universal,
                color_space: CarColorSpace::Srgb,
                components: Vec::new(),
                system_reference: None,
            }],
        });
        assets.push(CarAsset::Image {
            name: "NoImages".into(),
            renditions: Vec::new(),
        });
        let options = CarCompileOptions::default();
        let expected = compile_car(&sample_assets(), &options).unwrap();
        if let Some(CarAsset::Color { renditions, .. }) = assets.first_mut() {
            renditions.extend_from_within(..1);
        }
        let actual = compile_car(&assets, &options).unwrap();
        assert_eq!(actual.bytes, expected.bytes);
        assert_eq!(actual.facet_count, 3);
    }

    #[test]
    fn rejects_more_assets_than_nonzero_identifiers() {
        let empty = CarAsset::Image {
            name: String::new(),
            renditions: Vec::new(),
        };
        let assets = vec![empty; usize::from(u16::MAX) + 1];
        assert!(compile_car(&assets, &CarCompileOptions::default()).is_err());
    }

    #[test]
    fn compiles_and_validates_colors_images_and_app_icons() {
        let assets = sample_assets();
        let compiled = compile_car(&assets, &CarCompileOptions::default()).unwrap();
        assert_eq!(compiled.facet_count, 3);
        // 3 colors + 2 images + 2 MSIS (Phone & Pad) + 3 icon bitmaps = 10
        assert_eq!(compiled.rendition_count, 10);
        assert!(compiled.bytes.starts_with(b"BOMStore"));

        let summary = validate_car_bytes(&compiled.bytes).unwrap();
        assert_eq!(summary.renditions, 10);
        assert_eq!(summary.facets, 3);
        assert_eq!(summary.bitmap_keys, 3);

        // RENDITIONS must store fixed_key_size=18 inline keys, while multi-length FACETKEYS/APPEARANCEKEYS use u32::MAX.
        let bom = ParsedBom::parse(&compiled.bytes).unwrap();
        let rend_tree = bom.block(bom.vars["RENDITIONS"]).unwrap();
        assert_eq!(read_u32_be(rend_tree, 12).unwrap(), 4096);
        assert_eq!(read_u32_be(rend_tree, 21).unwrap(), 18);
        let rend_root = bom
            .block(read_u32_be(rend_tree, 8).unwrap() as usize)
            .unwrap();
        assert_eq!(rend_root.len(), 4096 + 10 * 18);
        let inline_start = 12 + 10 * 8 + 4;
        for (i, (k_idx, _)) in bom.leaves("RENDITIONS").unwrap().iter().enumerate() {
            assert_eq!(
                &rend_root[inline_start + i * 18..inline_start + (i + 1) * 18],
                bom.block(*k_idx).unwrap()
            );
        }

        let facet_tree = bom.block(bom.vars["FACETKEYS"]).unwrap();
        assert_eq!(read_u32_be(facet_tree, 21).unwrap(), u32::MAX);
        let app_tree = bom.block(bom.vars["APPEARANCEKEYS"]).unwrap();
        assert_eq!(read_u32_be(app_tree, 21).unwrap(), u32::MAX);
    }

    #[test]
    fn single_facet_and_appearance_trees_encode_uniform_inline_keys() {
        let asset = CarAsset::Image {
            name: "SingleAsset".to_owned(),
            renditions: vec![CarImageRendition {
                appearance: CarAppearance::Any,
                idiom: CarIdiom::Universal,
                scale: 1,
                content: CarImageContent::Bitmap {
                    name: "single.png".to_owned(),
                    flags: CSI_FLAG_AUTOMATIC,
                    image: sample_rgba(4, 4, ColorSpaceHint::Srgb),
                },
            }],
        };
        let compiled = compile_car(&[asset], &CarCompileOptions::default()).unwrap();
        validate_car_bytes(&compiled.bytes).unwrap();

        let bom = ParsedBom::parse(&compiled.bytes).unwrap();
        let facet_tree = bom.block(bom.vars["FACETKEYS"]).unwrap();
        let expected_facet_len = u32::try_from("SingleAsset".len()).unwrap();
        assert_eq!(read_u32_be(facet_tree, 21).unwrap(), expected_facet_len);
        let facet_root = bom
            .block(read_u32_be(facet_tree, 8).unwrap() as usize)
            .unwrap();
        assert_eq!(facet_root.len(), 4096 + expected_facet_len as usize);
        assert_eq!(
            &facet_root[24..24 + expected_facet_len as usize],
            b"SingleAsset"
        );

        let app_tree = bom.block(bom.vars["APPEARANCEKEYS"]).unwrap();
        let expected_app_len = u32::try_from("UIAppearanceAny".len()).unwrap();
        assert_eq!(read_u32_be(app_tree, 21).unwrap(), expected_app_len);
        let app_root = bom
            .block(read_u32_be(app_tree, 8).unwrap() as usize)
            .unwrap();
        assert_eq!(app_root.len(), 4096 + expected_app_len as usize);
        assert_eq!(
            &app_root[24..24 + expected_app_len as usize],
            b"UIAppearanceAny"
        );
    }

    #[test]
    fn validator_rejects_empty_and_mutated_cars() {
        let empty = compile_car(&[], &CarCompileOptions::default()).unwrap();
        assert_eq!(empty.rendition_count, 0);
        assert!(
            validate_car_bytes(&empty.bytes)
                .unwrap_err()
                .contains("no renditions")
        );

        let compiled = compile_car(
            &[CarAsset::Image {
                name: "Dot".to_owned(),
                renditions: vec![CarImageRendition {
                    appearance: CarAppearance::Any,
                    idiom: CarIdiom::Universal,
                    scale: 2,
                    content: CarImageContent::Bitmap {
                        name: "dot.png".to_owned(),
                        flags: CSI_FLAG_AUTOMATIC,
                        image: sample_rgba(4, 4, ColorSpaceHint::Srgb),
                    },
                }],
            }],
            &CarCompileOptions::default(),
        )
        .unwrap();

        assert!(validate_car_bytes(&compiled.bytes[..64]).is_err());

        // Corrupt BITMAPKEYS scale word in last block
        let bom = ParsedBom::parse(&compiled.bytes).unwrap();
        let (_k, vb) = bom.leaves("BITMAPKEYS").unwrap()[0];
        let mut mutated_bmp = compiled.bytes.clone();
        let off = bom.blocks[vb].0 + 24;
        mutated_bmp[off..off + 4].copy_from_slice(&0xDEADu32.to_le_bytes());
        assert!(
            validate_car_bytes(&mutated_bmp)
                .unwrap_err()
                .contains("BITMAPKEYS")
        );

        // Corrupt TVL 1007 stride inside CSI block
        let (_rk, rvb) = bom.leaves("RENDITIONS").unwrap()[0];
        let r_off = bom.blocks[rvb].0;
        let tvl_pos = r_off + CSI_HEADER_LEN + 20 + 28 + 8 + 4 + 8 + 8 + 8;
        let mut mutated_stride = compiled.bytes.clone();
        mutated_stride[tvl_pos..tvl_pos + 4].copy_from_slice(&999u32.to_le_bytes());
        assert!(validate_car_bytes(&mutated_stride).is_err());

        // Zeroing out inline keys in RENDITIONS must fail validation
        let rend_tree = bom.block(bom.vars["RENDITIONS"]).unwrap();
        let root_blk = read_u32_be(rend_tree, 8).unwrap() as usize;
        let inline_off = bom.blocks[root_blk].0 + 12 + 8 + 4;
        let mut zeroed_inline = compiled.bytes.clone();
        zeroed_inline[inline_off..inline_off + 18].fill(0);
        assert!(
            validate_car_bytes(&zeroed_inline)
                .unwrap_err()
                .contains("inline key")
        );
    }
}
